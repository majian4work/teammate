# TODO: Teams & Team Chat Follow-ups

Status: **Partially Implemented** *(Core Phases 1–3 are live; items below remain pending)*

Core Teams CRUD, SQLite persistence, Mesh replication, `@` mention parsing, bracketed-paste local/remote PTY dispatch, ANSI-stripped turn capture, Team Chat UI, `tmate team` CLI, and custom server renaming are **already implemented** (see `docs/design/TEAMS_CHAT_DESIGN.md`).

The following enhancements remain to be built:

---

## 1. Inline `@` Autocomplete Popover in Composer (`apps/desktop`)

- **Current**: Bottom quick-mention chips (`@all`, `@member`) that insert mentions on click.
- **Target**: Typing `@` inside the Team Chat composer opens a keyboard-navigable inline autocomplete popover (`Up`/`Down`/`Enter`/`Tab`/`Esc`) ranked by recency and scoped to the current Team (`@all`, `@<alias>`, `@wX`, `@tY`, `@pZ`), with offline/closed members dimmed and non-dispatchable.

## 2. True Per-Pane FIFO Dispatch Queue + `Interrupt & Send` (`apps/daemon`, `apps/desktop`)

- **Current**: `DispatchStatus::Queued` and `CancelTeamDispatch` exist, but dispatches still execute immediately without blocking behind an active `Running` dispatch on the same `session_id`.
- **Target**:
  - Maintain a per-`session_id` FIFO queue in `apps/daemon/src/team.rs`.
  - If the target pane already has a `Running` dispatch (or agent state is `Working`), enqueue subsequent dispatches as `Queued` and automatically dequeue the next item once the active turn finishes.
  - Expose **`Cancel`** and **`Interrupt & Send`** (sends `\x03` / cancels active dispatch and immediately dispatches the new message) on queued Dispatch Cards in Team Chat.

## 3. Agent-to-Agent `@mention` Chains with Loop Guard (Phase 4 / V2)

- **Current**: `TMATE_TEAM_ID` is injected into member PTY environments and `tmate team post` exists.
- **Target**:
  - Inject `TMATE_DISPATCH_ID` and `TMATE_TEAM_ALIAS` alongside `TMATE_TEAM_ID`.
  - Allow `tmate team post` to optionally `@mention` peer panes in the same Team, enforcing a configurable **`max_hops` loop guard** (default `3`) to prevent infinite agent-to-agent ping-pong.
  - Require user approval (via Needs You queue) for destructive or cross-hop chains when policy is enabled.

## 4. Full `node_id` Canonicalization (`apps/daemon`, `crates/storage`, `apps/desktop`)

- **Current**: Custom server display names and `This device` pinning work, and `"local"` is accepted as an alias, but several legacy records and code paths still mix `"local"` and `server_id` strings instead of canonical `node_id`.
- **Target**: Audit and canonicalize all persisted & Mesh-synced `server_id` references (`WorkspaceRecord`, `SessionRecord`, `TeamMember`, `TeamDispatch`, Handoff links) to `node_id`, keeping `"local"` strictly as an ingress alias on local IPC/CLI boundaries.
