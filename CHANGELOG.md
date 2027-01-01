# Changelog

## v0.5.0 (Unreleased)

### Changes
- **Team Chat refuses oversized messages**: a post too large to replicate as a single Mesh frame (measured after encoding) is rejected before it is stored, shown, or dispatched; Desktop keeps the text in the composer and asks you to shorten or split it.

## v0.4.0 (Unreleased — Breaking)

### Breaking Changes
- **Unified `Session` -> `Pane` terminology across all APIs, protocols, CLI, MCP, and storage**:
  - Protocol bumped to `PROTOCOL_VERSION = 2` (`MIN_COMPAT_PROTOCOL_VERSION = 2`, `MIN_COMPAT_VERSION = "0.4.0"`).
  - Removed the legacy `tmate sessions` CLI alias; use `tmate panes` exclusively.
  - Renamed wire types (`SessionRecord` -> `PaneRecord`, `ListSessions` -> `ListPanes`, etc.), MCP parameters (`session_id` -> `pane_id`), environment variables (`TMATE_SESSION_ID` -> `TMATE_PANE_ID`), and pane ID prefixes (`sess-` -> `pane-`).
  - SQLite schema bumped to `v2` with a one-shot forward migration (`sessions` table -> `panes` table, rewriting `sess-*` IDs and `session_id` / `resolved_session_id` JSON keys across all tables so existing user data is preserved).

### Expected One-Time Upgrade Effects
- **Live terminals hosted by `< 0.4.0` `tmate-runner` processes are lost on upgrade**: older runners speak protocol `v1` and will be isolated with a clear upgrade-required message rather than re-attached.
- **All remote Mesh servers must be upgraded to `0.4.0`**: `< 0.4.0` peers fail the handshake cleanly (`peer needs upgrade to 0.4`) until upgraded via **Servers → Setup Server / Upgrade**.
