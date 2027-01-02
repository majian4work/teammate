# Epoch 1 Architecture: `v0.4.0` Clean Reset, Four-Layer Protocol (`L0`/`L1`/`L2`/`L3`), Runner Agent Continuity & Artifact Resolution Chain

> **Status**: Approved (2026-12-29). Design principle: **clean architecture first, no rushed releases**.

---

## 1. Core Principles & Epoch 1 Clean Reset

1. **Epoch 1 Clean Reset**: `v0.4.0` is the baseline of **Epoch 1**. All pre-`v0.4.0` Releases (and tags) are retired; pre-Epoch-1 processes are treated as **Foreign** (unrecognized) and only offer **SSH reinstall**, with zero legacy compatibility shims.
2. **Version Reset Rules**:
   - **Application SemVer**: stays at `0.4.0` and increases monotonically (dev builds use `0.4.1-dev+<sha>`). Never reset SemVer back to `0.1.0`.
   - **Protocol Layer Versions**: all four protocol layers (`L0`, `L1`, `L2`, `L3`) start at version `1`, tagged with `epoch: 1`.
   - **Storage Schema**: compressed into a single **baseline `v1`** matching current HEAD schema. On startup, an existing development database whose schema matches baseline `v1` is tagged `v1` in-place (preserving local data); any incompatible schema fails fast with a clear error message. Storage schema moves forward only; downgrading requires restoring a matching DB backup.
3. **Removed Legacy Baggage**:
   - Legacy pre-L0 heuristic probes (bare EOF + `GossipPeers` empty probe).
   - Legacy shutdown v1→v2 fallback.
   - Pre-`0.4` legacy version UI copy and branches.
   - All `COMPAT(sunset: ...)` shims.
4. **Foreign Peer Classification**:
   - Every L0 frame is 4-byte BE length-prefixed UTF-8 JSON carrying `plane: "l0"` and `epoch: 1`.
   - Any peer whose handshake omits `epoch` (or carries an unsupported epoch) is classified as **Foreign** — UI displays an unrecognized version notice and offers **Reinstall via SSH** with no heuristic guessing.

---

## 2. Four-Layer Protocol Architecture (`L0` / `L1` / `L2` / `L3`)

Layers are partitioned by **who communicates with whom × how long version skew must be tolerated**:

| Layer | Endpoints | Responsibilities | Starting Version | Compatibility Policy |
|---|---|---|---|---|
| **L0** Bootstrap / Lifecycle / Artifacts | Any process ↔ `tmated` (Local CLI/Desktop, Mesh peer, SSH contract) | Identity (`BuildInfo`), health, restart/shutdown, artifacts (`List`/`Fetch`/`Push` + `Manifest`), `Stage`/`Activate`/rollback, `OpStatus`/`OpProgress`, diagnostics | `1` (`epoch: 1`) | Calendar-bound: **≥ 12 months or ≥ 2 minor releases** (whichever is longer). Additive optional fields only; zero L1/L2/L3 business types. |
| **L1** Local Control | Desktop / CLI ↔ local `tmated` | Business RPCs (short-lived connections) + Desktop / `tmate watch` **long-lived subscription stream** | `1` | `N` / `N-1` (tolerates Desktop ↔ `tmated` version skew during upgrades). |
| **L2** Daemon ↔ Runner | `tmated` ↔ `tmate-runner` | PTY I/O, zero-loss re-attach, **transparent Agent HTTP forwarding frames**, **bounded hook queue drain** | `1` | Process-lifetime-bound: compatible as long as any older live `tmate-runner` remains running; retired only after the last old runner exits. Core frozen; additive fields only; reuses L0 framing & range negotiation. |
| **L3** Mesh Data Plane | `tmated` ↔ `tmated` (cross-machine) | Workspace/Tab/Pane state sync, owner forwarding, Team Chat, presence | `1` | `N` / `N-1`, negotiated per capability; `#[serde(flatten)] extra` preserves unknown fields across forwarding. |

