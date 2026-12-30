# Multi-Client Consistency Design Note (Tracks A & B)

- **Status**: Approved with revisions A1–A5, B1–B3 (`feat/multi-client-consistency`, based on `29ca0bc`)
- **Approval**: Design-change gate approved by `@majian4work` (2026-12-30); recorded in `docs/design/DECISIONS.md`.
- **SQLite Schema**: **No schema version bump (`SCHEMA_VERSION = 1` unchanged)**. All persistence uses existing `meta` keys and `workspaces.payload_json` additive fields.
- **L0 Impact**: **None** (L0 untouched; all additions are additive L1/L3 with `#[serde(default)]`).

---

## Track A — Shared User Settings (`.env` & Dynamic Credentials)

### 1. New Domain Types (`crates/domain/src/lib.rs`)

- **`LwwStamp`** — deterministic per-key tiebreak `(hlc_physical_ms, hlc_logical, node_id)`:
  - `hlc: HlcTimestamp`, `node_id: String`, `#[serde(default)] editor_label: String`
- **`LwwEntry<T>`** — `{ value: T, stamp: LwwStamp, #[serde(default)] deleted: bool }`
- **`EnvOverrideValue`** (A3 — explicit 3-state per-server override, never overloaded onto `deleted`):
  - `#[serde(tag = "op", rename_all = "snake_case")]`
  - `Set { value: String }` — override variable on that server
  - `Unset` — explicitly suppress/unset a global variable on that server
  - `Inherit` — remove server-specific override so the server inherits global again
- **`DynamicCredSetting`** — `{ enabled: bool, #[serde(default)] source_node_id: Option<String>, #[serde(default)] source_label: Option<String> }` (zero secret material)
- **`SharedUserSettingsDoc`** — Mesh-wide document merged per-key by `LwwStamp`:
  - `#[serde(default)] master_enabled: Option<LwwEntry<bool>>`
  - `#[serde(default)] global_vars: BTreeMap<String, LwwEntry<String>>` (key = env var name; `deleted: true` = removed from global)
  - `#[serde(default)] server_overrides: BTreeMap<String, BTreeMap<String, LwwEntry<EnvOverrideValue>>>` (keyed by target `server_node_id` -> var name)
  - `#[serde(default)] server_disabled: BTreeMap<String, LwwEntry<bool>>` (keyed by target `server_node_id`)
  - `#[serde(default)] dynamic_creds: BTreeMap<DynamicCredentialKind, LwwEntry<DynamicCredSetting>>`
  - `#[serde(default)] revision: u64` (local monotonic view counter, not compared across nodes)
- **`UserSettingsAvailability`** (enum): `Available`, `WaitingForClient` (no holder online after restart; server runs with empty `.env` until any holder syncs).
- **`SharedUserSettingsView`** (L1 response payload to Desktop/CLI):
  - `doc: SharedUserSettingsDoc`, `availability: UserSettingsAvailability`, `#[serde(default)] has_local_backup: bool`, `#[serde(default)] source_online: BTreeMap<DynamicCredentialKind, bool>`

### 2. Wire Additions (`crates/protocol/src/lib.rs`)

- **L3 (`MeshFrame`, paired mTLS only, NEVER written to `causal_events` SQLite)**:
  - `SyncUserSettings { #[serde(default)] doc: SharedUserSettingsDoc }` — exchanged bidirectionally on `sync_one_peer` / startup / edit. Receiver merges per-key LWW in memory and replies with `SyncUserSettings { doc: merged }`.
  - **Rolling upgrade (A1)**: When a peer responds `Unsupported` (N-1 peer without `SyncUserSettings`), the sender falls back to pushing **that peer's materialized env** (`global + peer's own override`) via `ForwardRequest(SyncRemoteDotenv)` — tagged `// COMPAT(sunset: v0.6.0, scope: l3, reason: ...)`. Incoming `SyncRemoteDotenv` is applied only when the receiver has no `SharedUserSettingsDoc` yet (otherwise no-op `Ok`).
  - `SyncDynamicVars { kind: DynamicCredentialKind, source_node_id: String, #[serde(default)] source_instance_id: Option<String>, #[serde(default)] vars: BTreeMap<String, String>, #[serde(default)] generation: u64 }` — sent **only** by the designated `source_node_id` when enabled. **Receiver auth (A2)**: MUST verify the mTLS-authenticated peer `node_id == doc.dynamic_creds[kind].source_node_id` and monotonic `generation` per `(kind, source_node_id, source_instance_id)` (resetting the watermark when `source_instance_id` advances on source restart while rejecting retired instance IDs). Held strictly in memory in a dedicated `dynamic_vars` slot separate from `.env`.
