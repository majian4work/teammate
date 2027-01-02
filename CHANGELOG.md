# Changelog

## v0.5.1

> **Epoch 1 stability & polish release**: stays on `EPOCH = 1` (`L0`/`L1`/`L2`/`L3` = `1`, `storage_schema = 2`), fully rolling-compatible with `0.5.0` and `0.4.0` peers and live `tmate-runner` processes.

### Features
- **Bundled tiered agent skills**: ships the built-in `teammate` skill to every launched agent pane (plus `self-evolve` and `ui-craft` in Self-Improve sessions) strictly per-launch via safe directory materialization without writing user-global agent configs.
- **Agent MCP parity**: added read-only `tmate_team_list` and `tmate_team_messages` MCP tools, added `workspace_id` filtering to `tmate_todo_list`, and updated the bundled `teammate` skill so agents default to MCP collaboration tools (with a static tool-name guard).

### Performance & Reliability
- **On-demand Desktop low-frequency panels**: removed `credentials`, `dotenv_config`, `shared_user_settings`, `bot_rules`/`bot_runs`, and `audit_log` from core snapshots and `Resync`, eliminated startup dispatch/todo prefetches, added category-scoped invalidation and generation guards on panel/dispatch/todo/diagnostic loads, and added localized loading states.
- **Epoch 2 internal groundwork (opt-in / inactive by default)**: landed pinned Buf + Buffa codegen (`cargo xtask protocol`), L0/L1/L2/L3 proto skeletons, L1 Delta Hub/Publisher/Client/CLI opt-in paths, and cross-epoch Foreign refusal tests without changing Epoch 1 default entry points.
- **CI & repository hygiene**: moved compatibility matrix manifest and scripts under `.github/ci/` and stabilized cross-platform CI across Windows and Linux.

## v0.5.0

> **Epoch 1 rolling release**: stays on `EPOCH = 1` (`L0`/`L1`/`L2`/`L3` = `1`, `storage_schema = 2`) with backward/forward rolling compatibility against Epoch 1 `0.4.0` peers and live `tmate-runner` processes. (The historical pre-Epoch-1 `v0.4.0` notes below describe the earlier Session→Pane transition and do not apply to rolling upgrades from Epoch 1 `0.4.0` to `0.5.0`.)

### Features
- **Right Tool Rail & synced Todo panel**: added a collapsible right Tool Rail in Desktop with an owner-authoritative, Mesh-synced Todo panel (`L1`/`L3` sync, `tmate todo` CLI, and MCP tools).
- **Cross-machine SSH agent relay (Linux & Windows)**: implemented Phase 1 (Linux consumer + Windows/Linux providers with fixed-source credential rules) and Phase 2 (Windows consumer over owner-only named pipe `\\.\pipe\tmate-ssh-agent-<sid>-<random>` with `PIPE_REJECT_REMOTE_CLIENTS` and pane-scoped `TMATE_SSH_CONFIG` injection).
- **`tmate upgrade` CLI**: added `tmate upgrade` (`check`, `status`, and local/NodeId-pinned remote upgrade triggers) backed by `tmated`'s self-managed L0 lifecycle.
- **Team Chat history, idle wakeup & delegation tree**:
  - Added Team Chat IM bubbles/avatars, scrollbar, older-page prefetch, and history retention.
  - Added two-phase idle wakeup for pending Team reports (native non-PTY wakeup tier + PTY fallback).
  - Added delegation tree rows in the sidebar (`docs/design/DELEGATION.md`).
  - Refuses oversized Team Chat messages before storage/display/dispatch, keeping composer text intact with localized guidance.
- **Desktop sidebar & workspace polish**:
  - Show Team member `@alias` beside sidebar Workspace names and Tab titles with zero-gap collapse when space is tight.
  - Unified status indication to one self-explanatory status icon per sidebar row and Tab, plus single-source `wN` ordering across sidebar and Quick Switcher.
  - Protected confirmed workspace renames from being overwritten by stale mirrors or snapshots.

### Performance & Reliability
- **Storage & Mesh I/O**: indexed `causal_events` hot paths, bounded SQLite vacuum, bounded Mesh sync memory, pruned `team_report` metadata, and eliminated `SyncDynamicVars` retry storms via per-peer push state.
- **Terminal & Runner fidelity**:
  - Kept scrolled-back terminal view anchored without duplicating the first line.
  - Prevented TUI box borders from realigning as a right prompt on resize, and preserved wrapped wide-char replay across wider receivers.
  - Tracked `ReadOutput` report state per reader without breaking short-connection long-polls.
- **Lifecycle & Self-Evolve**:
  - Safely retired exited panes, empty workspaces, and self-evolve worktrees (including launch-recorded worktrees whose directory was already deleted).
  - Preferred the standard install directory when auto-spawning `tmated` / `tmate-runner`.
  - Cleared all remaining workspace-wide clippy baseline warnings (`-D warnings`).

## v0.4.0 (Historical — Pre-Epoch-1 Breaking Notes)

### Breaking Changes
- **Unified `Session` -> `Pane` terminology across all APIs, protocols, CLI, MCP, and storage**:
  - Protocol bumped to `PROTOCOL_VERSION = 2` (`MIN_COMPAT_PROTOCOL_VERSION = 2`, `MIN_COMPAT_VERSION = "0.4.0"`).
  - Removed the legacy `tmate sessions` CLI alias; use `tmate panes` exclusively.
  - Renamed wire types (`SessionRecord` -> `PaneRecord`, `ListSessions` -> `ListPanes`, etc.), MCP parameters (`session_id` -> `pane_id`), environment variables (`TMATE_SESSION_ID` -> `TMATE_PANE_ID`), and pane ID prefixes (`sess-` -> `pane-`).
  - SQLite schema bumped to `v2` with a one-shot forward migration (`sessions` table -> `panes` table, rewriting `sess-*` IDs and `session_id` / `resolved_session_id` JSON keys across all tables so existing user data is preserved).

### Expected One-Time Upgrade Effects
- **Live terminals hosted by `< 0.4.0` `tmate-runner` processes are lost on upgrade**: older runners speak protocol `v1` and will be isolated with a clear upgrade-required message rather than re-attached.
- **All remote Mesh servers must be upgraded to `0.4.0`**: `< 0.4.0` peers fail the handshake cleanly (`peer needs upgrade to 0.4`) until upgraded via **Servers → Setup Server / Upgrade**.