- **Agent ↔ Runner** (HTTP MCP on loopback + `tmate-runner hook-emit` → runner `/hook`) is an internal runner contract managed by the runner itself; MCP protocol semantics are negotiated directly between the agent and `tmated`.
- **Static Isolation Invariants**: `L0` never references `L1`/`L2`/`L3` types; `L2` never references `L1`/`L3` types.

---

## 3. L0 Stable Kernel & Frozen SSH Contract

L0 guarantees that **any two Epoch 1 nodes, regardless of L1/L3 skew, can identify, observe, start/stop, transfer artifacts, stage, activate, roll back, and diagnose each other**.

### 3.1 Identity & `BuildInfo` (Carried in `Hello` / `HelloAck`)
- `app_version`, `git_sha`, `build_profile` (`release` | `debug`), `channel` (`stable` | `dev`), `built_at`.
- `target_triple` (e.g. `x86_64-unknown-linux-musl`, `x86_64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`); all local, Mesh, and SSH install/upgrade paths probe every candidate binary (`--version`) on the target host before swapping files and reject incompatible glibc/architecture builds with a clear diagnostic.
- Supported layer ranges: `l0`, `l1`, `l2`, `l3` as `[min, max]`, plus `storage_schema`.
- Persistent `node_id` stored in the data directory so reinstalls never duplicate servers.
- `data_dir_kind`, `control_capabilities`.

### 3.2 Lifecycle & Operation Model
- `Ping` / `Health`: returns phase (`starting` | `ready` | `upgrading` | `degraded`).
- `Restart`, `Shutdown` (remote shutdown hidden from UI by default), `Rollback`, `Diagnostics` (log tail, last crash, boot count).
- **Two-Phase Upgrade**:
  - `Stage { manifest }`: place artifacts into staging area and verify SHA-256 + signature.
  - `Activate { manifest_id }`: replace binaries in-place (preserving `*.prev`), run health checks, and auto-rollback on failure.
- **Idempotency & Locking**: every L0 write carries an `operation_id`, acquires a per-node upgrade lock, enforces timeouts and cancellation, returns structured error codes (not bare message strings), emits `OpProgress { op_id, phase, bytes, total }`, and supports `OpStatus(op_id)` polling after reconnect. All L0 writes are recorded in the audit log.

### 3.3 L0 Artifact Primitives
- `ListArtifacts { filter }` → `[Manifest]`.
- `FetchArtifact { manifest_id, file, offset, len }`: chunked transfer with resume and SHA-256 verification.
- `PushArtifact`: coordinator-relayed push.
- `Manifest { version, git_sha, triple, channel, files: [{ name, sha256, size }], source, signer }`.
- **Control-Only Session Delivery**: artifact frames belong strictly to L0 so even L1/L3-incompatible paired peers in control-only sessions receive binary transfers (fixing the previous drop in control-only sessions).
- **Trust Policy**: only manifests backed by GitHub `SHA256SUMS` or signed by a paired node's identity key are accepted. Accepting peer-pushed upgrades is governed by node policy (on-demand user-initiated only; no background auto-upgrade).
- **Cache GC**: retain `current`, `prev`, and the most recent `N` artifacts per `target_triple`, bounded by a total disk quota.

### 3.4 Health Checks & Boot-Loop Guard
- A newly activated `tmated` must pass within timeout `T`: L0 `Hello`, SQLite open & migration success, IPC + Mesh listeners bound, and live `tmate-runner` re-attachment.
- **Boot-Loop Guard**: if `tmated` crashes `K` consecutive times within `N` minutes of an upgrade, the next boot automatically reverts to `*.prev` and restores the pre-upgrade SQLite WAL backup.
- **Downgrade Guard**: activating a build whose `storage_schema` is lower than the current database schema requires a matching DB backup; otherwise activation is rejected.

### 3.5 Frozen SSH / CLI Contract (Epoch 1)

When a target node's `tmated` is stopped or unreachable over L0, SSH provides the permanent out-of-band start, reinstall, and artifact delivery path (never business logic). All values below are frozen as part of **Epoch 1 (`v0.4.0`)**, factored through `crates/protocol/src/ssh_contract.rs` and `crates/ssh-bootstrap/src/lib.rs`, and locked by golden snapshots under `crates/protocol/snapshots/ssh/*.json` (tested by `crates/protocol/tests/ssh_contract_golden.rs` and `crates/ssh-bootstrap/tests/ssh_commands_golden.rs`; intentional updates require `UPDATE_SSH_SNAPSHOTS=1`).

