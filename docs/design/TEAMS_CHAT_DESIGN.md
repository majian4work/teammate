# Teammate Teams & Team Chat Design Plan

## 1. Vision & Core Positioning

Evolve the UI-only `VirtualSessionGroup` (`vgroup`) into a first-class, daemon-managed **`Team`** entity synced across the Mesh, with a dedicated **Team Chat** page:

- **Team Chat = Command Center**: A group chat where the user writes natural-language prompts and uses `@` mentions to address any member workspace, tab, or pane across local and remote servers.
- **Terminal Panes = Live Cockpit**: Every dispatched message routes into real `tmate-runner` PTYs (shells or coding agents). Clicking any `@mention` or task card jumps straight to the live interactive pane—never a black box.
- **Backward Compatibility with Handoff**: Existing cross-machine handoff replica chains (`Active / Standby / Outdated / Diverged` + `generation`) are preserved as optional replica metadata inside a Team (or auto-created Team on Handoff) so zero existing Handoff / Remote Verify behavior is lost.

---

## 2. Domain Model (`crates/domain`)

All new structs use `#[serde(default)]` for `N` / `N-1` wire compatibility.

```rust
pub struct Team {
    pub id: String,                      // e.g. "team_<ulid>"
    pub name: String,                    // e.g. "payments-v2"
    pub description: String,
    pub members: Vec<TeamMember>,
    /// Optional handoff replica tracking (replaces UI-only VirtualSessionGroup).
    #[serde(default)]
    pub handoff_generation: u64,
    #[serde(default)]
    pub active_group_id: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

pub struct TeamMember {
    pub id: String,
    pub server_id: String,
    pub workspace_id: String,            // session_group_id / workspace
    /// Optional handle alias for @mentions (e.g. "backend", "gpu-test").
    /// Defaults to workspace name or short id (w1).
    #[serde(default)]
    pub alias: String,
    /// Optional role hint (e.g. "Coder", "Reviewer", "Test Runner").
    #[serde(default)]
    pub role_label: String,
    /// Handoff replica state (only used when linked via Handoff).
    #[serde(default)]
    pub synced_generation: u64,
    #[serde(default)]
    pub local_dirty: bool,
}

pub enum MentionTarget {
    All,
    Workspace { server_id: String, workspace_id: String, label: String },
    Tab { server_id: String, workspace_id: String, tab_id: String, label: String },
    Pane { server_id: String, session_id: String, label: String },
}

pub struct TeamMessage {
    pub id: String,
    pub team_id: String,
    pub author: TeamMessageAuthor,       // User | Member { server_id, session_id, label } | System
    pub body: String,                    // Raw markdown / prompt text
    #[serde(default)]
    pub mentions: Vec<MentionTarget>,
    #[serde(default)]
    pub dispatches: Vec<TeamDispatch>,   // One per resolved target pane
    pub created_at_ms: i64,
}

pub struct TeamDispatch {
    pub id: String,
    pub message_id: String,
    pub target: MentionTarget,
    pub resolved_session_id: String,     // Concrete runner PTY session ID
    pub resolved_server_id: String,
    pub status: DispatchStatus,          // Queued | Running | Done | Failed | Cancelled
    #[serde(default)]
    pub output_excerpt: String,          // ANSI-stripped summary / tail of turn output
    #[serde(default)]
    pub started_at_ms: i64,
    #[serde(default)]
    pub finished_at_ms: Option<i64>,
}
```

---

## 3. `@` Addressing & Resolution Rules

In the Team Chat composer, typing `@` opens an inline autocomplete popup ranked by recency and scoped to the current Team:

| Syntax | Resolves to | Example |
|---|---|---|
| `@all` | Primary (active/lead) pane of every member workspace in the Team | `@all git status` |
| `@<alias>` / `@<workspace>` / `@w1` | Active tab's focused/agent pane in that workspace (auto-spawns default shell/agent if none running? Configurable, default: error badge + one-click "Start Session") | `@backend fix the 500 on /pay` |
| `@t2` / `@<workspace>/t2` | Focused pane in tab `t2` | `@backend/t2 run cargo test` |
| `@p3` / `@<workspace>/p3` | Exact pane `p3` (`session_id`) | `@p3 check nvidia-smi` |

Multiple mentions in one message (e.g. `@backend @frontend align the /v2/orders schema`) fan out into parallel `TeamDispatch` entries attached to that single `TeamMessage`.

