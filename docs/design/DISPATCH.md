# Dispatch Reliability Design (`DISPATCH.md`)

This document specifies Teammate's unified **Dispatch** subsystem shared by **Team Chat** (`@mention`) and **MCP** (`tmate_dispatch_pane`).

## 1. Ownership & Invariants

- **Target-pane owner is authoritative**: A `Dispatch` record is created, persisted (SQLite `dispatches` table), and advanced exclusively by the daemon (`tmated`) that owns `resolved_pane_id`.
- **Stable IDs on wire**: Every cross-machine reference uses stable IDs (`NodeId`, `pane-*`, `team-*`, `msg-*`), never mutable `server_id` slugs or `wN/tN/pN` indices.
- **No silent drops, no silent execution timeouts**:
  - Unresolvable, exited, or offline targets transition immediately to `Undelivered` with a structured `error_code` / `error_message`.
  - Long-running tasks never auto-fail on a wall-clock timeout; quiet panes (>10 minutes without output/hook activity) surface a subtle muted quiet indicator (`quiet >Xm`) rather than a failure.
- **Zero idle CPU**: All waits (`AwaitDispatch`, MCP `tmate_await_dispatch`, Desktop animations) are strictly event-driven (`tokio::sync::Notify`, L1 `dispatch.updated` push, demand-driven animation loop that exits immediately when idle).

## 2. State Machine

```
                  ┌──► Undelivered (target missing / exited / runner offline / write failed)
                  │
Queued ──► Delivered ──► Running ──► Done (exit_code / agent turn complete)
   │           │            ├──► NoSignal (shell pane without OSC 133 D after 5s)
   │           │            └──► Cancelled (user / MCP cancel)
   └───────────┴──► Cancelled
```

- **Agent `context` mode**: Queued into the pane's per-pane hook context (`mcp:<caller_pane_id>` or `team:<team_id>`). Enters `Delivered` when enqueued, `Running` on `TurnStarted` hook, and `Done` on `TurnCompleted` hook.
- **Agent / Shell `pty` mode**: Enters `Delivered` after `tmate-runner` acknowledges the PTY write.
  - For **Agent panes**, transitions to `Running` / `Done` via agent hooks (`TurnStarted` / `TurnCompleted`).
  - For **Shell panes**, `tmate-runner` parses **OSC `133;D[;<exit_code>]`** (FinalTerm / shell integration prompt marker) and piggybacks `shell_command_done: Option<ShellCommandDone>` on L2 `RunnerResponse::Output`. If a shell pane emits neither OSC 133 D nor exit within 5 seconds after PTY delivery, the dispatch settles as `NoSignal` (honestly reporting that shell completion cannot be detected without shell integration).

## 3. Protocol Layers & Security

- **L1 (`ClientRequest` / `ClientResponse` + Subscription)**:
  - `CreateDispatch`, `ListDispatches`, `GetDispatch`, `AwaitDispatch`, `CancelDispatch`
  - `ClientResponse::{Dispatch, Dispatches, DispatchList}`
  - Event push: `event_type = "dispatch.updated"` with serialized `Dispatch` payload.
- **L2 (`tmated` ↔ `tmate-runner`)**:
  - Additive optional field `RunnerResponse::Output.shell_command_done: Option<ShellCommandDone>` (`#[serde(default)]`).
- **L3 (`tmated` ↔ `tmated`)**:
  - Owner forwarding of `CreateDispatch` / `AwaitDispatch` / `CancelDispatch` routed through `tmate_domain::authz::authorize`.
  - `MeshFrame::DispatchUpdated { dispatch }` replicated from owner to peers.
  - **Anti-spoofing**:
    - On `CreateDispatch` with `DispatchOrigin::Mcp { caller_pane_id }`, the owner verifies that `caller_pane_id` belongs to the authenticated mTLS Mesh peer (`unauthorized_caller_pane` otherwise).
    - Receivers of `MeshFrame::DispatchUpdated` verify that the sender is the owner of `dispatch.target_node_id` / `resolved_pane_id`; forged updates from non-owner peers are silently ignored.
  - **Mirror payload privacy**: Non-owner mirrors store only a bounded `payload_preview` (≤200 chars), keeping full payloads on the owner daemon.

## 4. MCP Tools & Caller Feedback

- `tmate_dispatch_pane`: Always creates a tracked `Dispatch` and returns `dispatch_id`, `resolved_pane_id`, `addr`, and `server_id`.
- `tmate_await_dispatch`: Event-driven wait for one or more `dispatch_id`s until terminal state or `timeout_s` (capped at `600` s).
- `tmate_list_dispatches`: Filter by `origin` (`"me"` | `"all"`), status, and inspect `quiet_seconds`.
- `tmate_cancel_dispatch`: Cancels a non-terminal dispatch (marks `Cancelled`; never injects raw `Ctrl-C`).
- **Automatic feedback**: When an MCP-originated dispatch reaches a terminal state, the owner (or caller's daemon via Mesh replication) injects a concise one-line `[teammate] dispatch <id> ... <status>` summary into the caller pane's next hook turn.

## 5. Desktop Visual Feedback (§7.1)

- **Team Chat dispatch cards**: Clear status pill + hover tooltip (`Sent` / `Waiting for next turn` / `Running` / `Done` / `Undelivered` / `No signal` / `Cancelled`), ≤300 ms delivery fade-in, quiet >10m muted indicator, and no Interrupt/Ctrl-C buttons (users open the target pane to interrupt directly).
- **Target pane**: Calm 2 px top accent bar with a slow 2.4 s breathing wave while any dispatch is `Running` on that pane (static accent when `TMATE_REDUCED_MOTION=1` or `PREFERS_REDUCED_MOTION=1`).
- **Workspace sidebar**: Text-free 6 px status dot (warning for `Undelivered`, primary accent for `Running`) with tooltip and click-to-jump back to the originating Team Chat message (highlighting its card border).