- **Scope Boundary (Formats, Paths, Commands, Exit Codes Only — NOT Trust Semantics)**: This contract freezes **formats, file/directory paths, CLI/SSH command strings, and exit codes only**. It does **not** freeze trust or authorization semantics. The current behaviour (`paired => full trust / transitive peer discovery`) is an implementation default, **not** a compatibility contract, and may later be narrowed by an authorization layer, user identity above node identity, scoped visibility/sharing, and policy-isolated sub-meshes negotiated via L3 capabilities.
- **Change Rule (L0 Compat Window)**: **Additive only** — no rename, removal, or retype within the **≥ 12 months or ≥ 2 minor releases** (whichever is longer) L0 compatibility window.
- **Sunset Tag Convention**: Any future compatibility shim or fallback branch retained for older Epoch 1 nodes MUST carry a grep-able tag:
  `// COMPAT(sunset: v0.x.0, scope: l0, reason: <why>)`
  and be deleted in a dedicated cleanup commit once the minimum supported version advances past the sunset target.

#### 3.5.1 Install Paths, Rollback Binaries & Staging Directories

| Item | Value | OS | Since | Change Rule |
|---|---|---|---|---|
| Default binary install dir | `~/.local/bin` (`$HOME/.local/bin`) | Linux / macOS | `v0.4.0` | Frozen; additive fallback only |
| Default binary install dir | `%LOCALAPPDATA%\tmate\bin` | Windows | `v0.4.0` | Frozen (both `ssh-bootstrap` and `tmated` fallback) |
| Server & CLI binary names | `tmated`, `tmate-runner`, `tmate`, `tmate-desktop` | Linux / macOS | `v0.4.0` | Additive only; never rename |
| Server & CLI binary names | `tmated.exe`, `tmate-runner.exe`, `tmate.exe`, `tmate-desktop.exe` | Windows | `v0.4.0` | Additive only; never rename |
| Pre-upgrade rollback binary naming | `<binary>.prev` in install dir | Linux, Windows | `v0.4.0` | Frozen; relied on by `boot-guard` & detached rollback |
| SCP remote upload staging dir | `$HOME/.local/bin/.tmate-scp-stage/` | Linux | `v0.4.0` | Frozen; avoids `ETXTBSY` on live binaries |
| L0 OTA staging dir | `<data_dir>/ota-stage/<transfer_id>/` (`<bin>.part`, `staged-manifest.json`) | Linux, Windows | `v0.4.0` | Additive only |
| Verified artifact cache dir | `<data_dir>/artifacts/<version>/<os>-<arch>/` (`SHA256SUMS`, `manifest.json`) | Linux, Windows | `v0.4.0` | Additive only |

#### 3.5.2 `tmated --version` & `tmated --build-info`

| Item | Value | OS | Since | Change Rule |
|---|---|---|---|---|
| `tmated --version` stdout | `tmated <semver>+<sha> (<profile>, <YYYY-MM-DD HH:MMZ>)` (clap default) | Linux, Windows | `v0.4.0` | Prefix `tmated <semver>` frozen; suffix additive |
| `tmated --build-info` stdout (JSON) | `{"app_version": string, "epoch": u32, "l0_version": u32, "protocol_version": u32, "storage_schema": i64}` (single-line JSON) | Linux, Windows | `v0.4.0` | Frozen machine-readable version contract; all 5 fields required; future fields additive with `#[serde(default)]` |
| `tmated --health-probe [--expect-pid <pid>]` | Connects to `--ipc`, performs L0 `ControlHello`, exits `0` on matching `epoch` (& `pid`) | Linux, Windows | `v0.4.0` | Frozen; used by detached upgrade/rollback helpers |

#### 3.5.3 `tmate` Daemon CLI & Exit Codes

