//! **L0 Bootstrap / Upgrade Plane** (long compatibility window: `>= 12 months` / `>= 2 minor app releases`).
//!
//! Rules for L0 (see `AGENTS.md §2`):
//! - Independent `L0_VERSION` / `L0_MIN_COMPAT_VERSION`: both sides advertise
//!   `l0_supported: [min, max]` and negotiate the highest common version via
//!   [`negotiate_l0_version`].
//! - Additive-only within the compatibility window: only add optional fields with
//!   `#[serde(default)]`; never rename, remove, or retype existing fields.
//! - Unknown fields are ignored; unknown variants deserialize to `Unknown` and are
//!   answered with [`L0Response::Unsupported`].
//! - New control features are negotiated via `control_capabilities: Vec<String>` first;
//!   bump `L0_VERSION` only when unavoidable and tag shims with
//!   `COMPAT(sunset: ..., scope: l0, ...)`.
//! - **NO L1/L2 business structs** (`ServerCapabilities`, `ServerRecord`, `DaemonStatus`,
//!   `VersionVector`, etc.) may ever appear in this module.
//! - Outer transport is part of the L0 contract: 4-byte big-endian length-prefixed UTF-8
//!   JSON frames, `plane: "l0"` routing field, IPC endpoint naming, and mTLS/ACL auth.

use serde::{Deserialize, Serialize};

/// Epoch 1 clean-reset identifier carried on every L0 handshake/envelope.
/// Peers omitting `epoch` (deserializing as `0`) or advertising another epoch are classified
/// as Foreign and only offer SSH reinstall.
pub const EPOCH: u32 = 1;

/// Current L0 Bootstrap/Upgrade plane protocol version.
pub const L0_VERSION: u32 = 1;
/// Lowest L0 version supported by this build (must cover `>= 12 months` / `>= 2 minor releases`).
pub const L0_MIN_COMPAT_VERSION: u32 = 1;
/// Advertised `[min, max]` L0 version range.
pub const L0_SUPPORTED: [u32; 2] = [L0_MIN_COMPAT_VERSION, L0_VERSION];

pub fn default_epoch() -> u32 {
    EPOCH
}

pub const L0_PLANE_TAG: &str = "l0";

pub const L0_CAP_CONTROL_HELLO: &str = "control_hello";
pub const L0_CAP_RESTART: &str = "restart";
pub const L0_CAP_SHUTDOWN: &str = "shutdown";
pub const L0_CAP_UPGRADE: &str = "upgrade";
pub const L0_CAP_LIST_INCOMPATIBLE: &str = "list_incompatible";
pub const L0_CAP_MESH_CONTROL_ONLY: &str = "mesh_control_only";
pub const L0_CAP_MESH_RESTART: &str = "mesh_restart";
pub const L0_CAP_UPGRADE_STATUS: &str = "upgrade_status";
pub const L0_CAP_ROLLBACK: &str = "rollback";
pub const L0_CAP_DIAGNOSTICS: &str = "diagnostics";
pub const L0_CAP_ARTIFACTS: &str = "artifacts";
pub const L0_CAP_STAGE_ACTIVATE: &str = "stage_activate";
pub const L0_CAP_DELEGATE_BOOTSTRAP: &str = "delegate_bootstrap";

/// L0 control-action `strategy` vocabulary shared by `L0Response::UpgradeResult`,
/// `MeshFrame::ControlUpgradeAck`, and `MeshFrame::ControlRestartAck`.
///
/// Receivers MUST treat unknown `strategy` values as opaque strings (never fail deserialization
/// or abort on an unrecognized value) so future releases can introduce new strategies within the
/// L0 compatibility window.
pub const L0_STRATEGY_IN_PLACE_RELEASE: &str = "in_place_release";
pub const L0_STRATEGY_SELF_RESTART: &str = "self_restart";
pub const L0_STRATEGY_DRY_RUN: &str = "dry_run";
pub const L0_STRATEGY_REJECTED: &str = "rejected";
pub const L0_STRATEGY_UPGRADE_FAILED: &str = "upgrade_failed";
pub const L0_STRATEGY_RESTART_UNAVAILABLE: &str = "restart_unavailable";