- **L1 (`ClientRequest` / `ClientResponse`)**:
  - `GetSharedUserSettings` -> `ClientResponse::SharedUserSettings(SharedUserSettingsView)`
  - `UpdateSharedUserSettings { patch: SharedUserSettingsPatch }` -> `ClientResponse::SharedUserSettings(SharedUserSettingsView)`
  - `ImportLocalSettingsBackup` -> `ClientResponse::SharedUserSettings(SharedUserSettingsView)`
  - **Legacy `SaveDotenvConfig` adapter (A4)**: diffs incoming `DotenvConfig` against the current `SharedUserSettingsDoc` and assigns new `LwwStamp`s **only** to keys whose value/state actually changed (never restamps unchanged keys).

### 3. Storage & Secret Rules (A5)

- **Editing / Holder nodes**: Any node where the user has ever edited settings locally (`meta["user_settings_is_holder"] = "1"`) persists the **entire merged `SharedUserSettingsDoc`** (including keys edited by other clients) to `meta["user_settings_doc"]`, and updates it on every subsequent sync.
- **Non-editing nodes**: Strictly **memory-only** (`Arc<RwLock<SharedUserSettingsState>>` in `TmatedEngine`); never writes `.env` values to SQLite (`meta` or `causal_events`). On restart, state starts as `WaitingForClient` and re-acquires `SharedUserSettingsDoc` over paired mTLS from the first online peer carrying it.
- **Joining node with pre-existing local `dotenv_config`**: Mesh doc wins on first sync; pre-existing local `dotenv_config` is archived once to `meta["dotenv_config_local_backup"]`, surfacing `has_local_backup = true` + an **Import** action in UI.
- **Dynamic credentials (`GH_TOKEN`, `SSH Agent`)**: toggle records `source_node_id` (default = enabling client); UI shows source node + online/offline status and allows explicit switch; when source is offline, UI displays offline source and never silently falls back.
- **Conflict UX**: each key's `LwwStamp.editor_label` is shown subtly in the Environment view when edited by another client (no merge modal).

---

## Track B — Unified Split Layout Across Clients

### 1. Ownership & L3 Choice (B1, B2)

- **Choice**: Add an additive `#[serde(default, skip_serializing_if = "BTreeMap::is_empty")] pub tab_layouts: BTreeMap<u32, TabLayout>` field directly on **`WorkspaceRecord`** (keyed by `tab_num: u32`).
- **Owner-only write invariant (B2)**: Audited all `WorkspaceRecord` write sites (`ScanWorkspace` forwards to owner and preserves `existing.tab_layouts`; `SetWorkspaceAutoCheckpoint` forwards to owner; `ApplyWorkspaceDelta` runs on target owner; `SplitPane` / `UpdateTabLayout` / `CreatePane` / `ClosePane` / `RemovePane` forward to owner). No non-owner node ever emits a `"workspace"` causal event for a remote workspace, so `tab_layouts` cannot be clobbered by whole-record LWW.
- **N-1 compatibility**: N-1 peers ignore the unknown `tab_layouts` field and render the default single-pane view.

### 2. New Domain Types (`crates/domain/src/lib.rs`)

- **`SplitDirection`** (`#[serde(rename_all = "snake_case")]`, B3):
  - `Row` — side-by-side left/right
  - `Column` — stacked top/bottom
- **`LayoutNode`** (`#[serde(tag = "kind", rename_all = "snake_case")]`):
  - `Leaf { pane_id: PaneId }` (stable `pane-*` ID)
  - `Split { direction: SplitDirection, ratio: f32, first: Box<LayoutNode>, second: Box<LayoutNode> }` (`ratio` clamped to `0.1..=0.9`, relative only)
- **`TabLayout`**:
  - `root: LayoutNode`
  - `#[serde(default)] updated_at_ms: i64`
- **Owner-side invariants (B1)**:
  - `TabLayout::reconcile_with_panes(&live_pane_ids)` ensures every `Leaf.pane_id` exists in live panes of `(workspace_id, tab_num)` and appears at most once; closing a pane collapses its parent `Split` into the surviving sibling.
  - When the **last** live pane in `(workspace_id, tab_num)` closes/exits/is removed, the owner MUST delete `workspace.tab_layouts.remove(&tab_num)` so a future tab reusing `tab_num` never inherits the old layout.

