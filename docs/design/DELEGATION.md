# Delegation Tree (Parent → Child Panes)

Status: **Implemented** (Phase 1: protocol, daemon, MCP/CLI; Phase 2: Desktop sidebar tree). Approved by the user on 2026-12-30 — see `docs/design/DECISIONS.md` ("Delegation tree").

## 1. Goals and Non-Goals

**Goal**: an agent can spawn child panes for sub-tasks, learn each child's state *structurally* and get its result back, and the user can see at a glance who delegated what and how far it got.

**Non-goals**:
- Not a replacement for Teams. A Team is a long-lived, human-arranged group; the delegation tree is a short-lived hierarchy an agent creates while working.
- No template/role library.
- No automatic retries or automatic task splitting. Agents decide how to orchestrate; Teammate only provides reliable primitives.

## 2. Relation to Existing Design

Delegation reuses the Dispatch subsystem (`docs/design/DISPATCH.md`):
- A child's launch task is an ordinary `Dispatch` (origin `Mcp { caller_pane_id = parent }`) with its state machine, completion detection (hook `TurnStarted/TurnCompleted`, OSC 133 D), Mesh sync, anti-spoofing, and automatic result injection into the parent.
- `Dispatch.parent_dispatch_id` keeps tracing dispatch chains inside a child.

The only new long-lived concept is **pane spawn provenance** (`PaneRecord.spawn`).

Child state comes **only** from the launch Dispatch state machine plus the pane's own approval / credential / exit state — never inferred from chat or screen output. Child → parent results travel through structured channels (dispatch result + hook injection); Team Chat carries no delegation traffic.

## 3. Data Model (`crates/domain`)

```rust
pub struct PaneRecord {
    // ...
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn: Option<Box<PaneSpawn>>,
    #[serde(flatten, default, ...)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[serde(default)]
pub struct PaneSpawn {
    pub parent_pane_id: PaneId,               // stable ID, never wX/tY/pZ
    pub parent_node_id: String,               // Mesh node owning the parent
    pub launch_dispatch_id: Option<String>,   // None = pane opened without a task
    pub task_title: String,                   // first task line, <= 60 chars (`delegation_task_title`)
    pub close_when_done: bool,                // default false
    pub depth: u8,                            // a root pane's child is 1
    #[serde(flatten, default, ...)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}
```

- There is no separate child status on the pane; it is always derived from the launch Dispatch (+ pane state), so it can never disagree.
- Children are not stored on the parent; they are found by reverse lookup on `spawn.parent_pane_id` (local + Mesh mirrors).
- `Dispatch.blocked_reason: Option<String>` (`#[serde(default)]`) is set by the owner while the child waits on the user (`needs_approval: <tool>`, `waiting_credential`) and cleared when it resumes. No `DispatchStatus` variant was added (a new variant would break N-1 deserialization).
- Limits (daemon constants): depth ≤ `MAX_DELEGATION_DEPTH = 3`, ≤ `MAX_LIVE_CHILDREN_PER_PARENT = 8` live children per parent; exceeding them returns `delegation_limit`.

## 4. Protocol Impact (no version bump)

| Layer | Change | Compatibility |
|---|---|---|
| L0 | None | — |
| L1 | `ClientRequest::CreatePane` gains optional `spawn: Option<PaneSpawnRequest { parent_pane_id, task, close_when_done }>`; `Dispatch.blocked_reason`; `PaneRecord.spawn` travels with pane events. Waiting uses the existing subscription stream; no new request variants. | Additive optional fields |
| L2 | None (runners know nothing about parents; `tmated` observes parent exit) | — |
| L3 | Remote child creation uses the existing `CreatePane` owner forwarding with `spawn`; `PaneRecord` replication carries `spawn`. The owner verifies that `parent_pane_id` belongs to the authenticated requesting peer (same rule as `caller_pane_id`), else `unauthorized_parent_pane`. | Additive; unknown fields preserved via `extra` |
| Storage | None (panes are stored as JSON payloads) | — |

An N-1 owner that ignores `spawn` would create an untracked pane; the originating node detects the missing `spawn`, closes the pane, and returns `delegation_unsupported`.

## 5. MCP Tools and CLI