| Item | Value | OS | Since | Change Rule |
|---|---|---|---|---|
| `tmate status [--json]` | Auto-spawns local `tmated` if stopped; prints human summary or `DaemonStatus` JSON (frozen status/start contract) | Linux, Windows | `v0.4.0` | Additive fields only in `--json` |
| `tmate daemon stop` | Stops local `tmated` via L0 `ControlShutdown` (runners stay alive); prints status message | Linux, Windows | `v0.4.0` | Frozen |
| `tmate daemon restart [server] [--json]` | Restarts local or remote `tmated` via L0 `ControlRestart` (runners stay alive); prints summary or JSON | Linux, Windows | `v0.4.0` | Additive fields only in `--json` |
| `tmate join <peer_addr> --token <token>` | Joins local `tmated` to Mesh peer | Linux, Windows | `v0.4.0` | Frozen positional `<peer_addr>` + `--token` |
| Exit code `0` (`CliExitCode::Success`) | Command succeeded | Linux, Windows | `v0.4.0` | Frozen |
| Exit code `1` (`CliExitCode::GeneralError`) | Transport, I/O, or remote RPC error | Linux, Windows | `v0.4.0` | Frozen |
| Exit code `2` (`CliExitCode::ProtocolMismatch`) | Local `tmated` protocol mismatch, L0 incompatibility, or foreign epoch (`tmate status`) | Linux, Windows | `v0.4.0` | Frozen |

#### 3.5.4 Data & Configuration Directory Layout

| Item | Value | OS | Since | Change Rule |
|---|---|---|---|---|
| Production `data_dir` | `$XDG_DATA_HOME/tmate` (default `~/.local/share/tmate`) | Linux | `v0.4.0` | Frozen (POSIX SSH scripts respect `${XDG_DATA_HOME:-$HOME/.local/share}/tmate`) |
| Production `data_dir` | `%LOCALAPPDATA%\tmate` | Windows | `v0.4.0` | Frozen |
| Sandbox `data_dir` | `<data_local_dir>/tmate-sandbox` | Linux, Windows | `v0.4.0` | Frozen |
| Production / Sandbox `config_dir` | `$XDG_CONFIG_HOME/tmate` (`tmate-sandbox`) / `%APPDATA%\tmate` (`tmate-sandbox`) | Linux, Windows | `v0.4.0` | Frozen |
| Custom servers file | `<config_dir>/servers.toml` (`~/.ssh/config` is strictly read-only) | Linux, Windows | `v0.4.0` | Additive fields only |
| Primary SQLite store | `<data_dir>/tmated.db` (+ `-wal`, `-shm`) | Linux, Windows | `v0.4.0` | Frozen; Expand-Contract migrations only |
| Agent memory SQLite store | `<data_dir>/memory.db` | Linux, Windows | `v0.4.0` | Frozen |
| Single-instance lock & daemon log | `<data_dir>/tmated.lock`, `<data_dir>/tmated.log` | Linux, Windows | `v0.4.0` | Frozen |
| Detached runner descriptors & sockets | `<data_dir>/runners/` (`*.json`, Linux `*.sock`) | Linux, Windows | `v0.4.0` | Additive fields only |
| Per-pane agent hooks & MCP configs | `<data_dir>/agent-hooks/<pane_id>/` | Linux, Windows | `v0.4.0` | Frozen; never write user-global agent configs |
| `.env` storage & shell refresh marker | Values stored in `tmated.db` `meta` table (holder nodes); generation marker at `<data_dir>/env-sync/gen` | Linux, Windows | `v0.4.0` | Frozen; no plaintext `.env` file on disk |
| Pre-upgrade DB backups | `<data_dir>/backups/tmated-pre-upgrade-<timestamp>.db` | Linux, Windows | `v0.4.0` | Frozen naming prefix |
| Upgrade & boot-guard state files | `<data_dir>/boot-guard.json`, `<data_dir>/upgrade-result.json`, `<data_dir>/daemon-ready.json` | Linux, Windows | `v0.4.0` | Additive JSON fields only |

#### 3.5.5 Local IPC Endpoint Naming & Authentication

