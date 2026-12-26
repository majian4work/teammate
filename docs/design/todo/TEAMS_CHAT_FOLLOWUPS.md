# TODO: Teams & Team Chat Follow-ups

Status: **Mostly Implemented** *(Items 1–3 and Team-layer `node_id` canonicalization are live; only optional policy/storage cleanups below remain)*

Implemented and verified:
- **Inline `@` Autocomplete Popover (`apps/desktop`)**: Typing `@` opens a keyboard-navigable popover (`Up`/`Down`/`Tab`/`Enter`/`Esc`) with primary selection highlight, live-first ranking, and dimmed offline members.
- **Per-Pane FIFO Dispatch Queue + `Interrupt & Send` (`apps/daemon`, `apps/desktop`)**: True per-`session_id` FIFO queue with automatic dequeue on turn completion, `Cancel` (Ctrl+C for running / dequeue for queued), and `Interrupt & Send`.
- **Agent-to-Agent `@mention` Chains with Loop Guard (`apps/daemon`, `apps/cli`, `apps/desktop`)**: Injects `TMATE_TEAM_ID`, `TMATE_TEAM_ALIAS`, `TMATE_TEAM_HOP_DEPTH`, and `TMATE_DISPATCH_ID`; `tmate team post` supports peer `@mention` chains with self-loop filtering, `max_hops = 3` guard (`team.hop_guard_blocked`), and UI `hop X/3` + `Hop limit reached` badges.
- **Team-Layer `node_id` Canonicalization (`apps/daemon`)**: `TeamMember.server_id`, `TeamMessageAuthor::Member.server_id`, and `TeamDispatch.resolved_server_id` canonicalize `"local"` to the daemon's `node_id` and resolve remote workspace `server_id` automatically.

---

## Remaining Optional Follow-ups

### 1. Approval Policy for Cross-Hop Agent Chains
- Optionally gate multi-hop agent-to-agent dispatches through the Needs You approval queue when an organization or user enables strict chain approval policy.

### 2. Legacy `WorkspaceRecord` / `SessionRecord` `node_id` Migration
- Audit and migrate remaining legacy `"local"` `server_id` values in `WorkspaceRecord`, `SessionRecord`, and Handoff links to canonical `node_id` while keeping `"local"` strictly as an IPC/CLI ingress alias.

