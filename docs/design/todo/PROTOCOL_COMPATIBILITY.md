# TODO: Protocol Compatibility Detection, Isolation & Auto-Upgrade

Status: **Implemented** (protocol handshake negotiation, strict isolation in `tmated`/`mesh-sync`/`team`, Desktop incompatibility modal & `Servers -> Updates -> Compatibility & Cleanup`, CLI `tmate compat ls`/`cleanup` + `tmate status` warning, and debounced rolling auto-upgrade for compatible older peers)

## 1. Problem & Goal

During rapid iteration across multiple Windows/Linux machines, a running Desktop/CLI client or `tmated` node may encounter an older or incompatible `tmated` peer or `tmate-runner` process. Silent partial failures or garbled RPC frames degrade reliability.

Target behavior:
1. **Strict Incompatibility Isolation**: Any peer `tmated` or `tmate-runner` outside the supported protocol compatibility window is **completely hidden** from normal operational views (Servers list, Sessions, Workspaces, Team Chat, Sync).
2. **Explicit User Choice on Detection**: When incompatible peers or runners are detected on startup or Mesh discovery, prompt the user with a clear choice:
   - **Exit** (stop and upgrade manually), or
   - **Ignore incompatible peers** and continue connecting **only** to compatible nodes/runners.
3. **Cleanup Visibility**: Provide a dedicated diagnostics / compatibility section (e.g. under **Servers → Updates / Compatibility** or **Settings**) listing every hidden incompatible `server` and `runner` (with version, protocol version, PID/endpoint, and last seen time) so users can inspect and clean up stale processes.
4. **Auto-Upgrade on Compatible Connection**: When a peer is protocol-compatible (`N` / `N-1`) but running an older build version than the local node, automatically trigger rolling online upgrade (`tmate-supervisor` / `StageBinaryChunk` + `CommitBinaryUpgrade`) once connected, keeping live `tmate-runner` PTYs intact.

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