| Item | Value | OS | Since | Change Rule |
|---|---|---|---|---|
| `tmated` IPC (prod & sandbox) | `<data_dir>/tmated.sock` (mode `0600`) | Linux / macOS | `v0.4.0` | Frozen |
| `tmated` IPC (prod) | `\\.\pipe\tmated` | Windows | `v0.4.0` | Frozen |
| `tmated` IPC (sandbox) | `\\.\pipe\tmated-sandbox-<fnv1a64(data_dir):016x>` | Windows | `v0.4.0` | Frozen FNV-1a 64-bit hash |
| `tmate-runner` IPC | `<data_dir>/runners/<runner_id>.sock` | Linux / macOS | `v0.4.0` | Frozen |
| `tmate-runner` IPC | `\\.\pipe\tmate-runner-<runner_id>` | Windows | `v0.4.0` | Frozen |
| Local IPC authentication | Unix socket `0600` permissions / Windows local Named Pipe ACL (no auth token file) | Linux, Windows | `v0.4.0` | Frozen |

#### 3.5.6 Mesh Ports & mTLS Identity Files

| Item | Value | OS | Since | Change Rule |
|---|---|---|---|---|
| Default Mesh listen address (prod) | `0.0.0.0:9876` (TCP port `9876`) | Linux, Windows | `v0.4.0` | Frozen default port |
| Default Mesh listen address (sandbox) | `127.0.0.1:0` (ephemeral loopback) | Linux, Windows | `v0.4.0` | Frozen |
| mTLS SNI & cert CN | SNI `tmate.mesh.local`, CN `tmated-node` | Linux, Windows | `v0.4.0` | Frozen |
| Persistent node identity cert & key | `<data_dir>/identity/node.crt.pem`, `<data_dir>/identity/node.key.pem` (Unix `0600`) | Linux, Windows | `v0.4.0` | Frozen L0 cert/pairing file format & location; additional attestations (e.g. a user-signed node attestation) may be exchanged **after** the handshake at **L3** without changing the L0 cert format |

#### 3.5.7 Remote Commands Executed by `tmate-ssh-bootstrap`

Every remote command string below is locked verbatim by golden snapshots in `crates/protocol/snapshots/ssh/remote_cmd_*.json` and `release_plan_*.json`:

| Operation | Builder Function (`crates/ssh-bootstrap`) | OS | Since | Change Rule |
|---|---|---|---|---|
| Read-only host & binary probe | `build_ssh_probe_remote_cmd()` (`TM_OS`, `TM_ARCH`, `TM_HOST`, `TM_DAEMON`, `TM_CLI`) | Linux | `v0.4.0` | Additive `TM_*` keys only |
| GitHub Releases download + SHA-256 + install + start + join | `build_ssh_bootstrap_remote_cmd()` / `build_ssh_bootstrap_windows_cmd()` | Linux, Windows | `v0.4.0` | Both OSes verify `SHA256SUMS.txt` (`sha256sum` / `Get-FileHash`) and emit/check `BOOTSTRAP_INSTALLED_OK` |
| Start & join existing installation | `build_ssh_existing_join_remote_cmd()` / `build_ssh_existing_join_windows_cmd()` | Linux, Windows | `v0.4.0` | Uses positional `join <peer_addr> --token <token>` and emits `EXISTING_JOIN_OK` |
| SCP staging prep (`mkdir`) | `build_ssh_scp_prep_remote_cmd()` + `scp` target `~/.local/bin/.tmate-scp-stage/` | Linux | `v0.4.0` | Frozen staging path |
| SCP install + restart `tmated` + join (+ optional extra join) | `build_ssh_scp_install_remote_cmd_with_extra()` | Linux | `v0.4.0` | Frozen; passes `--data-dir` & `--ipc` |
| Remote daemon restart (CLI → systemd → pkill/nohup) | `build_ssh_restart_remote_cmd()` (`TM_RESTART_OK pid=<new> via=<method>`) | Linux | `v0.4.0` | Must preserve `TM_RESTART_OK pid=` output & new-PID check |
| Remote server teardown | `build_ssh_teardown_remote_cmd()` (`TM_TEARDOWN_OK`) | Linux | `v0.4.0` | Must preserve `TM_TEARDOWN_OK` & never touch `~/.ssh/config` |

---