pub fn default_control_capabilities() -> Vec<String> {
    vec![
        L0_CAP_CONTROL_HELLO.to_string(),
        L0_CAP_RESTART.to_string(),
        L0_CAP_SHUTDOWN.to_string(),
        L0_CAP_UPGRADE.to_string(),
        L0_CAP_LIST_INCOMPATIBLE.to_string(),
        L0_CAP_MESH_CONTROL_ONLY.to_string(),
        L0_CAP_MESH_RESTART.to_string(),
        L0_CAP_UPGRADE_STATUS.to_string(),
        L0_CAP_ROLLBACK.to_string(),
        L0_CAP_DIAGNOSTICS.to_string(),
        L0_CAP_ARTIFACTS.to_string(),
        L0_CAP_STAGE_ACTIVATE.to_string(),
        L0_CAP_DELEGATE_BOOTSTRAP.to_string(),
    ]
}

/// Negotiate the highest mutually supported L0 version from two `[min, max]` ranges.
/// Returns `None` when there is no overlap (caller must fall back to manual / SSH reinstall).
pub fn negotiate_l0_version(local: [u32; 2], peer: [u32; 2]) -> Option<u32> {
    let min = local[0].max(peer[0]);
    let max = local[1].min(peer[1]);
    if min <= max && max > 0 {
        Some(max)
    } else {
        None
    }
}

fn default_l0_plane() -> String {
    L0_PLANE_TAG.to_string()
}

pub fn default_l0_version() -> u32 {
    L0_VERSION
}

pub fn default_l0_supported() -> [u32; 2] {
    L0_SUPPORTED
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataDirKind {
    #[default]
    Prod,
    Sandbox,
    #[serde(other)]
    Unknown,
}

/// Minimal L0 incompatible-peer row (no L1/L2 business structs).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IncompatibleControlRow {
    pub server_slug: String,
    pub node_id: String,
    pub app_version: String,
    pub protocol_version: u32,
    pub min_supported_protocol: u32,
    pub l0_supported: [u32; 2],
    pub mesh_addr: String,
    pub reason: String,
    pub detected_at_ms: i64,
    #[serde(default)]
    pub foreign: bool,
}

/// Minimal L0 incompatible-runner row (no L1/L2 business structs).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IncompatibleRunnerRow {
    pub runner_id: String,
    pub pane_id: String,
    pub pid: u32,
    pub endpoint: String,
    pub app_version: String,
    pub protocol_version: u32,
    pub reason: String,
    pub detected_at_ms: i64,
}

/// Minimal L0 artifact file metadata (no L1/L2/L3 business structs).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArtifactFileInfo {
    pub name: String,
    pub sha256: String,
    pub size: u64,
}

/// Minimal L0 artifact manifest advertised by `ListArtifactsAck` (no L1/L2/L3 business structs).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArtifactManifest {
    pub manifest_id: String,
    pub version: String,
    pub os: String,
    pub arch: String,
    /// Origin of the manifest on the serving peer (e.g. `"local_cache"`, `"running_binaries"`).
    pub source: String,
    pub files: Vec<ArtifactFileInfo>,
}

/// Outer L0 Local IPC request envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct L0Envelope {
    #[serde(default = "default_l0_plane")]
    pub plane: String,
    /// Protocol epoch (`1` for Epoch 1); missing (`0`) or mismatched epoch is Foreign.
    #[serde(default)]
    pub epoch: u32,
    #[serde(default = "default_l0_version")]
    pub l0_version: u32,
    #[serde(default)]
    pub request_id: String,
    pub request: L0Request,
}

impl L0Envelope {
    pub fn new(request_id: impl Into<String>, request: L0Request) -> Self {
        Self {
            plane: L0_PLANE_TAG.to_string(),
            epoch: EPOCH,
            l0_version: L0_VERSION,
            request_id: request_id.into(),
            request,
        }
    }
}

