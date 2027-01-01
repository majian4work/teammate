# Right Vertical Tool Rail & Synced Agent-Managed Todos (`TODO_PANEL.md`)

Status: **Approved** (`docs/design/DECISIONS.md`, 2027-01-01)

## 1. Goals & Non-Goals

- **Goals**:
  1. Give users an always-reachable, clutter-free view of upcoming work (**Todo**), grouped by Agent by default, directly beside terminals and Team Chat.
  2. Replace the top-bar Inspector toggle button and internal horizontal `Files | Changes` tab bar with a **right-edge vertical Tool Rail** mirroring the left Activity Bar.
  3. Expose minimal, pane-scoped MCP tools (`tmate_todo_list`, `tmate_todo_add`, `tmate_todo_update`, `tmate_todo_delete`) and CLI `tmate todo` so coding agents automatically add, update, group, and close todos without editing user-global configs.
- **Non-Goals**:
  - No project management suite (no Gantt, sprints, assignees with permissions, comments threads, or rich Markdown editors).
  - No L0 or L2 protocol changes.

## 2. Domain Model & Ownership (`crates/domain`, `crates/storage`, `crates/protocol`)

- **Owner-Authoritative**: `tmated` owns persistence (SQLite `todos` table + causal/L3 replication, Expand-Contract `storage_schema` `v1` → `v2`: the idempotent v2 Expand creates `todos` and replays Todo causal events already in the log, e.g. relayed by an N-1 build; downgrading below v2 requires the pre-upgrade DB backup; each inbound Todo event and its projection commit in one SQLite transaction) and emits L1 subscription events (`todo.updated`). Desktop and CLI are pure presenters/clients via `crates/client`.
- **Stable-ID Rule**: Cross-machine references use only stable IDs (`todo-*`, `NodeId`, `team-*`, `ws-*`, `pane-*`), never mutable `server_id` slugs or ephemeral `wN`/`tN`/`pN`. Every L3 struct carries `#[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")] pub extra`.
- **`TodoItem` fields**:
  - `id: String` (`todo-<hex>`)
  - `title: String` (concise single-line summary, trimmed, bounded length)
  - `status: TodoStatus` (`Pending` | `InProgress` | `Blocked` | `Done`)
  - `priority: TodoPriority` (`P0` | `P1` | `P2`, default `P2`)
  - `note: Option<String>` (short optional context or blocker reason)
  - `assignee_pane_id: Option<String>` (stable `pane-*` if bound to a live/known pane)
  - `assignee_label: Option<String>` (display alias snapshot, e.g. `dev-win`, `lead`, so historical/offline todos keep a readable group header)
  - `workspace_id: Option<String>` (`ws-*`)
  - `team_id: Option<String>` (`team-*`)
  - `created_by_pane_id: Option<String>`
  - `created_at_ms: i64`, `updated_at_ms: i64`, `deleted: bool` (tombstone for L3 sync)
  - `extra: serde_json::Map<String, serde_json::Value>`

## 3. Protocol, MCP & CLI

- **L1 (`crates/protocol/src/lib.rs`, additive `#[serde(default)]`)**:
  - `ClientRequest::ListTodos { team_id, workspace_id, assignee, include_done }`
  - `ClientRequest::CreateTodo { title, priority, note, assignee_pane_id, assignee_label, workspace_id, team_id }`
  - `ClientRequest::UpdateTodo { id, title, status, priority, note, assignee_pane_id, assignee_label, workspace_id, team_id }`
  - `ClientRequest::DeleteTodo { id }`
  - `ClientResponse::Todo(TodoItem)` / `ClientResponse::Todos(Vec<TodoItem>)`
  - L1 subscription notification on todo mutation (`todo.updated`).
- **L3 (`crates/mesh-sync`)**:
  - Replicate `TodoItem` via existing causal sync (`entity_type = "todo"`, LWW by HLC, tombstone `deleted = true`), preserving `extra` across `N-1` relays. Older `N-1` peers safely ignore unknown causal entity types.
- **MCP (`apps/daemon/src/agent_control.rs`, injected strictly per-pane under `<data_dir>/agent-hooks/<pane_id>/`)**:
  - `tmate_todo_list(scope?, assignee?, status?, include_done?)`
  - `tmate_todo_add(title, priority?, assignee?, note?, workspace_id?, team_id?)`
  - `tmate_todo_update(id, title?, status?, priority?, assignee?, note?)`
  - `tmate_todo_delete(id)`
  - When `assignee` is a team alias (e.g. `@dev-win` or `dev-win`), `tmated` resolves the matching member's `pane_id` and records `assignee_label` cleanly without trusting client-spoofed caller identity.
