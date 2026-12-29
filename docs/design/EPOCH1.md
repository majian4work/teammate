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
- `target_triple` (e.g. `x86_64-unknown-linux-musl`, `x86_64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`); Linux `gnu` builds include `min_glibc` (verified before install).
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

### 3.5 Frozen SSH Contract (Part of L0)
When a target node's `tmated` is stopped or unreachable over L0, SSH provides the permanent out-of-band start, reinstall, and artifact delivery path (never business logic). The following conventions are frozen as part of Epoch 1:
- Binary install paths (per OS).
- `tmated --version --json` output schema.
- `tmate daemon start|stop|status` semantics and exit codes.
- Data directory layout (`servers.toml`, `.env`, SQLite DB, `runners/`, artifact cache, persistent `node_id`).
- IPC endpoint naming and Mesh port defaults.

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
- **Shared Append-Only Data**: Team, Team Chat, global settings, and Memory use append-only logs `(origin_node, HLC, msg_id)` with idempotent merge and tombstones + periodic GC.
- **Evolution & Presence**: entities carry version vectors / HLC for cursor-based incremental sync and `#[serde(flatten)] extra` to preserve unknown fields across `N-1` relays. Presence tracks active Desktops and viewed Panes; concurrent PTY attach uses last-writer-wins arbitration with a "X is typing" indicator.

---

## 7. Dogfooding Workflow & Linux Artifact Sources

- **Stable vs. Dev Channels**:
  - **Stable**: daily-driver installed release / promoted build hosting live agent Panes.
  - **Dev**: isolated instance (`tmate dev up` / `tmate dev down`, formalizing `--sandbox` with dedicated data dir, IPC name, and Mesh port) for testing without disturbing live agents.
  - **Promote & Distribute**: `tmate upgrade --from-build target/release` upgrades the local Stable daemon via L0 `Stage`/`Activate`; `tmate upgrade --servers all` distributes matching artifacts across Mesh via the fallback chain.
- **Linux Artifact Sources (`a + c`)**:
  - **Source a (Local Mesh Build)**: building on any Linux server node automatically registers the artifact in that node's cache so all Mesh peers can fetch it directly (zero external network dependency).
  - **Source c (CI Rolling `dev` Prerelease)**: CI publishes a rolling `dev` prerelease (not marked `latest`) on `main` commits, integrated into the resolution chain.
  - Linux server release builds prefer static `musl` (`cargo-zigbuild`); `gnu` builds record `min_glibc`.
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