/// L0 Local IPC control requests (long compatibility window).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum L0Request {
    ControlHello {
        #[serde(default = "default_l0_supported")]
        l0_supported: [u32; 2],
        #[serde(default)]
        app_version: String,
        #[serde(default)]
        protocol_version: u32,
        #[serde(default)]
        min_supported_protocol: u32,
        #[serde(default)]
        control_capabilities: Vec<String>,
        #[serde(default)]
        pid: u32,
        #[serde(default)]
        data_dir_kind: DataDirKind,
    },
    ControlRestart {
        /// Optional remote server identifier (`None` or `"local"` restarts the local node).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_id: Option<String>,
    },
    ControlShutdown {
        /// Optional remote server identifier (`None` or `"local"` shuts down the local node).
        /// Remote shutdown is intentionally not exposed in Desktop UI (restart only) to avoid
        /// stranding remote nodes without SSH/physical access.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_id: Option<String>,
    },
    ControlUpgrade {
        /// Optional remote server identifier (`None` or `"local"` upgrades the local node).
        #[serde(default)]
        server_id: Option<String>,
        /// Target release tag / version (e.g. `"v0.4.0"`).
        #[serde(default)]
        target_version: Option<String>,
        /// Optional explicit release artifact URL for target `tmated` self-download.
        #[serde(default)]
        artifact_url: Option<String>,
        /// Optional expected SHA-256 hex digest of the artifact.
        #[serde(default)]
        sha256: Option<String>,
        /// Optional upgrade source hint (`"github_release"` | `"local_build"`).
        #[serde(default)]
        source: Option<String>,
        /// Optional local build directory when `source == Some("local_build")`.
        #[serde(default)]
        local_bin_dir: Option<String>,
        /// If true, validate plan / download target without swapping binaries.
        #[serde(default)]
        dry_run: bool,
    },
    ControlListIncompatible,
    ControlUpgradeStatus {
        /// Optional remote server identifier (`None` or `"local"` queries the local node).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_id: Option<String>,
    },
    ControlRollback {
        /// Optional remote server identifier (`None` or `"local"` rolls back the local node).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_id: Option<String>,
    },
    ControlDiagnostics {
        /// Optional remote server identifier (`None` or `"local"` queries the local node).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_id: Option<String>,
        /// Optional number of trailing log lines to return (default 100, capped at 500).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tail_lines: Option<u32>,
    },
    #[serde(other)]
    Unknown,
}

