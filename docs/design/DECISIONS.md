# Architectural Design Decisions (`DECISIONS.md`)

This log records every user-approved architectural or ownership change governed by the **Design Change Gate** in [`AGENTS.md`](../../AGENTS.md). Every release tag MUST diff this file since the previous tag and confirm each entry is user-approved.

---

## 2026-12 — Three-Layer Protocol Architecture (`L0` / `L1` / `L2`)

- **Decision**: Separate all wire protocols into three layers: **L0 Bootstrap / Upgrade Plane** (`crates/protocol/src/l0.rs`, Mesh `Hello` / control-only session, Runner `Hello` / re-attach) with independent `L0_VERSION` range negotiation (`l0_supported: [min, max]`, compat window `>= 12 months` or `>= 2 minor releases`), **L1 Full Control Plane** (`ClientRequest`/`ClientResponse`), and **L2 Data Plane** (PTY streams, events, Mesh sync, file/diff transfer). When even L0 ranges have no overlap, fall back to manual / SSH bootstrap reinstall.
- **Previous design**: Single shared `PROTOCOL_VERSION` for all IPC, Mesh, and Runner handshakes; incompatible local or remote daemons failed or disconnected without an in-band upgrade/restart channel.
- **Reason**: Keep incompatible servers visible and upgradeable/restartable directly from Desktop UI and CLI without freezing the entire protocol forever.
- **Approver**: `@majian4work` (user)

## 2026-12 — `tmated` Owns Upgrade, Restart, and Rollback Lifecycle

- **Decision**: `tmated` directly owns its own upgrade, restart, and rollback lifecycle via a single unified installation layout and restart path: in-place binary replacement preserving `*.prev` (including on first-ever upgrade), pre-upgrade SQLite WAL backup, and a detached self-restart + L0 `ControlHello` health-check helper that automatically restores `*.prev` and the DB backup on failure. Remote restarts (`MeshFrame::ControlRestart`) use the same detached self-restart path, with SSH fallback when Mesh is unreachable.
- **Previous design**: Intermediate draft delegated release upgrades and restarts to an external `tmate-supervisor` binary writing into a separate `versions/` + `current.json` directory that `tmate-client` auto-spawn did not read.
- **Reason**: Eliminate dual install/restart paths where killing and auto-spawning `tmated` reverted to the old binary, and guarantee first-upgrade rollback works without a resident supervisor daemon.
- **Approver**: `@majian4work` (user)

## 2026-12 — Retire `tmate-supervisor` into `tmate evolve`

- **Decision**: Delete the `apps/supervisor` crate and remove `tmate-supervisor` from all release bundles, installers, CI, and L0 wire strings (`self_upgrade` / `in_place_release` / `self_restart`). Fold self-evolve Preview and Sandbox trial launching into the `tmate` CLI as `tmate evolve trial` and `tmate evolve sandbox-trial` (using `ClientRequest::BackupDatabase` over IPC so `apps/cli` stays decoupled from `tmate-storage`).
- **Previous design**: Standalone `tmate-supervisor` binary shipped in server and desktop bundles for both online upgrades and self-evolve trials.
- **Reason**: Once `tmated` owns its own lifecycle, a separate resident supervisor binary is redundant packaging and architectural surface; self-evolve trials belong naturally in `tmate evolve`.
- **Approver**: `@majian4work` (user)

## 2026-12 — `tmated` Owns Self-Evolve Worktree & Branch Deletion (`ClientRequest::DeleteSelfEvolveWorktree`)

- **Decision**: Add `ClientRequest::DeleteSelfEvolveWorktree { workspace_id }` (returning `ClientResponse::Ok`) in `crates/protocol` so `tmated` exclusively owns terminating panes, validating the worktree path strictly inside `<data_dir>/self-evolve-worktrees/` and branch prefix `self-evolve/*`, running `git worktree remove --force` + `git branch -D`, and deleting the workspace and pane records from SQLite.
- **Previous design**: No wire request existed for Self-Evolve worktree cleanup; desktop had no way to delete a Self-Evolve worktree without either executing `git` directly in `apps/desktop` or leaving stale daemon records.
- **Reason**: Preserves `tmated` as the single owner of workspace/pane lifecycle and filesystem mutations, keeps `apps/desktop` strictly a thin `tmate-client` consumer, and centralizes strict path/branch safety guards inside `crates/self-evolve` + `tmated`.
- **Approver**: `@majian4work` (user)
