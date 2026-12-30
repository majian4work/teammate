# Protocol Compatibility: Four-Layer Architecture (`L0` / `L1` / `L2` / `L3`) & Epoch 1 Rules

> **Status**: Epoch 1 specification (approved 2026-12-29; replaces the earlier three-layer draft). Full architecture: [`docs/design/EPOCH1.md`](../EPOCH1.md) · Decisions: [`docs/design/DECISIONS.md`](../DECISIONS.md).

## 1. Epoch 1 Baseline & Clean Reset

- **`v0.4.0` is Epoch 1 (`epoch = 1`)**: all four protocol layer versions (`L0`, `L1`, `L2`, `L3`) and storage schema start at **`1`**. Application SemVer stays at `0.4.0` and advances monotonically (`0.4.1-dev+<sha>` for dev builds).
- **Zero pre-`v0.4.0` compatibility shims**: legacy pre-L0 heuristic probes (bare EOF + `GossipPeers`), legacy shutdown v1→v2 fallback, pre-`0.4` UI branches, and all `COMPAT(sunset: ...)` shims are deleted.
- **Foreign Classification**: every L0 frame uses 4-byte BE length-prefixed UTF-8 JSON carrying `plane: "l0"` and `epoch: 1`. Any peer omitting `epoch` (or speaking an unsupported epoch) is classified as **Foreign** — UI displays an unrecognized version notice and offers **Reinstall via SSH** as the sole recovery path.
- **Storage Baseline `v1`**: SQLite migrations are compressed into baseline `v1`. Existing development databases matching baseline `v1` are tagged `v1` in-place; mismatched schemas fail fast with a clear error. Downgrading to a lower `storage_schema` requires restoring a matching DB backup.

---

## 2. Four-Layer Protocol Architecture

Layers are split by **endpoints × required version-skew tolerance**:

| Layer | Endpoints | Responsibilities | Starting Version | Compatibility Policy |
|---|---|---|---|---|
| **L0** Bootstrap / Lifecycle / Artifacts | Any process ↔ `tmated` (CLI/Desktop, Mesh peer, SSH contract) | `Hello`/`HelloAck` with `BuildInfo`, `Ping`/`Health`, `Restart`/`Shutdown`/`Rollback`/`Diagnostics`, `Stage`/`Activate`, `ListArtifacts`/`FetchArtifact`/`PushArtifact` + `Manifest`, `OpStatus`/`OpProgress` | `1` (`epoch: 1`) | **≥ 12 months or ≥ 2 minor releases** (whichever is longer). Additive optional fields only (`#[serde(default)]`); **zero L1/L2/L3 business types**. |
| **L1** Local Control | Desktop / CLI ↔ local `tmated` | Business RPCs (short-lived connections) + long-lived subscription stream (`Subscribe { since_revision }` → monotonic revision events + `Resync` + visible-Pane PTY output) | `1` | **`N` / `N-1`** so Desktop and `tmated` can upgrade independently without breaking local control. |
| **L2** Daemon ↔ Runner | `tmated` ↔ `tmate-runner` | PTY I/O, zero-loss re-attach, transparent Agent HTTP forwarding frames (`stream_id`, streaming/SSE), bounded hook queue drain | `1` | **Process-lifetime-bound**: compatible as long as any older live `tmate-runner` remains running; retired only after the last old runner exits. Core frozen; additive fields only; reuses L0 framing & range negotiation. |
| **L3** Mesh Data Plane | `tmated` ↔ `tmated` | Authoritative workspace/tab/pane state sync, owner forwarding, append-only Team/Chat/Memory/Settings logs, presence | `1` | **`N` / `N-1`**, per-capability negotiation; `#[serde(flatten)] extra` preserves unknown fields across forwarding. |

---

## 3. L0 Invariants, Artifacts & Recovery

- **Fast Local IPC Mismatch**: `tmate-client` opens connections with L0 `Hello`, distinguishing transport errors (auto-spawn/retry) from typed version/epoch mismatch (`< 500 ms`).
- **Auth-First Mesh Security**: `tmated` / `tmate-mesh-sync` verifies mTLS identity (`auth_id == node_id`) and pairing *before* classifying L1/L3 incompatibility or recording peers in `IncompatibleRegistry`. Paired incompatible peers stay connected in an authenticated **L0 control-only session** that supports heartbeat, `Stage`/`Activate`, `OpStatus`, and **L0 artifact transfer frames** (`ListArtifacts`/`FetchArtifact`/`PushArtifact`).
- **Two-Phase Upgrade & Idempotency**: every L0 write carries an `operation_id`, acquires a per-node upgrade lock, enforces timeout/cancellation, emits `OpProgress` + supports `OpStatus`, and returns structured error codes. `Stage` verifies SHA-256 and manifest signer (GitHub `SHA256SUMS` or paired node key); `Activate` preserves `*.prev`, runs health checks, and auto-rolls back on failure.
- **Boot-Loop Guard**: `K` consecutive crashes within `N` minutes after an upgrade automatically revert to `*.prev` and restore the pre-upgrade SQLite WAL backup.
- **Frozen SSH Contract**: install paths, `tmated --build-info`, `tmate status` / `tmate daemon stop|restart` semantics/exit codes, data directory layout, IPC endpoint naming, and Mesh ports are frozen as part of L0 and guarded by golden tests.

---

## 4. Runner Continuity & L2 Framing

- Each `tmate-runner` owns a loopback HTTP/1.1 endpoint + per-runner token (immutable for the runner's lifetime ≥ agent lifetime) for MCP forwarding and `/hook` delivery (`tmate-runner hook-emit` for command-based hooks).
- During `tmated` restarts, hooks buffer in a bounded runner queue (drained over L2 upon re-attach) and in-flight MCP requests wait up to ~30 s before returning a JSON-RPC error.
- Existing runners stay alive until their Pane exits; new Panes spawn the updated runner binary (copy-on-spawn / versioned path on Windows).

---

## 5. Automated Guards & CI Matrix

- **Static Isolation Tests**: verify `L0` never references `L1`/`L2`/`L3` types, and `L2` never references `L1`/`L3` types.
- **Four-Layer Golden Snapshots**: golden wire fixtures for `L0`, `L1`, `L2`, `L3` plus frozen SSH contract output (`tmated --build-info`, CLI exit codes).
- **Cross-Version CI Matrix**: pins every published Epoch 1 release binary against `HEAD` and verifies bidirectional `Hello`, `Restart`, `Stage`/`Activate`, `Rollback`, and `OpStatus`.