---

## 4. Execution & Reply Loop (Two-Tier Strategy)

### Tier 1 (V1 — Universal, Works with Any CLI Agent or Shell)
1. **Dispatch**: `tmated` resolves each `MentionTarget` to `(server_id, session_id)`.
   - Local target: sends prompt + `\r` (or bracketed paste for multiline prompts) directly to `tmate-runner`.
   - Remote target: forwards via existing mTLS Mesh relay (`SessionInput`).
2. **Turn Capture (No ANSI Flood)**:
   - Before injecting input, record the target pane's current VT snapshot / ring-buffer cursor (`seq_start`).
   - Monitor output delta for that pane:
     - Transition `Running` → `Done` when:
       - **Agent panes** (Copilot / Claude / Codex): existing `AgentActivityState` transitions `Working -> Idle / NeedsInput` (or quiet timeout, e.g. 2.5s after prompt return).
       - **Shell panes**: quiet timeout after output stops / shell prompt returns.
   - Strip ANSI escape sequences and spinner control lines (`\r`), extract a clean collapsible excerpt (e.g. last 40 lines / 4 KB), and persist it on `TeamDispatch.output_excerpt`.
3. **Live UI Feedback**:
   - The user's message renders immediately in Team Chat with attached **Dispatch Cards** (`Running` spinner → `Done` checkmark / `Failed` badge, collapsible output preview, and **"Jump to Pane"** button).

### Tier 2 (V2 — Structured Agent-to-Agent Collaboration)
- Expose a lightweight CLI subcommand `tmate team post --team <id> [--reply-to <msg_id>] "<summary>"` (and optional MCP tool) with `TMATE_TEAM_ID` / `TMATE_DISPATCH_ID` injected into member PTY environments.
- Agents can post clean structured replies directly into Team Chat and even `@mention` another teammate pane (with a loop guard / max hop depth, default `max_hops = 3`, and user confirmation policy for destructive cross-pane chains).

---

## 5. Storage, Protocol & Crate Boundaries

Respecting `AGENTS.md` strictly:
- **`crates/domain`**: `Team`, `TeamMember`, `TeamMessage`, `TeamDispatch`, `MentionTarget`, `DispatchStatus`.
- **`crates/storage`** (Expand-Contract SQLite migration, additive only):
  - `CREATE TABLE IF NOT EXISTS teams (id TEXT PRIMARY KEY, json TEXT NOT NULL, updated_at INTEGER NOT NULL)`
  - `CREATE TABLE IF NOT EXISTS team_messages (id TEXT PRIMARY KEY, team_id TEXT NOT NULL, created_at INTEGER NOT NULL, json TEXT NOT NULL)` + index `(team_id, created_at)`
- **`crates/protocol`** (`#[serde(default)]` on all new fields, additive enum variants):
  - `ClientRequest`: `ListTeams`, `CreateTeam`, `UpdateTeam`, `DeleteTeam`, `AddTeamMember`, `RemoveTeamMember`, `ListTeamMessages { team_id, limit, before_ms }`, `SendTeamMessage { team_id, body, mentions }`, `CancelTeamDispatch { dispatch_id }`.
  - `DaemonEvent` / `MeshSync`: `TeamUpdated`, `TeamMessageCreated`, `TeamDispatchUpdated`.
- **`crates/tmate-client`**: Typed client methods mirroring the new `ClientRequest` variants (`apps/desktop` and `apps/tmate` never touch `server-core`/`storage`).
- **`crates/server-core`**: Team CRUD, `@mention` parser & resolver, local/remote dispatch fan-out, VT delta watcher for `Running -> Done` excerpt capture, Mesh replication.
- **`crates/i18n`**: All new UI strings in both `en` and `zh-CN`.
- **`crates/ui`**:
  - Sidebar: Replace "Virtual Groups" section with **"Teams"** (each Team shows member count, live active indicator, and opens Team Chat on click; expanding a Team still lists its member workspaces/sessions or lets you jump to them).
  - Main area: New **Team Chat** view (`crates/ui/src/team_chat.rs` or section in `views.rs`), using `cx.theme()` semantic tokens only:
    - Header: Team name, member pills (clickable to jump to pane / see online status), `+ Add Member`, `Sync / Handoff` quick action when applicable.
    - Message stream: User messages, Member reply / Dispatch Cards with status pill, collapsible ANSI-cleaned output, and `Open Pane` button.
    - Composer: Multiline input + `@` autocomplete popover (`@all`, workspaces, tabs, panes) + `Enter` to send / `Shift+Enter` newline.