## 4. Agent Access Point Continuity (Sunk into `tmate-runner`)

To guarantee that coding agents survive `tmated` restarts and upgrades without losing MCP or Hook connectivity:

- **Per-Runner Loopback HTTP Endpoint**: each `tmate-runner` binds a loopback HTTP/1.1 port (`127.0.0.1:<port>`) with a runner-generated per-runner token that lives for the entire lifetime of the runner (≥ agent lifetime). The runner reports its endpoint and token to `tmated` over L2.
- **Identity Binding**: authentication is bound to the runner's per-runner token (each runner corresponds to exactly one Pane). `tmated` no longer runs an Agent Control HTTP listener, has no global hook token, and never trusts forgeable `X-Tmate-Pane-Id` / `TMATE_PANE_ID` headers.
- **Transparent MCP Forwarding**: agents configure their MCP HTTP URL to point at their runner's port. `tmate-runner` forwards HTTP requests/responses transparently to `tmated` over L2 forwarding frames (carrying `stream_id`, supporting streaming bodies, SSE, and preserving `Mcp-Session-Id` / `Mcp-Protocol-Version` headers) without parsing MCP payloads.
- **Hook Handling**:
  - Same loopback port exposes `/hook`.
  - Claude Code connects directly via HTTP hook; Copilot, Codex, and Gemini invoke `tmate-runner hook-emit` (migrated from `tmate hook-emit`), preserving silent `{}` + exit `0` outside Teammate, short-timeout passthrough, and per-agent response formatting.
- **Behavior During `tmated` Restart**:
  - Hook events enqueue into a bounded in-runner queue and are drained by `tmated` over L2 long-poll upon re-attach with zero event loss.
  - In-flight MCP requests wait in the runner (up to ~30 s) for `tmated` to re-attach, returning a clean JSON-RPC error on timeout.
- **Runner Dependency Boundary**: `tmate-runner` adds only a minimal HTTP/1.1 server (no SQLite, Mesh, or GUI crates) and holds only content-agnostic logic (byte forwarding, bounded queue, wait timeout). Loopback TCP remains compatible with future Dev Container access via `host.docker.internal`.
- **Windows Runner Upgrade**: existing runners continue running until their Pane exits; new Panes spawn the new runner from a versioned path / copy-on-spawn so locked Windows `.exe` files never block upgrades.

---

## 5. Desktop Long-Lived L1 Subscription Stream

- **Short-Lived RPCs + Single Subscription Stream**: CLI and Desktop keep short-lived connections for request/response RPCs; Desktop (and `tmate watch`) additionally maintains **one long-lived L1 subscription connection**.
- **Protocol**: L0/L1 handshake → `Subscribe { since_revision }` → `tmated` pushes events tagged with a monotonic revision number:
  - Workspace / Tab / Pane / Team changes
  - Agent state and "needs your attention" transitions
  - Update check / upgrade progress status
  - Credential detection changes (e.g. `gh` login reflected immediately)
  - Terminal output for **visible** Panes (non-visible Panes receive a lightweight "new output" dirty flag only)
- **Reconnect & Resync**: socket drop immediately notifies Desktop of `tmated` restart — UI displays a subtle "Reconnecting" indicator and reconnects with exponential backoff (`50 ms` → `1 s`), resuming from `since_revision`. If the gap exceeds the daemon's buffer, `tmated` replies with `Resync` and Desktop fetches a fresh snapshot.
- **Zero Idle Polling**: removes Desktop periodic full-snapshot timers and 60/180 ms terminal output polling loops (retaining initial core snapshot on startup).

---

## 6. L3 Mesh Data Plane Principles (Multi-Desktop)

