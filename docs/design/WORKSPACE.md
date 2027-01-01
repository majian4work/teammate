# Workspace Container Design (`docs/design/WORKSPACE.md`)

> **Status**: Approved (user-approved design change by `@majian4work`, 2026-12-30; reviewed by `t12`, supersedes FU95 + FU96).
> **Scope**: Workspace identity, owner-side Lead election, live `root_path`, New/Join semantics across Desktop/CLI/MCP, Team Chat `@mention` & default aliases, and L1/L3/Storage compatibility. *(Agent Memory / Hindsight and Mesh handoff are intentionally out of scope — Agent Memory will be designed separately, and Mesh handoff is being removed in FU100.)*

---

## 1. Foundational Principles (to be added to `AGENTS.md §1`)

1. **Owner-Authoritative Synced State**: Every state that must stay consistent across clients or Mesh peers is decided, persisted, and replicated exclusively by the owning `tmated`. Desktop and CLI are pure presenters — they never run local election logic or store synced state in machine-local prefs.
2. **ID-Only Identity, Display-Only Name**: A Workspace is identified solely by its stable ID `ws-*` (and human/agent short address `server/wN`, always resolved just before use). Its `name` is a pure UI display attribute that may duplicate across workspaces and change on `cd`; no protocol field, storage key, lookup, grouping, or filesystem path may depend on `name`.

---

## 2. Why the Previous Design Broke

- **Path-uniqueness vs. dynamic `cd` contradiction**: Workspaces were deduplicated by `(server_id, normalized root_path)` while `root_path` stayed frozen at creation time and display `name` / Files panel followed Lead `cd`. A home-directory workspace (`~`) that ran `cd foo` displayed as `foo` while permanently occupying `~`; opening another `foo` created two workspaces both displayed as `foo`; and clicking "New workspace" on an already-used directory silently created a Tab instead of a Workspace.
- **Dual Lead election**: Desktop ran sticky Lead election (`apps/desktop/src/lib.rs` + local prefs `workspace_lead_sessions` / `workspace_root_paths`) while `tmated` independently picked the lowest `(tab_num, pane_num, id)` (`apps/daemon/src/handlers/workspaces.rs`). Closing `t1` and opening a new tab (which reuses `t1`) caused `tmated` to treat the new `t1` as Lead (renaming the workspace on its `cd`), while Desktop still displayed the home icon on `t2`.

---

## 3. Core Model: Workspace = Container

### 3.1 Identity
- Primary key: `WorkspaceRecord.id` (`ws-<hex>`).
- Short address: `server_id/wN` (1-based smallest-free integer among live workspaces on `server_id`).
- **No `(server_id, root_path)` uniqueness constraint**: Multiple workspaces on the same server may freely point to the same directory (e.g., two independent workspaces both started in `~` or in the same repo).

### 3.2 Owner-Only Sticky Lead Election (`lead_pane_id`)
Add a replicated field on `WorkspaceRecord` (`crates/domain/src/lib.rs`):

```rust
/// Stable pane ID of the currently elected Lead pane, decided exclusively by the owning `tmated`.
#[serde(default, skip_serializing_if = "Option::is_none")]
pub lead_pane_id: Option<PaneId>,
```