---

## 6. Phased Implementation Plan

### Phase 1 — Backend Foundation (`Team` replaces `VirtualGroup` storage)
- Add `Team`, `TeamMember`, `TeamMessage`, `TeamDispatch` to `crates/domain`.
- Add `teams` and `team_messages` tables in `crates/storage` (Expand-Contract).
- Add additive RPC variants in `crates/protocol` and `crates/tmate-client`.
- Implement Team CRUD + one-time migration helper (UI imports existing `virtual_session_groups` into `tmated` Teams on first launch).
- Unit tests in `storage` and `server-core`.

### Phase 2 — Dispatch Engine & Turn Output Capture
- Implement `@mention` resolver (`@all`, `@alias`, `@wX`, `@tY`, `@pZ`) in `crates/server-core`.
- Implement local + Mesh-relayed PTY injection (bracketed paste for multiline).
- Implement VT delta capture & ANSI/spinner stripping + idle/completion detection to populate `TeamDispatch.output_excerpt` and emit `TeamDispatchUpdated`.
- E2E test in `crates/server-core/tests/` covering local & 2-node Mesh dispatch.

### Phase 3 — Desktop Team Chat UI & Sidebar Evolution
- Replace sidebar Virtual Group section with **Teams** (preserving Handoff badges & actions).
- Build **Team Chat** view: header + member pills, message feed with live Dispatch Cards, `Jump to Pane` navigation, and `@` autocomplete composer.
- Add `en` and `zh-CN` i18n strings in `crates/i18n`.
- Add CLI support in `apps/tmate` (`tmate team list`, `tmate team send <team> "@p1 ..."`).

### Phase 4 (V2) — Structured Agent Replies & Agent-to-Agent Handoff
- Inject `TMATE_TEAM_ID` / `TMATE_DISPATCH_ID` into runner env.
- Add `tmate team post` (and optional MCP bridge) so coding agents post clean markdown summaries and can `@mention` peer panes with configurable hop-limit & approval guard.

---

## 7. Confirmed Decisions
1. **Team membership is 1:N (one workspace belongs to at most one Team)**: eliminates cross-team preemption, keeps sidebar hierarchy clean, and maps 1:1 with Handoff replica chains.
2. **Per-pane FIFO dispatch queue**: within a Team, if a target `session_id` already has a `Running` dispatch (or is `Working`), new dispatches enter `Queued` with UI controls to `Cancel` or `Interrupt & Send` — preventing interleaved PTY input.
3. **No empty workspaces**: a live workspace always has ≥1 tab/pane; closing its last tab closes the workspace. Closed/offline Team members appear dimmed in `@` autocomplete (not dispatchable) with a clean remove/reopen indicator.
4. **Multiline prompt delivery**: use bracketed paste (`\x1b[200~...\x1b[201~` + `\r`) by default so CLI agents treat multiline prompts as a single turn.
5. **Multi-UI Node Identity (`node_id` replaces `"local"`) & User-Editable Server Names**:
   - **Canonical identity = `node_id`**: All persisted & Mesh-synced records (`TeamMember`, `SessionRecord`, `WorkspaceRecord`, `TeamDispatch`, Handoff links) reference a server by its globally unique `node_id` — never the relative string `"local"`, so multiple Desktop UIs on different machines share an unambiguous view of the Mesh.
   - **UI display**: Each server renders its user-chosen custom name (falling back to hostname), never a bare `"Local"` label; whichever server matches the connected daemon's `status.node_id` is pinned at the top with a subtle **`This device` / `本机`** badge.
   - **Backward-compatible `"local"` alias**: Local IPC & CLI requests may still pass `"local"`, which `tmated` resolves to `self.node_id` at the ingress boundary.
   - **Custom server renaming**: Users can rename any server (including the current device) from the UI or CLI (`RenameServer { server_id, display_name }`). The custom name is stored in `tmated` SQLite (`custom_display_name` with `#[serde(default)]`) and replicated over Mesh via LWW/causal sync, without ever modifying `~/.ssh/config` or breaking `node_id`-based references and `@` routing.