/// L0 Local IPC control responses (long compatibility window).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum L0Response {
    ControlHelloAck {
        /// Protocol epoch (`1` for Epoch 1); missing (`0`) or mismatched epoch is Foreign.
        #[serde(default)]
        epoch: u32,
        #[serde(default = "default_l0_version")]
        l0_version: u32,
        #[serde(default = "default_l0_supported")]
        l0_supported: [u32; 2],
        #[serde(default)]
        app_version: String,
        #[serde(default)]
        protocol_version: u32,
        #[serde(default)]
        min_supported_protocol: u32,
        #[serde(default)]
        control_capabilities: Vec<String>,
        #[serde(default)]
        pid: u32,
        #[serde(default)]
        data_dir_kind: DataDirKind,
    },
    Ok {
        #[serde(default)]
        message: String,
    },
    RestartResult {
        #[serde(default)]
        target: String,
        #[serde(default)]
        restarted: bool,
        /// Transport/method used: `"local"`, `"mesh"`, `"ssh"`, or `"failed"`.
        #[serde(default)]
        method: String,
        /// Shutdown mode: `"graceful"`, `"forced"`, or `"scheduled"`.
        #[serde(default)]
        mode: String,
        #[serde(default)]
        pid: Option<u32>,
        #[serde(default)]
        app_version: Option<String>,
        #[serde(default)]
        message: String,
    },
    UpgradeResult {
        #[serde(default)]
        target: String,
        #[serde(default)]
        upgraded: bool,
        #[serde(default)]
        strategy: String,
        #[serde(default)]
        previous_version: Option<String>,
        #[serde(default)]
        new_version: Option<String>,
        #[serde(default)]
        dry_run: bool,
        #[serde(default)]
        message: String,
    },
    IncompatibleList {
        #[serde(default)]
        items: Vec<IncompatibleControlRow>,
        #[serde(default)]
        runners: Vec<IncompatibleRunnerRow>,
        #[serde(default)]
        ignore_incompatible: bool,
        #[serde(default)]
        local_protocol_version: u32,
        #[serde(default)]
        min_supported_protocol: u32,
        #[serde(default)]
        local_app_version: String,
    },
    UpgradeStatus {
        #[serde(default)]
        target: String,
        #[serde(default)]
        has_record: bool,
        #[serde(default)]
        phase: String,
        #[serde(default)]
        result: String,
        #[serde(default)]
        rolled_back: bool,
        #[serde(default)]
        previous_version: Option<String>,
        #[serde(default)]
        target_version: Option<String>,
        #[serde(default)]
        message: String,
        #[serde(default)]
        started_at: Option<String>,
        #[serde(default)]
        completed_at: Option<String>,
    },
    RollbackResult {
        #[serde(default)]
        target: String,
        #[serde(default)]
        rolled_back: bool,
        #[serde(default)]
        restored_binaries: Vec<String>,
        #[serde(default)]
        message: String,
    },
    Diagnostics {
        #[serde(default)]
        target: String,
        #[serde(default)]
        app_version: String,
        #[serde(default)]
        pid: u32,
        #[serde(default)]
        uptime_secs: u64,
        #[serde(default)]
        last_upgrade_result: Option<String>,
        #[serde(default)]
        log_tail: Vec<String>,
    },
    Unsupported {
        #[serde(default)]
        message: String,
    },
    Error {
        #[serde(default)]
        code: String,
        #[serde(default)]
        message: String,
    },
    #[serde(other)]
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiate_l0_version_picks_highest_common_or_none() {
        assert_eq!(negotiate_l0_version([1, 1], [1, 1]), Some(1));
        assert_eq!(negotiate_l0_version([1, 3], [2, 4]), Some(3));
        assert_eq!(negotiate_l0_version([1, 2], [3, 4]), None);
        assert_eq!(negotiate_l0_version([0, 0], [0, 0]), None);
    }

    #[test]
    fn unknown_l0_request_and_response_variants_deserialize_gracefully() {
        let raw_req = r#"{"plane":"l0","l0_version":1,"request_id":"r1","request":{"type":"future_l0_op","extra":42}}"#;
        let env: L0Envelope = serde_json::from_str(raw_req).expect("decode unknown L0Request");
        assert_eq!(env.request, L0Request::Unknown);

        let raw_resp = r#"{"kind":"future_l0_resp","foo":"bar"}"#;
        let resp: L0Response = serde_json::from_str(raw_resp).expect("decode unknown L0Response");
        assert_eq!(resp, L0Response::Unknown);
    }

    #[test]
    fn l0_module_never_references_l1_or_l2_business_types() {
        let src = include_str!("l0.rs");
        // Strip doc comments and test section so only production L0 code is inspected.
        let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
        let code_only: String = prod
            .lines()
            .filter(|line| {
                let t = line.trim_start();
                !t.starts_with("//")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let forbidden = [
            "tmate_domain",
            "ServerCapabilities",
            "ServerRecord",
            "DaemonStatus",
            "VersionVector",
            "ClientRequest",
            "ClientResponse",
            "ClientEnvelope",
            "PaneRecord",
            "WorkspaceRecord",
            "DaemonEvent",
            "TerminalChunk",
        ];
        for token in forbidden {
            assert!(
                !code_only.contains(token),
                "crates/protocol/src/l0.rs must not reference L1/L2 type `{token}` (L0 变更需走兼容窗口流程)"
            );
        }
    }
}