- `tmate_open_pane` adds `task` (creates the launch Dispatch once the child is ready and returns `dispatch_id`; its first line becomes the task title and default tab title), `parent` (defaults to the calling pane; must be on the caller's server), `no_parent` (independent pane), and `close_when_done`.
- `tmate_await_children` (`mode = any | all`, `timeout_s` ≤ 600): event-driven, never polls. `any` returns children that finished, failed, exited, or became blocked that the parent has not seen yet; "seen" is recorded only after the answer actually reached the parent, so a lost answer is returned again. `all` returns once every child is done.
- `tmate_list_children` (`recursive`): children with task title, status, and blocked reason.
- `tmate_cancel_dispatch` cancels a child task (no Ctrl-C injection).
- CLI: `tmate open [server] --task "..." [--parent <pane> | --no-parent] [--close-when-done]`, `tmate wait --children any|all [--parent <pane>] [--timeout SECS]` (same semantics; the CLI keeps no memory between calls, so `any` returns every child already finished or blocked).

## 6. Lifecycle and Runaway Protection

- **Parent exits** → all descendants' unfinished Dispatches are cancelled and descendant panes are closed, recursively. Across machines the parent's owner initiates and each child's owner executes (owner forwarding + authz).
- **Parent owner unreachable** (network blip, machine offline) → children keep running; after reconnecting, a child owner that finds the parent gone performs the cleanup. Network loss never kills children.
- **`close_when_done`** → the child closes once its own launch Dispatch is terminal **and** that result reached the parent (an `await_children` / `tmate wait --children` answer or the injected summary) — never on a timed-out wait or another dispatch's result.

## 7. Desktop UI (Phase 2)

Follows `docs/DESIGN.md`: single representation, subtraction, no new panel. The sidebar lists `Server → Workspace` rows; the delegation tree is appended under the Workspace row that actually holds the panes (`apps/desktop/src/views/delegation.rs` derives the rows; `views/workspaces.rs` renders them).

- **Children stay where they really are** (their own Server/Workspace); a pane is never shown twice.
- **Same Workspace**: the parent pane gets a row and its children follow it, indented one level per depth. Siblings are ordered by `tY`, `pZ`, then `pane-*`, so rows never reorder on activity or snapshot arrival order.
- **Across Workspaces/Servers**: the child row, under its own Workspace, shows a small `↳` mark; hovering shows `Delegated from <parent address>`, clicking selects the parent pane. The parent's Workspace shows no copy of the child.
- **Row content**: status mark · task title (fallback: pane title) · `tY` chip (`tY/pZ` for a split pane). Clicking a row selects that pane; hovering shows the full title and address.
- **Status** (same rule as `tmate_await_children` / daemon `child_view`): a terminal launch Dispatch (`Done`/`Failed`/`Cancelled`) is final — later turns of that pane waiting on approval or credentials only show the regular activity hint, never turn the delegation row back to blocked. Otherwise a non-terminal launch Dispatch's `blocked_reason` wins, then the pane's own approval / credential wait, then the Dispatch status — `Queued`/`Sent` → hollow dot, `Running` (or an agent turn in progress) → working glyph, blocked → warning dot plus a second line with the localized reason (`Waiting for approval · <tool>` / `Waiting for credential`), `Done` → success dot, `Failed`/`Undelivered` → danger dot, `Cancelled` → muted dot. An offline owner's mirror never reads as working or blocked.
- **Data**: rows use only the pane snapshot and the Desktop's existing Dispatch cache (updated by subscription events); rendering never performs IPC. On startup / resync the Desktop loads the recent Dispatch list (capped at 200) and then, in the background, re-reads by id (`ListDispatches { dispatch_ids }`) the launch Dispatches of live children missing from it; the cache cap never evicts a live child's launch Dispatch, so long-lived children keep their terminal status.
- **Cleanup**: exited panes leave the live snapshot, so their rows disappear; a parent row disappears with its last child; a child whose parent exited stays as a plain root row; a grandchild whose middle parent exited becomes a root.
- Workspaces without delegated panes keep their single row.

Deliberately not built (subtraction): a parent `2/3` counter with a popup list and parent context-menu actions (`Close finished children`, `Cancel all children`) — the indented rows already show every child's state and agents manage children through MCP; collapsing — a subtree holds at most 8 children per parent. These can be revisited if real use shows the need.

## 8. Relation to Teams

- Child panes never join a Team automatically.
- Team members may spawn children; results return to that member, who decides whether to report in Team Chat.
- Team Chat `@mention` dispatches remain Team-origin Dispatches and create no parent/child relation.

## 9. Tests

- Domain/protocol: `PaneSpawn` serde and golden snapshots; `delegation_task_title`.
- Daemon: anti-spoofing (`unauthorized_parent_pane`), limits (`delegation_limit`), parent-exit cascade, `close_when_done` timing, `await_children(any)` dedup and lost-answer replay; two-node Mesh E2E (`apps/daemon/tests/e2e_delegation.rs`).
- Desktop: `views/delegation.rs` unit tests (tree order, cross-Workspace mark, retirement cleanup, cycle safety, child status) and a static guard that the sidebar renders from the shared tree and the Dispatch cache without IPC.
