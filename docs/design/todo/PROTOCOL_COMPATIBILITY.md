# Protocol Compatibility: Three-Layer Architecture (`L0` / `L1` / `L2`), Isolation & Auto-Upgrade

Status: **Implemented** (Three-layer `L0`/`L1`/`L2` protocol separation, independent `L0_VERSION` range negotiation with `>= 12 months / >= 2 minor releases` compat window, fast Local IPC `ProtocolMismatch`, auth-first Mesh L0 handshake + control-only session mode, Runner L0 re-attach, `tmated` self-managed in-place release upgrade & rollback, golden JSON snapshots & cross-version CI)

## 1. Three-Layer Protocol Architecture

Starting with `v0.4.0`, Teammate separates all wire protocols into three explicit layers (see `AGENTS.md §2`):

| Layer | Responsibility | Versioning & Compat Policy | Code Location |
|---|---|---|---|
| **L0 Bootstrap / Upgrade Plane** | `ControlHello`, `ControlRestart`, `ControlShutdown`, `ControlUpgrade`, `ControlListIncompatible`, Mesh minimal `Hello`/`HelloAck`/`Heartbeat`/`ControlUpgrade`, Runner `Hello`/re-attach | Independent `L0_VERSION` / `L0_MIN_COMPAT_VERSION`; both sides advertise `l0_supported: [min, max]` and negotiate highest common version. Compat window: **`>= 12 months` or `>= 2 minor releases`** (whichever is longer). Shims tagged `COMPAT(sunset: ..., scope: l0)`. Additive optional fields only; **zero L1/L2 business types**. | `crates/protocol/src/l0.rs`, `MeshFrame` L0 subset & `RunnerRequest`/`RunnerResponse` in `crates/protocol/src/lib.rs`, `crates/protocol/snapshots/l0/` |
| **L1 Full Control Plane** | Management RPCs (workspaces, tabs, panes, servers, team, settings, status) | `PROTOCOL_VERSION` / `MIN_COMPAT_PROTOCOL_VERSION` (`N` / `N-1`) | `ClientRequest` / `ClientResponse` in `crates/protocol/src/lib.rs` |
| **L2 Data Plane** | PTY output streams, live events, Mesh causal sync, file/diff transfer | `PROTOCOL_VERSION` + capability gating | `MeshFrame` business variants & event/PTY frames |

### L0 Invariants & Fallback
- **Fast Local IPC mismatch**: `tmate-client::ensure_connected` opens every connection with `L0Request::ControlHello` and distinguishes transport failure (auto-spawn/retry) from `ClientError::ProtocolMismatch` (immediate typed error, `< 500 ms`).
- **Auth-first Mesh security**: `tmated` / `tmate-mesh-sync` verifies mTLS identity (`auth_id == node_id`) and pairing (`join_token` / paired cert) *before* classifying L1/L2 incompatibility or recording a peer in `IncompatibleRegistry`. Paired incompatible peers stay open in an authenticated **L0 control-only session** (heartbeat + `ControlUpgrade` allowed; all L1/L2 frames receive `MeshFrame::Unsupported`).
- **Zero-loss Runner re-attach**: `tmate-runner` negotiates `l0_supported` on `RunnerRequest::Hello`, keeping live PTYs attached across `tmated` L1/L2 upgrades.
- **`tmated` self-managed in-place upgrade**: `ControlUpgrade` is handled directly by `tmated`, which downloads the target host's own OS/arch release artifact from GitHub Releases, verifies `SHA256SUMS.txt`, backs up SQLite WAL, replaces binaries in-place while preserving `*.prev` (including on first-ever upgrade), spawns a detached self-restart + L0 `ControlHello` health-check helper, and auto-rolls back `*.prev` + DB backup on failure.
- **Permanent fallback**: If even `l0_supported` ranges have no overlap, Desktop/CLI instruct the user to run manual or SSH bootstrap reinstall.
- **Automated guards**: Static test `l0_module_never_references_l1_or_l2_business_types`, golden JSON snapshots in `crates/protocol/snapshots/l0/` (`l0_golden_snapshots.rs`), pinned-fixture cross-version integration test (`apps/daemon/tests/l0_cross_version.rs`), and the `l0-cross-version` CI job in `.github/workflows/ci.yml`.

