# TODO: Teams & Team Chat Follow-ups

Status: **Implemented** *(All items — including cross-hop chain approval policy and legacy `"local"` `node_id` migration — are live and verified)*

Implemented and verified:
- **Inline `@` Autocomplete Popover (`apps/desktop`)**: Typing `@` opens a keyboard-navigable popover (`Up`/`Down`/`Tab`/`Enter`/`Esc`) with primary selection highlight, live-first ranking, and dimmed offline members.
- **Per-Pane FIFO Dispatch Queue + `Interrupt & Send` (`apps/daemon`, `apps/desktop`)**: True per-`session_id` FIFO queue with automatic dequeue on turn completion, `Cancel` (Ctrl+C for running / dequeue for queued), and `Interrupt & Send`.
- **Agent-to-Agent `@mention` Chains with Loop Guard (`apps/daemon`, `apps/cli`, `apps/desktop`)**: Injects `TMATE_TEAM_ID`, `TMATE_TEAM_ALIAS`, `TMATE_TEAM_HOP_DEPTH`, and `TMATE_DISPATCH_ID`; `tmate team post` supports peer `@mention` chains with self-loop filtering, `max_hops = 3` guard (`team.hop_guard_blocked`), and UI `hop X/3` + `Hop limit reached` badges.
- **Approval Policy for Cross-Hop Agent Chains (`crates/domain`, `crates/protocol`, `apps/daemon`, `apps/desktop`)**: Per-team `require_chain_approval` toggle in Team Chat header gates multi-hop (`hop_depth > 0`) agent-to-agent dispatches through the **Needs You** interactive approval queue (`kind = "team_chain"`), enqueueing on approve and cancelling with reason on reject/timeout.
- **Canonical `node_id` Migration (`crates/storage`, `apps/daemon`, `apps/desktop`)**: `Storage::migrate_local_server_id` automatically migrates legacy `"local"` `server_id` values in `WorkspaceRecord`, `SessionRecord`, `Team.members`, and workspace number counters (`next_num:w:local`) to the daemon's canonical `node_id` on startup, and all newly created workspaces/sessions/handoffs store canonical `node_id` while keeping `"local"` strictly as an IPC/CLI ingress alias.