- **CLI (`apps/cli`)**:
  - `tmate todo ls [--all] [--assignee <name>] [--json]`
  - `tmate todo add <title> [--priority p0|p1|p2] [--assignee <name>] [--note <text>]`
  - `tmate todo update <id> [--status pending|in_progress|blocked|done] [--priority ...] [--assignee ...] [--title ...] [--note ...]`
  - `tmate todo rm <id>`
- **Skill guidance**:
  - Update `.agents/skills/dev-team/SKILL.md` so lead and implementer agents use `tmate_todo_*` to create, claim, mark blocked, and complete shared todos.

## 4. Desktop UI Specification (`apps/desktop`, `docs/DESIGN.md`, `ui-craft`)

### 4.1 Right Vertical Tool Rail (Mirrors Left Activity Bar)
- **Remove**:
  1. Top-bar Inspector toggle button in the terminal header.
  2. Internal horizontal `Files | Changes` tab bar inside the right drawer.
  3. Redundant drawer-header close/collapse button.
- **Add**:
  - A right-edge vertical Tool Rail (`title_bar` / `tab_bar` surface + `border_l_1`, matching the left Activity Bar width & icon button geometry).
  - **Workspaces view**: shows 3 icon-only buttons with tooltips: `Files`, `Changes`, `Todo`.
  - **Teams view**: shows `Todo` so the user can view/manage todos alongside Team Chat.
  - **Single-click toggle semantics**:
    - Drawer closed → click any icon opens the drawer on that tool.
    - Drawer open → click the active icon collapses the drawer; click another icon switches directly to that tool (clearing stale previews/filters/menus per `docs/DESIGN.md`).
  - `Todo` icon displays a compact unread/open badge count only when open count > 0.

### 4.2 Drawer Header & Todo Panel Body
- **Drawer Header (38px)**:
  - Left: active tool title (`Files` / `Changes` / `Todo` — no duplication because the vertical rail is icon-only).
  - Right: at most 2 Tier-1 controls for the active tool (for `Todo`: grouping selector `By Agent` / `By Status` / `Flat` + `+` icon-only button; hide `+` when empty and show centered empty-state primary CTA `Add todo`).
- **Scope strip (compact, only when relevant)**:
  - `Current` (current Workspace / Team) vs `All`, defaulting to `Current` in Workspaces/Teams with an associated Team/Workspace, falling back to `All`.
- **Grouped List (`By Agent` default)**:
  - **Group header (single compact row, no nested card box)**: 20px deterministic-color avatar (reusing Team Chat IM `chart_1..5` hash) + Agent alias (`Unassigned` for unassigned) + compact `active/open` count + disclosure chevron. Groups with an `InProgress` todo sort first.
  - **Todo row (1 line primary, expandable note on click, `pr_3` scrollbar safety)**:
    - Left: clickable status icon (`○` Pending / `◉` InProgress accent / `⊘` Blocked warning / `✓` Done muted strikethrough).
    - Middle: single-line truncated title (click expands short `note`).
    - Right (anchored): P0/P1 compact badge (omit P2 to reduce noise); conditional `Jump to Pane` icon to its left so right-edge alignment never jitters.
  - **Completed section**: collapsed by default at the bottom (`Completed (N)`).
  - **Context menu (Tier 2 / Tier 3)**: `In Progress`, `Blocked`, `Done`, `Assign to Agent…`, `Jump to Pane`, `Edit`, separator, `Delete`.
  - **Quick add**: clicking `+` reveals a 1-line inline input (`Enter` submits, `Esc` cancels).
- **Performance & On-Demand Fetching**:
  - Zero UI-thread blocking (`cx.background_executor()` only).
  - Never fetch `Files`, `Changes`, or `Todo` while the drawer is closed or displaying another tool.
  - All user-facing strings localized in `crates/i18n` (`en` + `zh-CN`); update `docs/DESIGN.md` and `docs/USER_GUIDE.md`.

## 5. Phased Delivery

- **Phase 1 (Backend + Protocol + MCP + CLI + Skill)**: `TodoItem` domain/SQLite/L1/L3 sync + golden snapshots + 4 MCP tools + `tmate todo` CLI + `dev-team` skill update.
- **Phase 2 (Desktop Right Tool Rail + Todo Panel UI)**: Replace top Inspector toggle & horizontal sub-tabs with the mirrored Right Tool Rail (`Files` / `Changes` / `Todo`), implement the `Todo` panel with `By Agent` grouping, inline add, context menu, i18n, `DESIGN.md`/`USER_GUIDE.md`, and Computer Use real-screenshot redline verification.
