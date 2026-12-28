---
applyTo: "crates/protocol/**,crates/mesh-*/**,crates/client/**,apps/daemon/**,apps/runner/**,apps/cli/**"
---

# Three-Layer Protocol & Design Change Gate Review Rules (`L0` / `L1` / `L2`)

Teammate enforces a strict three-layer protocol architecture (see `AGENTS.md §2`):

- **L0 Bootstrap / Upgrade Plane**: `crates/protocol/src/l0.rs`, Mesh L0 frames (`Hello`, `HelloAck`, `Heartbeat`, `ControlUpgrade`, `ControlUpgradeAck`, `StageBinaryChunk*`, `CommitBinaryUpgrade*`, `Unsupported`), and Runner L0 handshake/re-attach (`RunnerRequest` / `RunnerResponse`). Uses independent `L0_VERSION` and `l0_supported: [min, max]` range negotiation with a long compatibility window (`>= 12 months` or `>= 2 minor releases`, whichever is longer).
- **L1 Full Control Plane**: `ClientRequest` / `ClientResponse` management RPCs (`PROTOCOL_VERSION`, `N`/`N-1`).
- **L2 Data Plane**: PTY streams, events, Mesh causal sync, file/diff transfer (`PROTOCOL_VERSION` + capability gating).

## Blocking Review Findings (MUST flag as Blocking / Request Changes)

Flag any of the following as a **blocking issue** — do not approve until resolved:

1. **L0 wire compatibility break**:
   - Renaming, removing, or changing the type/tag of any existing field or variant in `crates/protocol/src/l0.rs`, Mesh L0 frames, or `RunnerRequest`/`RunnerResponse`.
   - Adding a new L0 field without `#[serde(default)]`.
   - Removing `#[serde(other)] Unknown` or returning a disconnect/error instead of `Unsupported` for unknown future L0 variants.
   - Altering the L0 outer transport (4-byte big-endian length-prefixed UTF-8 JSON framing, `plane: "l0"` routing field, IPC endpoint naming, ACL/mTLS auth).
2. **Cross-layer reference in L0**:
   - Importing or embedding any L1/L2 business type (e.g. `ServerCapabilities`, `ServerRecord`, `DaemonStatus`, `VersionVector`, `ClientRequest`, `ClientResponse`, `Workspace`, `Pane`, etc.) inside `crates/protocol/src/l0.rs` or any L0 handshake message.
3. **Missing `COMPAT(sunset, scope: l0)` tag or compat-window violation**:
   - Bumping `L0_VERSION` or adding an L0 compatibility shim without a `COMPAT(sunset: <date/release>, scope: l0, ...)` comment honoring the `>= 12 months / >= 2 minor releases` window, or bumping `L0_VERSION` when `control_capabilities` could have negotiated the feature instead.
4. **Missing golden snapshot or cross-version test update**:
   - Modifying any L0 message or handler without updating `crates/protocol/snapshots/l0/*.json`, `crates/protocol/tests/l0_golden_snapshots.rs`, or verifying `apps/daemon/tests/l0_cross_version.rs` and runner re-attach tests.
5. **Auth-first / transport-vs-protocol regressions**:
   - Recording an unauthenticated or unpaired Mesh peer in `IncompatibleRegistry` before verifying mTLS identity (`auth_id == node_id`) and pairing.
   - Retrying/auto-spawning `tmated` in `crates/client` on `ClientError::ProtocolMismatch` instead of failing fast.
   - Dropping live `tmate-runner` PTYs on `tmated` L1/L2 `PROTOCOL_VERSION` mismatch when `l0_supported` overlaps.
6. **Unapproved design / ownership change (Design Change Gate — `AGENTS.md §0`)**:
   - Changing component ownership/responsibility (who owns upgrade/restart/rollback, which process holds PTYs, which crate talks to storage, Mesh trust model, protocol layer boundaries) or introducing a new long-lived wire concept without explicit user approval and a corresponding entry in `docs/design/DECISIONS.md`.