- **Topology**: each Desktop connects only to its local `tmated`; `tmated` instances sync over Mesh (Desktops never connect directly to each other).
- **Ownership First**: Workspace / Tab / Pane are authoritatively owned by their host node; remote nodes hold read-only replicas and forward writes to the owner.
- **Shared Append-Only Data**: Team, Team Chat, and global settings use append-only logs `(origin_node, HLC, msg_id)` with idempotent merge and tombstones + periodic GC.
- **Evolution & Presence**: entities carry version vectors / HLC for cursor-based incremental sync and `#[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")] pub extra: serde_json::Map<String, serde_json::Value>` on all replicated/persisted L3 structs (top-level records: `ServerRecord`, `ServerTombstone`, `WorkspaceRecord`, `PaneRecord`, `BotRule`, `ApprovalItem`, `Team`, `TeamMessage`, `Dispatch`; nested/envelope structs: `ServerCapabilities`, `ToolProbe`, `GpuInfo`, `PathAlias`, `LocalVenv`, `SshEndpoint`, `RepoMember`, `TabLayout`, `TeamMember`, `CausalEvent`) so `N-1` relays and SQLite `payload_json` roundtrips preserve unknown fields from `N` nodes losslessly. Write paths that reconstruct or merge records (e.g. `mesh-sync` sanitizers, non-authoritative peer merges, layout updates) MUST inherit existing `extra` rather than overwriting with `..Default::default()`, guarded by unit/static tests in `crates/domain`, `crates/storage`, and `crates/mesh-sync`. Presence tracks active Desktops and viewed Panes; concurrent PTY attach uses last-writer-wins arbitration with a "X is typing" indicator.

---

## 7. Dogfooding Workflow & Linux Artifact Sources

- **Stable vs. Dev Channels**:
  - **Stable**: daily-driver installed release / promoted build hosting live agent Panes.
  - **Dev**: isolated instance (`tmate dev up` / `tmate dev down`, formalizing `--sandbox` with dedicated data dir, IPC name, and Mesh port) for testing without disturbing live agents.
  - **Promote & Distribute**: `tmate upgrade --from-build target/release` upgrades the local Stable daemon via L0 `Stage`/`Activate`; `tmate upgrade --servers all` distributes matching artifacts across Mesh via the fallback chain.
- **Linux Artifact Sources (`a + c`)**:
  - **Source a (Local Mesh Build)**: building on any Linux server node automatically registers the artifact in that node's cache so all Mesh peers can fetch it directly (zero external network dependency).
  - **Source c (CI Rolling `dev` Prerelease)**: CI publishes a rolling `dev` prerelease (not marked `latest`) on `main` commits, integrated into the resolution chain.
  - Linux server release builds (`tmated`, `tmate-runner`, `tmate`, shared by both server and desktop bundles) are statically linked `musl` (`musl-tools` + `-C target-feature=+crt-static`) for `x86_64` and `aarch64`; the Linux `tmate-desktop` release binary is built in an `ubuntu:20.04` (glibc ≤ 2.31) container; all install/upgrade paths probe candidate binaries (`--version`) before swapping.
- **Self-Improve**: remains an isolated worktree PR workflow (`[Self-Improve]`) for user-submitted PRs and quick ideas rather than the primary daily development path.

---

## 8. Artifact Resolution Fallback Chain

**Input**: target node `D`, desired `(version, git_sha?)` (exact `git_sha` required for dev builds), `D`'s `target_triple` and `min_glibc`.  
**Output**: verified artifact staged on `D`, followed by `Activate`.

| Priority | Source | Transport | Applicability |
|---|---|---|---|
| 0 | `D`'s local artifact cache | None | Previously staged or rollback |
| 1 | Another Mesh peer `P`'s cache | Direct P2P `FetchArtifact` (`D ← P`); if no direct route, relay via coordinator `C` (also caching on `C`) | `D` online & L0 reachable; `P` holds exact match |
| 2 | Coordinator `C` local install / `target/<profile>` | `C` pushes over Mesh L0 `PushArtifact` | `C.target_triple == D.target_triple` |
| 3 | GitHub Release or `dev` channel | `D` downloads directly, or `C` downloads and pushes over L0 | Matching tag or `dev` prerelease exists |
| 4 | SSH / SCP | Gather artifact to `C` over Mesh if needed → `C` delivers via SCP and installs/starts via SSH | `D`'s `tmated` stopped, L0 unreachable, or Mesh down |
| 5 | On-demand build (P2) | Request a matching peer with toolchain to build `git_sha` | None of the above available |
| 6 | Manual | UI displays exact command | Permanent fallback |