---

## 2. Original Problem & Goal (Historical Reference)

During rapid iteration across multiple Windows/Linux machines, a running Desktop/CLI client or `tmated` node may encounter an older or incompatible `tmated` peer or `tmate-runner` process. Silent partial failures or garbled RPC frames degrade reliability.

Target behavior:
1. **Strict Incompatibility Isolation**: Any peer `tmated` or `tmate-runner` outside the supported protocol compatibility window is **completely hidden** from normal operational views (Servers list, Sessions, Workspaces, Team Chat, Sync).
2. **Explicit User Choice on Detection**: When incompatible peers or runners are detected on startup or Mesh discovery, prompt the user with a clear choice:
   - **Exit** (stop and upgrade manually), or
   - **Ignore incompatible peers** and continue connecting **only** to compatible nodes/runners.
3. **Cleanup Visibility**: Provide a dedicated diagnostics / compatibility section (e.g. under **Servers → Updates / Compatibility** or **Settings**) listing every hidden incompatible `server` and `runner` (with version, protocol version, PID/endpoint, and last seen time) so users can inspect and clean up stale processes.
4. **Auto-Upgrade on Compatible Connection**: When a peer is protocol-compatible (`N` / `N-1`) but running an older build version than the local node, automatically trigger rolling online upgrade (`tmated` self-upgrade / `StageBinaryChunk` + `CommitBinaryUpgrade`) once connected, keeping live `tmate-runner` PTYs intact.

---

## 2. Proposed Architecture

### 2.1 Compatibility Classification (`crates/protocol`)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompatibilityState {
    /// Exact same protocol & app version.
    Matched,
    /// Protocol compatible (N / N-1), older app version -> eligible for auto-upgrade.
    CompatibleUpgradeAvailable,
    /// Protocol incompatible -> must be isolated & hidden from main views.
    Incompatible,
}
```

- Extend `Hello` / `Welcome` (Mesh) and `RunnerRequest::Hello` / `HelloAck` (`tmate-runner`) with `#[serde(default)] pub min_supported_protocol: u32` and `#[serde(default)] pub app_version: String`.

### 2.2 Daemon Isolation Registry (`apps/daemon`)

- Maintain an in-memory + diagnostic `IncompatibleRegistry` holding:
  - `incompatible_peers: Vec<IncompatiblePeerInfo>` (`node_id`, `server_id`, `mesh_addr`, `protocol_version`, `app_version`, `reason`, `detected_at_ms`)
  - `incompatible_runners: Vec<IncompatibleRunnerInfo>` (`session_id`, `pid`, `socket_path`, `protocol_version`, `reason`)
- Filter out incompatible peers from `ListServers`, `ListWorkspaces`, `ListSessions`, and Team dispatch resolution.
- Add additive `ClientRequest` / `ClientResponse` variants:
  - `ListIncompatibleEntities`
  - `SetIncompatiblePolicy { ignore_incompatible: bool }`
  - `CleanupIncompatibleRunner { session_id: String }` / `ForgetIncompatiblePeer { node_id: String }`

### 2.3 Auto-Upgrade Trigger (`apps/daemon`)

- When a Mesh peer completes mTLS `Hello`/`Welcome` with `CompatibilityState::CompatibleUpgradeAvailable` and the local node holds matching OS/arch binaries (or GitHub Release URL), queue a debounced rolling online upgrade (guarded against upgrade loops via per-peer backoff).

### 2.4 Desktop & CLI UX (`apps/desktop`, `apps/cli`)

- **Desktop**: Show a dismissible blocking modal on first incompatible detection offering **`Exit`** or **`Ignore Incompatible & Continue`**, plus a **Compatibility / Cleanup** panel listing hidden peers and runners with one-click `Terminate Runner` / `Forget Peer`.
- **CLI (`tmate`)**: `tmate status` prints a concise warning line when incompatible entities are isolated; `tmate compat ls` / `tmate compat cleanup` inspect and remove stale entries.