### 3. Wire Additions (`crates/protocol/src/lib.rs`)

- **L1 (`ClientRequest`, owner-forwarded via existing `MeshFrame::ForwardRequest`)**:
  - `SplitPane { target_pane_id: PaneId, direction: SplitDirection, #[serde(default)] runtime: Option<RuntimeKind>, #[serde(default)] title: Option<String>, #[serde(default)] ratio: Option<f32> }` -> `ClientResponse::PaneCreated(PaneRecord)`
  - `UpdateTabLayout { workspace_id: WorkspaceId, tab_num: u32, layout: TabLayout }` -> `ClientResponse::Ok` (committed once on divider drag release, never streamed)
- **Desktop local-only state**: active/focused `pane_id` and pane zoom/maximize toggle remain strictly local UI state (never replicated).

---

## Track C — Owner-Authoritative Workspace Naming & Mesh-Synced Pin State

- **Ownership & L3 Sync**: Add `#[serde(default, skip_serializing_if = "is_false")] pub name_pinned: bool` directly on `WorkspaceRecord`, owned exclusively by the Workspace's owner daemon (`primary_server_id`) and replicated across Mesh peers via existing `"workspace"` L3 causal events (zero SQLite schema bump, zero L0 change).
- **Owner-Side Auto-Naming**: `compute_workspace_auto_name(path, home_dir, is_windows)` (`crates/domain`) derives the default name using the **owner's** OS semantics (`~` for owner home, basename for directories, `C:\` / `/` for roots, share name for UNC `\\server\share`). The owner daemon auto-updates `WorkspaceRecord.name` (without mutating `WorkspaceRecord.root_path`) on creation, startup backfill, and Lead-pane CWD changes strictly while `!ws.name_pinned`.
- **Wire Addition (`crates/protocol/src/lib.rs`)**:
  - L1 `ClientRequest::RenameWorkspace { workspace_id: WorkspaceId, #[serde(default)] name: Option<String> }` -> `ClientResponse::Workspace(WorkspaceRecord)` (owner-forwarded via `MeshFrame::ForwardRequest`). `Some(non_empty)` trims, sets `name`, and pins (`name_pinned = true`); `None`/empty unpins (`name_pinned = false`) and immediately re-derives `name` from the Lead pane's live CWD (or `root_path`).
- **Desktop Rendering & Migration**: Desktop renders `WorkspaceRecord.name` directly and drives both the sidebar lock icon and context-menu **Reset to auto name** strictly from `WorkspaceRecord.name_pinned` on every Mesh client. For N-1 peers with empty `name`, Desktop falls back to `compute_workspace_auto_name` using the owner's `ServerRecord.capabilities.os` (never viewer OS/HOME). Legacy local `session_group_aliases` entries in `ui-prefs.conf` are migrated once asynchronously via `RenameWorkspace`, removing each local entry only after the owner confirms the write.

---

## Stable-ID Wire Rule & Multi-User Readiness

### 1. Stable-ID Rule (L1 / L3 Wire Types)

- Every **new** L1/L3 wire type MUST key cross-machine references strictly by stable identifiers (`NodeId`, `ws-*`, `pane-*`, `team-*`), never by the `server_id` slug or ephemeral `wN`/`tN`/`pN` indexes.
- `server_id` slugs are display / local aliases and may later be namespaced per user. Existing Epoch 1 slug-keyed fields remain unchanged for `N`/`N-1` wire compatibility until an explicit future migration.

### 2. Future: Multi-User / Sharing / Scoped Sync

- **Implicit Single Default User**: In Epoch 1 (`v0.4.0`), all paired nodes operate under an implicit single default user (`PeerIdentity.user_id == None`). All inbound Mesh entry points already route through the single `tmate_domain::authz::authorize(peer, action, resource)` chokepoint (enforced by static guard tests), and `Action::CredentialRelay` is documented and tested to **never cross a user boundary**.
- **Per-Scope Sync**: Future multi-user sharing will partition Mesh state replication (`GossipPeers`, `SyncRequest`/`SyncBatch`, `SharedUserSettingsDoc`, Team Chat) by explicit authorization scopes rather than flat mesh-wide replication.
- **Capability-Gated**: Multi-user identity attestations and scoped sync will be negotiated post-handshake via L3 capabilities (without altering the frozen L0 mTLS cert/pairing format).
- **N-1 Compatibility**: `N-1` nodes that do not advertise multi-user/scope capabilities remain in the implicit default scope and continue operating normally.