- **Plan Before Execute**: `plan` displays the resolved route per server (e.g. `dvt02 ← bmg-dev (Mesh P2P) v0.4.1-dev+abc123`), supports `--dry-run`, and executes after confirmation.
- **Tree Fan-Out**: during `Update All`, the first upgraded node for a given `target_triple` becomes an artifact source for remaining nodes of that triple.
- **Verification & Failure Handling**: every route verifies SHA-256 + manifest signer on `D`; failures (timeout, checksum mismatch, low disk) record their reason and fall through to the next priority level.

---

## 9. Phased Rollout

- **P0 (Pre-`v0.4.0` Gate)**:
  - `P0-0` Architecture docs (`EPOCH1.md`, `DECISIONS.md`, `PROTOCOL_COMPATIBILITY.md`, `AGENTS.md`).
  - `P0-1` Agent access point sunk into `tmate-runner`.
  - `P0-2` Desktop long-lived L1 subscription stream.
  - `P0-3` Version reset (`epoch = 1`, all layers `= 1`), legacy removal, storage baseline `v1`.
  - `P0-4` `BuildInfo`, `operation_id`, `OpStatus`/`OpProgress`, per-node upgrade lock, structured error codes.
  - `P0-5` `Stage`/`Activate` split & L0 artifact primitives (`List`/`Fetch`/`Push`, `Manifest` + signing, control-only binary frame delivery).
  - `P0-6` Health check, boot-loop guard, downgrade DB backup guard.
  - `P0-7` Frozen SSH contract & golden tests.
  - `P0-8` Cross-version CI matrix framework, four-layer golden snapshots, static isolation tests.
- **P1 (`0.4.x`)**: Fallback chain levels 0–4 + planner UI + fan-out; `tmate dev up/down` & `tmate upgrade --from-build`; CI `dev` channel (source `c`) + Linux node local build cache registration (source `a`).
- **P2**: L3 detailed multi-Desktop spec & presence/input arbitration; on-demand builds; Desktop self-update; multi-hop routing.

---

## 10. Cross-Version Compatibility Matrix (`P0-8`)

Real-binary cross-version verification prevents wire regressions from slipping past single-version unit tests:

- **Static Isolation & Golden Snapshots** (always run in `cargo test` and CI `l0-cross-version`):
  - `l0_module_never_references_l1_or_l2_business_types` + `crates/protocol/tests/l0_golden_snapshots.rs` (`crates/protocol/snapshots/l0/*.json`)
  - `l2_module_never_references_l1_or_l3_types` + `crates/protocol/tests/l2_golden_snapshots.rs` (`crates/protocol/snapshots/l2/*.json`)
- **Baseline Manifest (`.github/ci/compat-baselines.toml`)**: lists every active Epoch 1 baseline (`id`, `git_ref`, `release_tag`, `sunset`).
- **Running Locally**:
  ```bash
  # Full L0/L1/L2/L3 bidirectional matrix against all active baselines
  ./.github/ci/run-compat-matrix.sh
  # Single baseline or layer subset (e.g. L0 + L2 only)
  ./.github/ci/run-compat-matrix.sh --baseline epoch1-pre-v0.4.0 -- l0_ l2_
  ```
  `.github/ci/compat-fetch-baseline.sh` caches binaries by resolved commit SHA under `~/.cache/tmate-compat` (or `TMATE_COMPAT_CACHE_DIR`), preferring GitHub Release assets when `release_tag` is set and falling back to an isolated `git worktree` release build.
- **Adding a Baseline on Release**: right after tagging a new Epoch 1 release (starting with `v0.4.0`), append a `[[baseline]]` entry with its commit SHA and `release_tag` to `.github/ci/compat-baselines.toml` (and replace the pre-release `epoch1-pre-v0.4.0` seed once `v0.4.0` is published).
- **Retiring Expired Baselines**: once a baseline ages past the compatibility window (L0: ≥ 12 months / ≥ 2 minor releases; L1/L3: `N`/`N-1`) and its corresponding `COMPAT(sunset: ...)` shims are removed, delete its `[[baseline]]` entry in the same sunset cleanup commit.