**Election algorithm (runs ONLY on the Workspace's owner `tmated`)**:
- Candidate set: all live panes in `workspace_id` where `!matches!(status, PaneStatus::Completed | PaneStatus::Failed)` and not a Self-Evolve pane (matching Desktop's existing `is_self_evolve_pane` rule).
- Sort order when selecting a fallback: `(tab_num, pane_num, created_at, id)` ascending.
- **Rules**:
  1. **Sticky**: If `ws.lead_pane_id` is `Some(cur)` and `cur` is still in the live candidate set, keep `cur` unchanged (opening a new tab that reuses `t1` never steals Lead from `t2`).
  2. **Same-tab succession**: If the previous Lead `prev` exited/stopped and other live panes remain in `prev.tab_num`, pick the first live pane in `prev.tab_num` with `pane_num > prev.pane_num`, wrapping to the lowest `pane_num` in `prev.tab_num`.
  3. **Next-tab succession**: If `prev.tab_num` has no live panes left, pick the first live pane with `tab_num > prev.tab_num` (ordered by `(tab_num, pane_num, created_at, id)`), wrapping to the lowest overall live pane.
  4. **Initial / missing previous Lead**: Pick the lowest live pane by `(tab_num, pane_num, created_at, id)`.
  5. **No live panes**: `lead_pane_id = None`.

**Owner election triggers**:
- Pane created (`CreatePane`) — if `ws.lead_pane_id` is `None` (or stale), elect and persist.
- Pane exited / stopped / failed (`StopPane`, runner exit / orphan cleanup) — if the exited pane was `ws.lead_pane_id` (or `lead_pane_id` is `None`), re-elect and persist.
- Daemon startup backfill (`backfill_local_workspace_lead_and_names`) — for locally owned workspaces whose `lead_pane_id` is `None` or not live, elect and sync `root_path` / `name`.

**Desktop cleanup**:
- Delete local `elect_workspace_lead_pane`, `workspace_lead_sessions`, and `workspace_root_paths` from `apps/desktop` and its prefs (unpublished local state; delete directly).
- Desktop renders the Lead `House` icon strictly from `ws.lead_pane_id == Some(pane.id)` and reads Files/Changes root & sidebar name strictly from `WorkspaceRecord`.
- Add a static regression test in `apps/desktop/src/lib.rs` asserting Desktop contains no local Lead election function or `workspace_lead_sessions` / `workspace_root_paths` prefs.

### 3.3 Live `root_path` & Auto-Name
- `WorkspaceRecord.root_path` is the **Lead pane's live `working_dir`** (normalized via `normalize_workspace_path`), no longer frozen at creation time.
- On the owner `tmated`, whenever:
  - the Lead pane's `working_dir` changes (OSC 7 / Windows OSC 9;9 / Linux `/proc/<pid>/cwd`), OR
  - Lead succession selects a new Lead pane with a non-empty `working_dir`,
  the owner updates `ws.root_path = new_cwd`, recomputes `ws.name = compute_local_workspace_auto_name(&ws.root_path)` when `!ws.name_pinned`, persists via `persist_local_workspace(&ws)` (which publishes an L3 causal update), and emits `workspace.updated` (pushed over L1 subscription stream).
- When `ws.name_pinned == true`, `ws.root_path` still follows Lead `cd` (so `Files`/`Changes` and hover tooltips stay accurate), while `ws.name` stays locked until the user clicks "Reset to auto name".
- Non-Lead panes may `cd` freely without changing `ws.root_path` or `ws.name`.

---

## 4. Creating vs. Joining a Workspace

### 4.1 Wire Protocol (`L1` & `L3` Owner Forwarding)

Add an additive field to `ClientRequest::CreatePane` (`crates/protocol/src/lib.rs`):

```rust
CreatePane {
    server_id: ServerId,
    working_dir: String,
    workspace_name: Option<String>,
    title: Option<String>,
    runtime: RuntimeKind,
    use_devcontainer: bool,
    aliases: Vec<String>,
    venv: Option<String>,
    #[serde(default)]
    extra_args: Vec<String>,
    #[serde(default)]
    workspace_id: Option<WorkspaceId>,
    #[serde(default)]
    tab_num: Option<u32>,
    #[serde(default)]
    cols: Option<u16>,
    #[serde(default)]
    rows: Option<u16>,
    /// When `true`, always allocate a brand-new Workspace (`ws-*`, smallest-free `wN`)
    /// even if another Workspace on `server_id` currently has the same `root_path`.
    #[serde(default)]
    new_workspace: bool,
}
```

- `new_workspace` defaults to `false` for backward compatibility with existing `N-1` clients.
- Forwarded unchanged when `tmated` forwards `CreatePane` to a remote Mesh owner peer.
- Reject `new_workspace == true` combined with a non-empty `workspace_id` with `ClientResponse::Error { code: "invalid_request", ... }`.

### 4.2 Resolution Precedence on Owner `tmated`

When handling `CreatePane` locally on the owning `tmated`:
1. **Explicit `workspace_id`** (non-empty): resolve by `ws-*` ID (or `wN` if passed from CLI/MCP resolution layer) → open a new Tab (or split `tab_num`) inside that existing Workspace. Return `not_found` if it does not exist.
2. **`new_workspace == true`**: always call `store.create_workspace(...)` to create a brand-new `WorkspaceRecord` (new `ws-*` and smallest-free `wN`), set its initial `lead_pane_id = Some(pane_id)` and `root_path = resolved_working_dir`.
3. **Default (`workspace_id` absent and `new_workspace == false`)** (CLI / MCP convenience path):
   - Find all existing workspaces on `server_id` whose normalized `root_path` equals `normalize_workspace_path(&resolved_working_dir)`.
   - If **one** matches → join it (new Tab).
   - If **multiple** match → pick the workspace whose Lead pane is **most recently active**:
     1. Highest `lead_pane.updated_at` (for workspaces with a live `lead_pane_id`),
     2. Tie-break: highest `ws.updated_at`,
     3. Tie-break: lowest `ws.workspace_num`, then `ws.id`.
   - If **none** match → create a new Workspace.

### 4.3 Desktop UX Changes
- **New Workspace modal** (`Ctrl+K` → `New workspace`):
  - Always sends `new_workspace: true`.
  - Default directory: server's `default_workspace_root` (if non-empty), otherwise `"~"` — never uses the active pane's `working_dir`, and no longer skips existing-workspace directories (since the same directory can host multiple workspaces).
  - **Remove** FU95's inline "This directory is already workspace …" hint, dynamic "Open Tab" button label, `ActionOpenTab` / `NewWorkspaceExistingDirHint` i18n keys, and the empty-cwd skip logic. Keep empty-cwd submit guard so a blank input cannot be submitted.
- **Sidebar server `+` button** (`create_new_pane_on_server`): sends `new_workspace: true` with `~` (so clicking `+` next to a server always opens a new Workspace even if a `~` workspace already exists).
- **Tab bar `+` / `quick_new_terminal`**: continues passing `workspace_id: Some(active_ws_id)` with `new_workspace: false`.

### 4.4 CLI & MCP Rules

| Surface | Join explicit workspace | Always create new workspace | Default (neither specified) |
| :--- | :--- | :--- | :--- |
| **CLI (`tmate shell`, `tmate run`)** | `--workspace <wN\|ws-*>` (resolved on target server) | `--new-workspace` (mutually exclusive with `--workspace`) | Join matching-`root_path` workspace (most recently active Lead if >1), else create new |
| **MCP `tmate_open_pane`** | `workspace_id: "ws-*" \| "wN"` | `new_workspace: true` (errors if `workspace_id` also set) | If `cwd` is **omitted**, open in the **caller pane's workspace**; if `cwd` is **provided**, follow §4.2 step 3 (match `root_path`, most recently active Lead if >1, else create new) |

> **CLI subcommands**: Do **not** add a new `tmate open` subcommand; add `--workspace <wN|ws-*>` and `--new-workspace` directly to existing `tmate shell` and `tmate run`. (Superseded for delegated child panes: the approved Delegation Tree design adds `tmate open --task` / `tmate wait --children`; see `docs/design/DECISIONS.md` 2026-12-30.)

---

## 5. Eliminating Name-as-Identity Usages & Team Chat `@mention` Rules

### 5.1 Team Chat `@mention` Rules (Input-Time Resolution Only)

- **Stable-ID persistence**: Resolution happens **only at input/send time**; the resolved target is stored as stable IDs (`pane_id` / `workspace_id`) in `MentionTarget` (already the current behavior; keep unchanged).
- **Accepted `@` forms (in strict priority order)**:
  1. **Member alias**: `@reviewer` (unique within the Team; always resolves unambiguously).
  2. **Qualified hierarchical address**: `@bmg-dev/w1`, `@bmg-dev/w1/t2`, `@bmg-dev/w1/t2/p1` (using canonical `server` slug).
  3. **Short address**: `@w1`, `@t2`, `@p1` — valid **only when unique** among the Team's members.
  4. **Workspace display name**: `@foo` — valid **only when unique** among the Team's members.
- **Ambiguity rejection (never guess)**:
  - If a token matches more than one member (e.g., two servers both have `w1`, or two members share display name `foo`), **block sending and do not dispatch**.
  - Return a structured ambiguity error (`invalid_request` / ambiguity payload) and display an inline hint in Team Chat listing the candidate members formatted as `name · server/wN` (or `alias · server/wN/tY`).
- **Default member alias on Team join & startup backfill**:
  - When a member joins a Team without an explicit alias, default `alias` = the workspace's current display name at join time.
  - If that alias already exists in the Team, auto-suffix `-2`, `-3`, … to guarantee uniqueness.
  - Once assigned, `alias` is **fixed** and does **not** change when the Lead pane runs `cd`; users can rename it anytime via the member's right-click context menu.
  - **Existing Team members**: On daemon startup reconciliation, the Team owner `tmated` backfills any existing member whose `alias` is empty using the same rule (current workspace name, `-2`/`-3` on collision) and persists/replicates the update.
- **Desktop `@` autocomplete**:
  - Each row renders **alias** (primary text) + **`server/wN/tY`** (muted secondary text), and inserts `@<alias>`.
- **Implementation touchpoints**:
  - `apps/daemon/src/team.rs:1065-1100` (`find_member_by_token`): add `server/wN[/tY[/pZ]]` parsing + ambiguity detection across all forms; allow workspace-name matching only when unique.
  - `apps/daemon/src/team.rs:938`: member label uses `alias` (falling back to address, never raw unvalidated workspace name).
  - `apps/daemon/src/team.rs` (member add handler): assign deduplicated default alias (`name`, `name-2`, `name-3`, …) at join time.
  - `apps/desktop` Team Chat composer & member context menu: autocomplete row format, inline ambiguity candidate hint, and right-click rename alias action.
  - Sync `docs/USER_GUIDE.md §5` (Team Chat).

### 5.2 Other Name-as-Identity Cleanups

| Area | Current Code | New Design |
| :--- | :--- | :--- |
| **`PaneRecord.workspace_name`** | Cached string on `PaneRecord`. | Document & enforce as **display-only cache**; full-repo grep audit (`workspace_name` / `ws.name`) during implementation to verify zero remaining lookup/grouping/key dependencies (outside Agent Memory and legacy Mesh handoff, both out of scope), reported in full in the PR summary. |

*(Agent Memory / Hindsight — `crates/memory`, `RememberNote`/`RecallMemory`/`MemoryEntry`, and `apps/daemon/src/handlers/panes.rs:688` — is explicitly untouched in this change and will be redesigned separately.)*

---

## 6. Storage & Protocol Compatibility

### 6.1 SQLite Storage (`crates/storage`)
- **`workspaces` table** (`crates/storage/src/lib.rs:163`): Schema is already `CREATE TABLE IF NOT EXISTS workspaces (id TEXT PRIMARY KEY, payload_json TEXT NOT NULL, updated_at TEXT NOT NULL)` with **no** unique index on `(server, root_path)`.
  - **No destructive migration required** — existing databases on all three machines continue working untouched.
  - Delete path-based deduplication in `upsert_workspace` (stop deleting other workspaces sharing `(primary_server_id, root_path)`), delete `deduplicate_workspaces`, and replace `ensure_workspace` / `find_workspace_by_server_and_path` with `find_workspaces_by_server_and_path` (returning `Vec<WorkspaceRecord>` for the default CLI/MCP join rule).

### 6.2 Wire Protocol (`L1` / `L3`) & `N-1` Rolling Compatibility
- `v0.4.0` is not yet tagged; **do not bump** `L1_VERSION` or `L3_VERSION` (both stay at `1`).
- Every new wire field uses `#[serde(default)]`:
  - `WorkspaceRecord.lead_pane_id: Option<PaneId>`
  - `ClientRequest::CreatePane.new_workspace: bool`
- **`N-1` behavior**:
  - `N` reading `N-1`: missing `lead_pane_id` → `None` (owner backfills on startup/event); missing `new_workspace` → `false` (preserves old join-or-create default).
  - `N-1` reading/relaying `N`: `WorkspaceRecord` unknown fields (`lead_pane_id`) are preserved across `N-1` L3 relays via `#[serde(flatten)] extra` (added in FU94).
- Update L1/L3 golden JSON snapshots in `crates/protocol` and add cross-version / unknown-field preservation tests.

---

## 7. Documentation & Verification Plan

- **Docs**:
  - Record this approved design change in `docs/design/DECISIONS.md` (date `2026-12-30`, approver `@majian4work`, previous design, new design, reason).
  - Update `AGENTS.md §1` with the two foundational principles and updated Workspace container / owner Lead semantics.
  - Rewrite `docs/USER_GUIDE.md` §2 (`Creating a Workspace` and `How Workspace Path Follows and Locks`): `House` Lead icon, live `root_path` following Lead `cd`, multiple workspaces allowed in the same directory, "New workspace" always creates a new Workspace; sync `docs/USER_GUIDE.md` §5 (Team Chat `@mention` forms, ambiguity hint, default alias & rename).
- **Automated Tests**:
  1. Home directory already has a Workspace → "New workspace" (`new_workspace: true`) creates a new `wN` instead of a Tab.
  2. Close `t1` → Lead moves to `t2`; opening a new Tab reuses `t1` without stealing Lead; `cd` in new `t1` changes neither `name` nor `root_path`; `cd` in `t2` updates both `name` and `root_path`.
  3. Two Workspaces coexist in the same directory without overwriting/deleting each other in storage.
  4. Team `@mention` resolves in priority order (alias → `server/wN[/tY]` → unique short address → unique workspace name), rejects ambiguous tokens without dispatching and returns candidate list, and auto-assigns deduplicated fixed aliases (`name`, `name-2`, …) on join and startup backfill.
  5. Multi-client consistency: all clients observe the same `lead_pane_id` and `root_path` from the owner's `WorkspaceRecord`.
  6. Static guard: `apps/desktop` contains no local Lead election or `workspace_lead_sessions` / `workspace_root_paths` prefs.
  7. L1/L3 golden snapshot + `N-1` unknown-field relay test.
- **Live Verification (Computer Use on Windows)**:
  - Open New Workspace (including when `~` already exists) → new `wN` created;
  - Close Lead tab `t1` → Lead `House` icon moves to `t2`; open new tab reusing `t1` → `House` stays on `t2`;
  - `cd` in `t2` → `House` icon, sidebar name, and Files/Changes root all stay in sync (`en` & `zh-CN` screenshots).
