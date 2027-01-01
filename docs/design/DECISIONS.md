# Architectural Design Decisions (`DECISIONS.md`)

This log records every user-approved architectural or ownership change governed by the **Design Change Gate** in [`AGENTS.md`](../../AGENTS.md). Every release tag MUST diff this file since the previous tag and confirm each entry is user-approved.

---

## 2026-12 — Three-Layer Protocol Architecture (`L0` / `L1` / `L2`)

- **Decision**: Separate all wire protocols into three layers: **L0 Bootstrap / Upgrade Plane** (`crates/protocol/src/l0.rs`, Mesh `Hello` / control-only session, Runner `Hello` / re-attach) with independent `L0_VERSION` range negotiation (`l0_supported: [min, max]`, compat window `>= 12 months` or `>= 2 minor releases`), **L1 Full Control Plane** (`ClientRequest`/`ClientResponse`), and **L2 Data Plane** (PTY streams, events, Mesh sync, file/diff transfer). When even L0 ranges have no overlap, fall back to manual / SSH bootstrap reinstall.
- **Previous design**: Single shared `PROTOCOL_VERSION` for all IPC, Mesh, and Runner handshakes; incompatible local or remote daemons failed or disconnected without an in-band upgrade/restart channel.
- **Reason**: Keep incompatible servers visible and upgradeable/restartable directly from Desktop UI and CLI without freezing the entire protocol forever.
- **Approver**: `@majian4work` (user)

## 2026-12 — `tmated` Owns Upgrade, Restart, and Rollback Lifecycle

- **Decision**: `tmated` directly owns its own upgrade, restart, and rollback lifecycle via a single unified installation layout and restart path: in-place binary replacement preserving `*.prev` (including on first-ever upgrade), pre-upgrade SQLite WAL backup, and a detached self-restart + L0 `ControlHello` health-check helper that automatically restores `*.prev` and the DB backup on failure. Remote restarts (`MeshFrame::ControlRestart`) use the same detached self-restart path, with SSH fallback when Mesh is unreachable.
- **Previous design**: Intermediate draft delegated release upgrades and restarts to an external `tmate-supervisor` binary writing into a separate `versions/` + `current.json` directory that `tmate-client` auto-spawn did not read.
- **Reason**: Eliminate dual install/restart paths where killing and auto-spawning `tmated` reverted to the old binary, and guarantee first-upgrade rollback works without a resident supervisor daemon.
- **Approver**: `@majian4work` (user)

## 2026-12 — Retire `tmate-supervisor` into `tmate evolve`

- **Decision**: Delete the `apps/supervisor` crate and remove `tmate-supervisor` from all release bundles, installers, CI, and L0 wire strings (`self_upgrade` / `in_place_release` / `self_restart`). Fold self-evolve Preview and Sandbox trial launching into the `tmate` CLI as `tmate evolve trial` and `tmate evolve sandbox-trial` (using `ClientRequest::BackupDatabase` over IPC so `apps/cli` stays decoupled from `tmate-storage`).
- **Previous design**: Standalone `tmate-supervisor` binary shipped in server and desktop bundles for both online upgrades and self-evolve trials.
- **Reason**: Once `tmated` owns its own lifecycle, a separate resident supervisor binary is redundant packaging and architectural surface; self-evolve trials belong naturally in `tmate evolve`.
- **Approver**: `@majian4work` (user)

## 2026-12 — `tmated` Owns Self-Evolve Worktree & Branch Deletion (`ClientRequest::DeleteSelfEvolveWorktree`)

- **Decision**: Add `ClientRequest::DeleteSelfEvolveWorktree { workspace_id }` (returning `ClientResponse::Ok`) in `crates/protocol` so `tmated` exclusively owns terminating panes, validating the worktree path strictly inside `<data_dir>/self-evolve-worktrees/` and branch prefix `self-evolve/*`, running `git worktree remove --force` + `git branch -D`, and deleting the workspace and pane records from SQLite.
- **Previous design**: No wire request existed for Self-Evolve worktree cleanup; desktop had no way to delete a Self-Evolve worktree without either executing `git` directly in `apps/desktop` or leaving stale daemon records.
- **Reason**: Preserves `tmated` as the single owner of workspace/pane lifecycle and filesystem mutations, keeps `apps/desktop` strictly a thin `tmate-client` consumer, and centralizes strict path/branch safety guards inside `crates/self-evolve` + `tmated`.
- **Approver**: `@majian4work` (user)

## 2026-12-29 — Epoch 1 Clean Reset (`v0.4.0` Baseline)

- **Decision**: Declare `v0.4.0` as **Epoch 1** (`epoch: 1`), reset all protocol layer versions to `1`, compress SQLite migrations into a single **baseline `v1`** (auto-tagging matching existing dev databases to preserve local data), remove all pre-`v0.4.0` legacy detection/shutdown heuristics and `COMPAT(sunset: ...)` shims, and classify any peer without `epoch` as **Foreign** (offering SSH reinstall only). Pre-`v0.4.0` GitHub Releases and tags will be deleted upon user confirmation at release time; application SemVer stays at `0.4.0` (never reset to `0.1.0`).
- **Previous design**: Carried pre-L0 heuristic probes (bare EOF + `GossipPeers`), legacy v1→v2 shutdown fallback, pre-`0.4` UI branches, and incremental historical SQLite migrations.
- **Reason**: Eliminates accumulated pre-release compatibility debt before `v0.4.0` freezes the L0 wire contract, giving Epoch 1 a clean, auditable baseline.
- **Approver**: `@majian4work` (user)

## 2026-12-29 — Four-Layer Protocol Architecture (`L0` / `L1` / `L2` / `L3`)

- **Decision**: Partition wire protocols into four explicit layers based on endpoints and required version-skew tolerance (superseding the earlier three-layer split):
  - **L0** (Bootstrap / Lifecycle / Artifacts, `v1`, `epoch: 1`): any process ↔ `tmated` + frozen SSH contract; calendar compatibility window **≥ 12 months / ≥ 2 minor releases**; additive optional fields only; carries `BuildInfo`, `Stage`/`Activate`, `ListArtifacts`/`FetchArtifact`/`PushArtifact`, `OpStatus`/`OpProgress`.
  - **L1** (Local Control, `v1`): Desktop/CLI ↔ local `tmated`; `N` / `N-1`; short-lived RPCs + long-lived subscription stream.
  - **L2** (`tmated` ↔ `tmate-runner`, `v1`): PTY I/O, re-attach, transparent Agent HTTP forwarding frames, bounded hook queue drain; compatible for the full lifetime of any running older `tmate-runner` (retired only after the last old runner exits); reuses L0 framing and range negotiation.
  - **L3** (Mesh Data Plane, `v1`): `tmated` ↔ `tmated`; `N` / `N-1` with per-capability negotiation and `#[serde(flatten)] extra` unknown-field preservation.
- **Previous design**: Three-layer split (`L0`/`L1`/`L2`) where `L2` mixed runner PTY framing and Mesh causal sync despite incompatible lifetime constraints, and binary upgrade frames were dropped in L0 control-only sessions.
- **Reason**: Separates runner process-lifetime compatibility from cross-machine Mesh `N`/`N-1` sync, keeps L0 minimal yet wire-complete for cross-version artifact delivery, and enforces static isolation (`L0` independent of `L1`/`L2`/`L3`; `L2` independent of `L1`/`L3`).
- **Approver**: `@majian4work` (user)

## 2026-12-29 — Sink Agent Access Point (MCP & Hooks) into `tmate-runner`

- **Decision**: Move the Agent Control loopback HTTP endpoint and per-pane authentication token from `tmated` into `tmate-runner`. Each runner binds a loopback HTTP/1.1 port with a per-runner token that lives as long as the runner (≥ agent lifetime), forwards MCP HTTP requests/responses (including streaming/SSE) transparently to `tmated` over L2 without parsing MCP, handles `/hook` (direct HTTP for Claude Code; `tmate-runner hook-emit` for Copilot/Codex/Gemini) with a bounded in-runner queue drained over L2 after `tmated` reconnects, and waits up to ~30 s on in-flight MCP requests during `tmated` restarts. Remove `tmated`'s Agent Control HTTP listener, global hook token, and `X-Tmate-Pane-Id` header trust.
- **Previous design**: `tmated` bound `127.0.0.1:0` with a random global token on every startup, causing live agents inside `tmate-runner` to lose MCP and hook connectivity whenever `tmated` restarted or upgraded.
- **Reason**: Makes agent URLs and tokens immutable across `tmated` restarts/upgrades, binds pane identity cryptographically to the runner without forgeable headers, and keeps `tmate-runner` content-agnostic and free of SQLite/Mesh/GUI dependencies.
- **Approver**: `@majian4work` (user)

## 2026-12-29 — Desktop Long-Lived L1 Subscription Stream

- **Decision**: Add a single long-lived L1 subscription stream (`Subscribe { since_revision }` → monotonic revision-tagged event push + `Resync` on gap) between Desktop (and `tmate watch`) and local `tmated`, pushing workspace/tab/pane/team updates, agent/attention state, update status, credential detection changes, and visible-Pane terminal output (non-visible Panes receive a lightweight dirty flag). Keep request/response RPCs on short-lived connections, remove Desktop periodic polling timers and 60/180 ms PTY polling, and show a subtle "Reconnecting" state with `50 ms` → `1 s` exponential backoff on disconnect.
- **Previous design**: Desktop opened a new IPC connection on periodic timers to re-fetch snapshots and short-polled terminal output every 60/180 ms, causing idle CPU overhead, delayed credential/state updates, and delayed restart detection.
- **Reason**: Eliminates idle polling, delivers immediate UI updates (including `gh` login detection and `tmated` restart awareness), and cleanly separates push streaming from stateless request/response RPCs.
- **Approver**: `@majian4work` (user)

## 2026-12-29 — Linux Artifact Sources (`a + c`)

- **Decision**: Supply Linux development and upgrade artifacts via two complementary sources integrated into the L0 Artifact Resolution Fallback Chain: **(a)** local builds performed on any Linux Mesh node automatically register in that node's artifact cache for direct P2P/relayed distribution across Mesh, and **(c)** CI publishes a rolling `dev` prerelease (not marked `latest`) on `main` commits.
- **Previous design**: Ad-hoc local dev sync scripts and GitHub Release downloads only, with no shared Mesh artifact cache or rolling `dev` channel.
- **Reason**: Source (a) works offline inside private LAN/Mesh clusters with zero external dependency, while source (c) provides zero-manual-effort cross-platform builds from CI.
- **Approver**: `@majian4work` (user)

## 2026-12-29 — Agent Hooks Are Always Per-Launch; Never Write User-Global Agent Config

- **Decision**: Remove `ensure_copilot_user_hook_installed` completely so Teammate never writes user-global agent configuration (`~/.copilot`, `~/.claude`, `CODEX_HOME`, `~/.gemini`) or user shell rc files. All agent hooks and MCP configs are materialized strictly per-pane under `<data_dir>/agent-hooks/<pane_id>/` and injected per-launch: Copilot CLI via `--plugin-dir` + `--additional-mcp-config`, Claude Code via `--settings` + `--mcp-config`, Codex CLI via `-c` overrides (`SessionFlags` TOML layer for both MCP and hooks), and Gemini CLI via `GEMINI_CLI_SYSTEM_DEFAULTS_PATH` (`systemDefaults` merge layer). For Login Shell panes (the primary user path), `materialize_agent_wiring` materializes all four agents' per-pane files and exposes `TMATE_AGENT_WIRING_DIR`, while Teammate's pane-scoped shell integration (`pwsh`, `bash`, `zsh`) defines `copilot`, `claude`, `codex`, and `gemini` wrappers (bypassable via `TMATE_NO_AGENT_WRAP=1`).
- **Previous design**: `tmated` wrote `~/.copilot/hooks/teammate.json` globally for Copilot CLI, Login Shell panes received no MCP wiring, and Codex/Gemini wrote unused `*-hooks.json` files without a CLI loading mechanism.
- **Reason**: Sandbox/dev instances could corrupt global Copilot hooks for unrelated sessions on the machine, manually typed agents in Login Shell panes lacked Teammate MCP, and Codex/Gemini hooks were never loaded. Per-launch wiring isolates every pane cleanly and leaves user-global configs untouched.
- **Approver**: `@majian4work` (user)

## 2026-12-30 — Workspace as Container, Owner-Authoritative Sticky Lead, and Live `root_path`

- **Decision**: Redefine a Workspace as a lightweight container identified solely by its stable ID `ws-*` (and ephemeral short address `server/wN`), dropping the `(server_id, normalized root_path)` uniqueness constraint so multiple workspaces can coexist in the same directory (`ClientRequest::CreatePane.new_workspace = true` always creates a new Workspace). Move sticky Lead pane election exclusively into the Workspace's owner `tmated` (`WorkspaceRecord.lead_pane_id`), update `WorkspaceRecord.root_path` live when the Lead pane runs `cd` or changes (recomputing auto `name` unless `name_pinned`), delete Desktop's local Lead election and `workspace_lead_sessions`/`workspace_root_paths` prefs, and tighten Team Chat `@mention` to input-time resolution with fixed deduplicated member aliases (`name`, `name-2`, …) and ambiguity rejection. See [`docs/design/WORKSPACE.md`](WORKSPACE.md).
- **Previous design**: Workspaces were deduplicated by `(server_id, normalized root_path)` in `crates/storage` while `root_path` stayed frozen at creation time; Desktop ran its own sticky Lead election in local prefs while `tmated` picked the lowest `(tab_num, pane_num, id)`; Team `@mention` fallbacks relied on `workspace_name`.
- **Reason**: Eliminates the contradiction between path-uniqueness and dynamic `cd`, stops Desktop and `tmated` from disagreeing on which Tab is Lead after closing/reusing `t1`, makes "New workspace" always create a real Workspace, and prevents duplicate workspace display names from colliding in Team Chat.
- **Approver**: `@majian4work` (user)

## 2026-12-29 — Piggyback Live Pane Metadata on L2 `RunnerResponse::Output`

- **Decision**: Extend L2 `RunnerResponse::Output` with additive optional fields (`working_dir`, `detected_agent`, `detected_agent_checked`) populated on non-empty PTY output and exit frames, and remove `tmated`'s 2.5 s `pane_metadata_watcher` polling loop completely. `tmate-runner` tracks live OSC 7 / Windows OSC 9;9 CWD updates alongside OS CWD and child-agent detection so `tmated` emits `pane.updated` / `pane.exited` directly when L2 output/exit signals arrive. `tmated` always keeps an event-driven L2 `ReadOutput` long-poll watcher attached to every local `Running`/`Starting` pane regardless of `active_l1_subscribers` (using a 30 s idle long-poll timeout and dropping raw PTY bytes when no L1 subscriber is connected), so pane exits, CWD changes, and detected-agent updates persist, emit events, and replicate over Mesh immediately even without a Desktop client.
- **Previous design**: `tmated` spawned a 2.5 s `pane_metadata_watcher` loop calling `RunnerRequest::GetInfo` on every local pane to detect exits, CWD changes, and manually launched agents in Login Shell panes, and only ran L2 output pumps while `active_l1_subscribers > 0`.
- **Reason**: Eliminates periodic daemon-to-runner metadata polling (zero idle CPU / 1 Hz wakeups) while keeping headless servers, Team Chat, and remote Mesh views up to date without a connected Desktop client, and preserving L2 backward/forward compatibility via `#[serde(default, skip_serializing_if = ...)]`.
- **Approver**: `@majian4work (user), approved retroactively on 2026-12-29 after implementation in 43886f7`

## 2026-12-29 — Extract Terminal Emulator into Standalone `crates/term` (`tmate-term`)

- **Decision**: Extract the GPUI/`alacritty_terminal` VT100 terminal emulator from `apps/desktop/src/term/` into a standalone workspace crate `crates/term` (`tmate-term`) with a minimal public API consumed by `apps/desktop`, zero reverse dependency on `apps/desktop`, and desktop static guards extended to scan `crates/term/src/**/*.rs`.
- **Previous design**: Terminal emulator (`grid`, `element`, `glyphs`, `keys`, `palette`) lived inline inside `apps/desktop/src/term/` with `alacritty_terminal` as a direct dependency of `apps/desktop`.
- **Reason**: Clearer crate boundaries (`alacritty_terminal` isolated in `tmate-term`) and a standalone term test loop (`cargo test -p tmate-term` without building desktop); measured `tmate-desktop` incremental build on Linux unchanged (~1.7 s before and after, fresh edit per run).
- **Approver**: `@majian4work` (user)

## 2026-12-29 — Delegate Foreign SSH Bootstrap to Same-Platform Epoch-1 Peer First, Fallback to L0 Artifact Fetch

- **Decision**: When updating a Foreign (pre-Epoch-1) target over SSH, the initiator first delegates `ExecuteRemoteBootstrap` over Mesh (L3 owner-forwarding style, capability-negotiated with `#[serde(default)]` fields) to an online Epoch-1 peer matching the target's `os/arch`, so that peer pushes its own binaries directly over its own SSH credentials. If no matching peer is available or delegation fails (unreachable, missing SSH credentials, or SSH failure), the initiator falls back to fetching the target-platform binaries from that peer via L0 `ListArtifacts`/`FetchArtifactChunk` (chunked, SHA-256 verified) and pushing them over the initiator's own SSH connection. CLI and Desktop surface the actual executor (e.g. `Updated via bmg-dev` / `由 bmg-dev 更新`).
- **Previous design**: Only the initiator ran SSH bootstrap directly, pulling cross-platform artifacts exclusively from GitHub Releases.
- **Reason**: Shortest path with direct same-platform P2P delivery and no unnecessary coordinator relay, while preserving a reliable L0 artifact-fetch fallback when the peer lacks SSH access to the target.
- **Approver**: `@majian4work` (user)

## 2026-12-30 — Unified Mesh Canonical Server Naming (Scheme A)

- **Decision**: Unify every Mesh-joined server's primary display name across the entire Mesh to its canonical Mesh slug (`server_slug`), matching its hierarchical address (`<server_id>/wX/tY/pZ`). Machine-local SSH aliases and `Custom` names are never shown on sidebar primary rows and never overwrite a joined peer's `display_name`; they appear solely as secondary metadata in the **Servers** page subtitle (`SSH alias: <alias>`) when different from the Mesh canonical name. Unjoined `SshConfig` / `Custom` servers (which have no `server_slug` yet) continue displaying their alias. On first-time SSH bootstrap/join of an unclaimed node (`server_slug_claimed == false`), the initiator's SSH/Custom alias is automatically claimed as the target's canonical Mesh name (via the existing join-token `desired_slug` + `HelloAck.assigned_server_slug` path, with `-2` collision suffixing); already-claimed nodes (`server_slug_claimed == true`) retain their existing canonical name. No new L3 wire concepts are introduced.
- **Previous design**: `link_mesh_peer_aliases` and `reconcile_ssh_config_servers` overwrote `display_name` with local `~/.ssh/config` aliases, causing the same Mesh machine to display under different names on different hosts and diverging from its Mesh address.
- **Reason**: Keeps server names consistent across every machine, sidebar, Servers page, modal, and Team Chat address while still letting users recognize their local SSH alias in server details and automatically adopting intuitive aliases on first-time onboarding.
- **Approver**: `@majian4work` (user)

## 2026-12-30 — Multi-Client Consistency: Shared User Settings & Unified Tab Split Layouts

- **Decision**:
  - **Shared User Settings (Track A)**: Replace per-node `sync_peer_envs` full-env pushes with a single Mesh-wide `SharedUserSettingsDoc` (global `.env`, 3-state per-server overrides `Set`/`Unset`/`Inherit` keyed by `server_node_id`, and dynamic-credential toggles with explicit `source_node_id`) merged per-key via LWW `(HLC, node_id)`. Replicate over paired mTLS via additive L3 `MeshFrame::SyncUserSettings` strictly in memory on non-editing nodes (never written to `causal_events` SQLite); only nodes where the user has edited settings locally persist the full merged document. Dynamic credentials (`GH_TOKEN`, SSH agent) never persist/replicate secret material in the document: only the designated `source_node_id` pushes ephemeral tokens in memory via `MeshFrame::SyncDynamicVars` (receiver verifies mTLS peer identity + monotonic `generation`). For N-1 rolling upgrades, continue pushing materialized per-peer env via `SyncRemoteDotenv` (`COMPAT(sunset: v0.6.0, scope: l3)`).
  - **Unified Split Layouts (Track B)**: Store `tab_layouts: BTreeMap<u32, TabLayout>` (`SplitDirection::Row | Column`, relative `ratio`, leaves keyed by stable `pane-*` IDs) as an additive `#[serde(default)]` field on `WorkspaceRecord`, owned exclusively by the workspace's owner server and synced via existing `"workspace"` L3 causal events. Clients send `SplitPane` / `UpdateTabLayout` via owner forwarding; closing the last pane in a tab removes `tab_layouts[tab_num]`; focus and zoom remain local-only UI state.
- **Previous design**: Each node owned an isolated `dotenv_config` and pushed its entire `.env` + `GH_TOKEN` into peers' single shared `cred_proxy_state` slot (causing concurrent clients to overwrite each other), and split pane layouts did not exist as a shared owner-managed tab model.
- **Reason**: Multiple Desktop/CLI clients attached to the same Mesh now see consistent `.env`, dynamic credential sources, and split layouts without clobbering each other or persisting secrets on non-editing server disks.
- **Approver**: `@majian4work` (user)

## 2026-12-30 — Owner-Authoritative Workspace Naming & Mesh-Synced Pin State

- **Decision**: Make Workspace display names (`WorkspaceRecord.name`) and pin state (`#[serde(default, skip_serializing_if = "is_false")] pub name_pinned: bool`) exclusively owned by the Workspace's owner daemon (`primary_server_id`), synced across all Mesh peers via existing `"workspace"` L3 causal events, and mutated via additive L1 `ClientRequest::RenameWorkspace { workspace_id, name: Option<String> }` (owner-forwarded via `MeshFrame::ForwardRequest`). Only the owner daemon derives auto-names (`compute_workspace_auto_name`, using the owner's OS and `HOME`/`USERPROFILE` semantics so Windows paths never mis-parse on Linux viewers) when `!name_pinned` on workspace creation, startup backfill, and Lead-pane CWD changes. Desktop renders `WorkspaceRecord.name` and drives the lock indicator + **Reset to auto name** context-menu item strictly from `WorkspaceRecord.name_pinned` across all Mesh clients (falling back to owner-OS auto-naming only for N-1 peers with empty `name`), and performs a one-time idempotent migration of legacy local `session_group_aliases` entries (removing each local entry only after owner confirmation).
- **Previous design**: Desktop computed remote Workspace display names locally from `root_path` using the viewer's `std::path::Path` (causing Windows `C:\Users\...\code` paths to render verbatim on Linux viewers) and stored custom workspace aliases strictly in machine-local `ui-prefs.conf` (`session_name.<ws_id>`), so renamed workspaces and lock indicators did not sync across Mesh clients.
- **Reason**: Guarantees every Mesh client (Linux, Windows, macOS) displays the exact same Workspace name and pin indicator regardless of viewer OS, keeps all Workspace mutations strictly owner-authoritative (invariant B2), and requires zero SQLite schema bump or L0 change.
- **Approver**: `@majian4work` (user)

## 2026-12-30 — Multi-User Readiness Prep: Single Authorization Chokepoint & Stable-ID Wire Rule

- **Decision**:
  - **Single Authorization Chokepoint (`tmate_domain::authz::authorize`)**: Consolidate all inbound Mesh trust checks (`Hello`, `Heartbeat`, L0 `Control*`/artifact/upgrade frames, `ForwardRequest` classified into `PtyAttach`/`PtyInput`/`TeamChatSend`/`CredentialRelay`/`ForwardRequest`, `ApplyWorkspaceDelta`, `SyncUserSettings`, `SyncDynamicVars`, `ExchangeState`, `GossipPeers`, `SyncRequest`, `SyncBatch`) into a single `authorize(peer: &PeerIdentity, action: Action, resource: &ResourceRef) -> Decision` function, guarded by a static test preventing new inbound handlers from bypassing it. Behaviour in single-user Epoch 1 is strictly preserved (implicit single default user, `Allow` for authenticated paired peers respecting L0 `control_only`). `Action::CredentialRelay` is documented and unit-tested to **never cross a user boundary**.
  - **Stable-ID Rule for New L1/L3 Wire Types**: Require all new L1/L3 wire types to key cross-machine references strictly by stable IDs (`NodeId`, `ws-*`, `pane-*`, `team-*`), never by `server_id` slugs or `wN`/`tN`/`pN` indexes (treating `server_id` as a display/local alias that may later be namespaced per user). Existing Epoch 1 slug-keyed types are inventoried without changing wire format.
- **Previous design**: Implicit full trust after pairing with mTLS identity-binding, pairing, and `control_only` checks scattered across `apps/daemon/src/handlers/mesh.rs` and `crates/mesh-sync/src/lib.rs`, and no documented stable-ID rule for new L1/L3 wire types.
- **Reason**: Establishes a clean, auditable authorization boundary and stable-ID wire discipline before `v0.4.0` freezes Epoch 1, so future multi-user identity, sharing, and scoped sync can be added via L3 capabilities without retrofitting scattered handlers or slug-keyed wire schemas.
- **Approver**: `@majian4work` (user)

## 2026-12-30 — Files Panel Live Refresh: Owner-Side Watch & Push Invalidation (FU54)

- **Decision**: Add owner-side non-recursive filesystem watching (`notify` crate — `inotify` on Linux, `ReadDirectoryChangesW` on Windows, FSEvents/kqueue on macOS) in `tmated` (`apps/daemon/src/file_watcher.rs`) with 300 ms trailing debounce, per-viewer `(viewer_id, viewer_node_id)` refcounting, 60 s renewable lease TTL, a hard cap of 64 concurrent watches per daemon, and lazy OS watcher teardown (0% idle CPU when no viewer watches a directory). Add additive L1 `ClientRequest::WatchWorkspaceFiles` / `UnwatchWorkspaceFiles` (owner-forwarded across Mesh and routed through `tmate_domain::authz::authorize`) and lightweight L3 `MeshFrame::WorkspaceFilesChanged { workspace_id, rel_dir }` (no file list payload) re-emitted as L1 `workspace.files_changed` events. Desktop subscribes only while the `Files` tab is visible in an open right inspector, switches/unsubscribes automatically on directory/workspace/tab/panel/view changes or window close, skips re-renders when the re-fetched list is identical, and refreshes the visible inspector tab (`Files` or `Changes`) on window re-activation (focus regained). The `Changes` tab does not use filesystem watching.
- **Previous design**: Navigation-only refresh — the `Files` panel only fetched directory listings on panel open, tab/pane switch, directory entry, or Lead `cd`, so files created or deleted on disk (locally or remotely) never appeared until manual navigation.
- **Reason**: Users expect live directory updates on both local and remote workspaces without remote polling or idle CPU cost; owner-side push invalidation keeps all filesystem watching strictly on the workspace owner daemon.
- **Approver**: `@majian4work` (user)

## 2026-12-30 — Dispatch Reliability: Unified `Dispatch` State Machine, L2 OSC 133 D, L1/L3 Sync & MCP Tools

- **Decision**: Replace fire-and-forget PTY/context dispatch with a unified owner-authoritative `Dispatch` entity (`crates/domain`, SQLite `dispatches` table on owner daemon) shared by Team Chat (`@mention`) and MCP (`tmate_dispatch_pane`).
  - **Lifecycle**: `Queued` → `Delivered` → `Running` → `Done | Undelivered | NoSignal | Cancelled` (`Undelivered` with explicit `error_code` for missing/exited/offline panes, never silent; `NoSignal` after 5 s for shell panes lacking OSC 133 D; zero silent execution timeout).
  - **Delivery & Completion Signals**: Agent `context` mode queues via per-pane hook context and advances strictly on `TurnStarted` / `TurnCompleted` hooks; `pty` mode waits for target PTY write ack (`Delivered`), tracks agent hooks or `tmate-runner` L2 `RunnerResponse::Output.shell_command_done` (OSC `133;D[;<exit_code>]`) for shell panes, and captures `last_activity_at_ms` + bounded `output_excerpt`.
  - **Wire & Security (including 7 approved wire adjustments)**:
    - Additive L1 `ClientRequest::{CreateDispatch, ListDispatches, GetDispatch, AwaitDispatch, CancelDispatch}` and `ClientResponse::{Dispatch, Dispatches, DispatchList}`; L1 subscription event `dispatch.updated`.
    - Additive L2 `RunnerResponse::Output.shell_command_done: Option<ShellCommandDone>` (`#[serde(default)]`).
    - Additive L3 `MeshFrame::DispatchUpdated { dispatch }` (owner-verified: receivers reject forged frames from non-owner peers) and owner-forwarded `CreateDispatch`/`AwaitDispatch` routed through `tmate_domain::authz::authorize`.
    - Stable-ID discipline: cross-machine references use `NodeId` / `pane-*` / `team-*` / `msg-*`; `DispatchOrigin::Mcp { caller_pane_id }` is verified against the authenticated Mesh peer on the owner daemon (`unauthorized_caller_pane` on mismatch).
    - Non-owner mirrors store only a 200-char payload preview (`payload_preview`), while the owner retains full payload and `output_excerpt`.
  - **MCP & Desktop**: `tmate_dispatch_pane` always returns a tracked `dispatch_id`; new `tmate_await_dispatch` (event-driven, `timeout_s <= 600`), `tmate_list_dispatches`, and `tmate_cancel_dispatch` tools; terminal dispatches automatically inject a one-line `[teammate] dispatch ...` summary into the caller pane's next hook turn. Desktop renders calm §7.1 visual feedback (card status + ≤300 ms delivery fade-in, quiet >10m muted indicator, 2 px breathing accent bar on running target panes, text-free clickable sidebar dots, demand-driven animation with 0 idle CPU, reduced-motion support, and no Interrupt/Ctrl-C buttons on cards).
- **Previous design**: `tmate_dispatch_pane` and Team Chat `@mention` wrote directly to PTY or hook context without durable delivery confirmation, running/completion tracking, or cross-node status replication, and Team Chat dispatch cards exposed an Interrupt/Ctrl-C button.
- **Reason**: Makes multi-agent and cross-machine delegation observable and reliable (no silent drops, no polling loops, clear delivery vs. execution states) while keeping ownership strictly on the target pane's daemon.
- **Approver**: `@majian4work` (user)

## 2026-12-30 — Linux User-Level Primary Installation, Removal of `.deb`, and Unified `teammate` App ID

- **Decision**: Make user-level installation (`scripts/install.sh` + `tar.gz` into `~/.local/bin`, `~/.local/share/applications/teammate.desktop`, and `~/.local/share/icons/hicolor/.../teammate.{svg,png}`) the sole primary Linux installation path and drop `.deb` packaging from GitHub Releases. Change the Linux application identifier (`TEAMMATE_APP_ID`, `.desktop` filename, icon name, `StartupWMClass`, and Wayland `app_id`) from `dev.tmate.desktop` to `teammate` so Linux launchers, docks, and Alt+Tab consistently display `Teammate` with its icon (keeping `dev.tmate.desktop` unchanged on Windows/macOS). Add a pre-upgrade install-directory writability check in `tmated` (skipping read-only/system-managed installs cleanly with localized guidance and distinct `Update All` skip reporting), non-blocking duplicate-install detection in `Settings → General` when Desktop and running `tmated` live in different directories, and safe `tmate daemon restart` + `ldd` missing-library hints + legacy `dev.tmate.desktop.*` cleanup in `scripts/install.sh`.
- **Previous design**: GitHub Releases published both `.deb` packages (installing to `/usr/bin`) and `tar.gz` archives, and Linux desktop entries/Wayland `app_id` used `dev.tmate.desktop`.
- **Reason**: Linux desktop menu entries and online self-updates require no root privileges; `.deb` installs in `/usr/bin` broke in-place `tmated` self-upgrades with raw permission errors and caused split-brain duplicate installations alongside `~/.local/bin`.
- **Approver**: `@majian4work` (user)

## 2026-12-30 — Runner-Authoritative Paginated Scrollback & Overlay Scrollbar

- **Decision**: Move full terminal scrollback ownership into `tmate-runner` (`RunnerVtScreen`, configurable `1,000–50,000` lines, default `10,000`, persisted in `tmated` SQLite `meta` key `terminal.scrollback_lines` and broadcast live via L2 `SetScrollbackLines`), shrink Desktop's per-pane `TermGrid` local hot window to `2,000` lines with a 3-page LRU cache (`500` lines/page), and serve older history and full-history `Ctrl+F` search on demand via additive L2 (`ReadHistory`, `SearchHistory`, `SetScrollbackLines`) and L1 (`ReadTerminalHistory`, `SearchTerminalHistory`, `SetTerminalScrollbackLines`, owner-forwarded over Mesh for remote panes) RPCs gated by `CAP_SCROLLBACK_PAGING` with monotonic `history_generation` invalidation. Older runners without `CAP_SCROLLBACK_PAGING` degrade transparently to the local 2,000-line window.
- **Previous design**: Desktop `TermGrid` held `10,000` lines per pane in memory while `tmate-runner` held only `1,000` lines and replayed at most `300` lines on attach/reconnect, causing Desktop memory to scale with pane count and scrollback history to truncate on Desktop restart or cross-client attach.
- **Reason**: Caps Desktop memory regardless of pane count, preserves deep scrollback consistently across Desktop restarts and remote Mesh clients, and keeps `tmate-runner` as the single authoritative owner of live PTY state without changing L0 or SQLite schema version.
- **Approver**: `@majian4work` (user)

## 2026-12-30 — Server Record Self-Authority, Tombstones, and mTLS-Only SSH Binding (FU82)

- **Decision**:
  1. **Server tombstone (`entity_type = "server_tombstone"`)**: `tmate servers rm` appends a causal tombstone (`ServerTombstone { server_id, node_id }`) and broadcasts it via Mesh sync. Applying a tombstone deletes matching local `MeshPeer` rows and blocks third-party causal relays and `GossipPeers` from resurrecting the server; only a fresh self-announcement (`origin_node_id == record.node_id && hlc > tomb_hlc`) or direct authenticated mTLS handshake restores it. Older `N-1` peers safely ignore the unknown causal event type.
  2. **Server record self-authority & `superseded` marking**: A server record's identity, liveness, version, and capabilities are updated only from its own `origin_node_id == record.node_id` causal events or direct mTLS handshakes; third-party relays may only seed missing records and never overwrite existing ones. When a canonical `server_slug` is bound to a new distinct `node_id` (e.g. container rebuild), older distinct-node `MeshPeer` rows sharing that slug are marked `superseded = true` (`#[serde(default)]`) rather than silently conflated.
  3. **mTLS-only SSH record binding**: Unbound `SshConfig`/`Custom` entries may be bound to a Mesh `node_id` only during authenticated direct mTLS bootstrap/join handshakes (`allow_ssh_bind`), never via address/hostname matching in gossip or causal relays. Removing a mis-bound SSH host emits a tombstone and re-seeds the clean unbound `~/.ssh/config` candidate.
  4. **Stale peer visibility**: `MeshPeer` entries offline for `>= 7` days (or `superseded`) display as `Stale` / `Superseded` in Desktop **Servers** for manual removal; records are never auto-deleted.
- **Previous design**: `servers rm` only purged local SQLite and kept a 60 s in-memory `forget_peer` TTL, allowing other Mesh nodes (especially `N-1` peers) to resurrect removed servers via causal replay or `GossipPeers`; third-party gossip/causal relays could overwrite existing server rows and bind unbound `SshConfig` entries purely by IP/hostname match.
- **Reason**: Prevents deleted test/rebuilt servers from being resurrected across the Mesh, stops stale third-party relays from overwriting live server metadata or hijacking unrelated `~/.ssh/config` hosts (e.g. `aifw01`), and makes long-offline or replaced peers clearly distinguishable without risky auto-deletion.
- **Approver**: `@majian4work` (user)

## 2026-12-31 — Removal of Handoff & Remote Verify Primitives (FU100)

- **Decision**: Remove all Handoff and Remote Verify primitives across L1 (`HandoffWorkspace`, `RemoteVerify`, `HandoffReport`), L3 (`ApplyWorkspaceDelta`, `ApplyWorkspaceDeltaAck`), MCP (`tmate_handoff_patch`), CLI (`tmate handoff`, `tmate verify`), `HANDOFF.md` hook injection, `WorkspaceDelta` packaging/apply in `crates/workspace-sync`, and `Team.handoff_generation` / `TeamMember.synced_generation`. Cross-machine work is coordinated by agents themselves (`git`, `tmate_dispatch_pane`); Teammate provides no handoff/remote-verify primitive.
- **Previous design**: `AGENTS.md` §1 stated *"Cross-machine handoff and remote verification are performed directly by agents via MCP Mesh tools"*, backed by `tmate_handoff_patch`, `ClientRequest::HandoffWorkspace` / `RemoteVerify`, `MeshFrame::ApplyWorkspaceDelta`, and `HANDOFF.md` injection.
- **Reason**: Leftover from the earlier removal of Switch Server; the handoff concept no longer exists and agents decide how to coordinate across machines on their own. Removed directly before tagging `v0.4.0` without `COMPAT` shims.
- **Approver**: `@majian4work` (user)

## 2026-12-31 — Removal of Built-In Agent Memory & Hindsight Integration (FU100)

- **Decision**: Remove the entire Agent Memory / Hindsight subsystem: `crates/memory`, L1 RPCs (`RememberNote`, `RecallMemory`, `GetMemoryConfig`, `SetMemoryConfig`, `MemoryConfigView`), `MEMORY_DB_FILENAME` from `ssh_contract.rs` (with L0/SSH golden snapshot updated before `v0.4.0` tag), daemon `memory.db` open and `HINDSIGHT_*` / `TMATE_MEMORY_MCP_URL` env injection, CLI `tmate memory`, and Desktop Labs **Memory** view / `labs_memory_enabled` preference / Hindsight inputs. Existing `memory.db` files on disk and legacy `labs_memory_enabled=` lines in `ui-prefs.conf` are silently ignored. Agents configure their own MCP memory servers directly when needed; Teammate does not participate.
- **Previous design**: Commit `528eeba` introduced local SQLite FTS5 memory (`crates/memory`) + optional Hindsight MCP integration + Labs **Memory** view without design review.
- **Reason**: Unreviewed subsystem that should not be frozen into Epoch 1 protocol before `v0.4.0`; agents already have their own memory mechanisms, and removing it aligns with Teammate's lightweight workbench principles. Any future memory feature can be redesigned additively.
- **Approver**: `@majian4work` (user)

## 2026-12-31 — Removal of Built-In GitHub PR Tracking (`crates/forge`) (FU100)

- **Decision**: Remove the entire GitHub PR tracking feature: `crates/forge`, domain types (`PrId`, `PrState`, `CiStatus`, `ReviewDecision`, `PrRecord`), L1 RPCs (`ListPrs`, `LinkPr`, `SyncPrs`, `PrSyncReport`), L3 `"pr"` causal sync arm, SQLite `prs` table creation and helpers (schema stays `v1`; existing `prs` tables in pre-existing dev databases are silently ignored), terminal output PR link scanning (`auto_link_prs_from_terminal_output`), CLI `tmate prs`, and Desktop Labs **Pull Requests** view / `LinkPr` modal / `labs_prs_enabled` preference / PR i18n entries.
- **Previous design**: `crates/forge` + `PrRecord` provided repo-grouped GitHub PR tracking via `gh` CLI and automatic PR URL scanning from terminal output, gated behind `Settings -> Labs -> Pull Requests`.
- **Reason**: PR tracking is outside Teammate's core lightweight multi-machine terminal/agent workbench scope and should not be frozen into Epoch 1 protocol before `v0.4.0` (removed directly without `COMPAT` shims).
- **Approver**: `@majian4work` (user)

## 2026-12-30 — Agent Delegation Tree (Pane Spawn Provenance)

- **Decision**: Add parent → child pane spawn provenance on top of the existing Dispatch subsystem: `tmate_open_pane` gains `task` / `parent` / `close_when_done`, new MCP tools `tmate_await_children` / `tmate_list_children`, optional `Dispatch.blocked_reason`; children always exit with their parent; depth limit 3 and at most 8 live children per parent; children stay in their real Workspace/Tab (indented under the parent tab in the same Workspace, `↳ parent` marker across Workspaces/Servers). Full draft: `docs/design/DELEGATION.md`.
- **Previous design**: Agents could open panes and send Dispatches, but no structured parent/child relationship, child status aggregation, or lifecycle coupling existed.
- **Reason**: Lets agents split work into sub-tasks reliably while the user sees who delegated what at a glance, without adding a new panel or a template/role library.
- **Approver**: `@majian4work` (user)

## 2026-12-31 — SSH Agent Relay & Location-Based Dynamic Credential Source

- **Decision**: Implement the `Local SSH Agent` switch as an agent relay over Mesh: new L3 capability `ssh_agent_relay` with `SshAgentRelay` / `SshAgentRelayResult` / `SshAgentClose` frames (message-type allowlist enforced on the provider: list identities, sign, `session-bind`/`query` only), per-node `available` broadcast, pinned `dynamic_creds[kind].preferred_node_id` (local credential first → preferred source → other providers by node_id), multi-provider key merge, read-only host→public-key mapping from the provider's `~/.ssh/config`, and pane-scoped `SSH_AUTH_SOCK` + `ssh`/`scp`/`sftp` wrappers under `<data_dir>/agent-hooks/<pane_id>/ssh/`. `gh` adopts the same source rule and stops overwriting a node's local gh login. Full design: `docs/design/todo/SSH_AGENT_RELAY.md`.
- **Previous design**: `AGENTS.md` §1 *Environment & Dynamic Credentials* (On/Off toggle only, disabled when not detected locally); the dynamic credential source was the last node to toggle on (`source_node_id`), pushed to all peers via `MeshFrame::SyncDynamicVars`.
- **Reason**: Lets panes on remote machines use the keys held by the user's own machine (like `ssh -A`) without copying keys or editing any `~/.ssh/config`, and removes source drift when switching between desktops. Key material is never read, displayed, stored, or logged.
- **Approver**: `@majian4work` (user)

## 2026-12-31 — Owner-Reported Agent Turn Activity

- **Decision**: The owning `tmated` publishes `PaneRecord.agent_turn_active` through existing L1/L3 snapshots and updates (`#[serde(default)]`, absent means false). Set it on turn start and clear it on turn completion, session end, agent disappearance, runner restart or pane exit. Session start and late tool events must not fabricate activity. Desktop shows this signal in workspace rows and Team member lists for both manual and dispatched prompts, preserving approval and failure priority.
- **Previous design**: Turn tracking was owner-local; replicated `Running` also described live shells.
- **Reason**: Distinguish active requests from idle processes without polling or client-side inference, preserving owner authority and rolling compatibility (AGENTS.md §§1–2).
- **Approver**: `@majian4work` (user)

## 2026-12-31 — Non-interrupting Team Replies and Reliable Delivery

- **Decision**: Separate CLI `team post` and MCP member reports from explicit task dispatch. Reports never type, paste, submit, or interrupt a PTY, even when addressed, replayed, or delivered to older peers. Explicit task dispatch retains its approval and hop controls. Route by an explicit recipient or verified reply correlation to the originating pane, never by guessing a lead or selecting the most recent sender. Unaddressed chat stays in the team history.
- **Delivery**: The recipient's `tmated` owns durable pending reports, deduplicated by stable message and recipient IDs, not timestamps. Wake active waiters by event and notify working agents via supported hook context. Without a safe wake interface, show unread state in Desktop and deliver at the next supported interaction; never simulate input after a timeout. Only explicit decision requests use the existing Needs You flow. Preserve the user's draft, caret and IME composition; no automatic focus changes. Use additive, rolling-compatible L1/L3 and storage changes only, with no unsafe fallback.
- **Previous design**: Team mentions created PTY dispatches even for member reports; ordinary posts stayed in chat without notifying the originating agent. See `AGENTS.md` §§1–2 and the non-PTY return principle in `docs/design/DELEGATION.md`.
- **Reason**: Prevent reports from merging with or submitting unfinished input while keeping remote replies discoverable across disconnects, retries and daemon restarts.
- **Approver**: `@majian4work` (user)

## 2026-12-31 — Epoch 2 protocol direction (design only)

- **Decision**: [Epoch 2](EPOCH2.md) targets a single cutover without pre-cutover wire compatibility. Keep minimal JSON L0 and independent SSH recovery; use Buffa Protobuf for L1–L3, Buf schema checks, shared `Bytes`, transparent authorized forwarding and checked-in generated Rust. This records the direction, not a live migration.
- **Previous design**: [Epoch 1](EPOCH1.md) uses length-prefixed JSON throughout, Rust/Serde wire types and manually preserved unknown fields.
- **Reason**: Avoid repeated body decoding and JSON byte-array expansion, automate schema review and keep normal builds independent of code-generation tools.
- **Approver**: `@majian4work` (user)

## 2026-12-31 — L2 Agent Delivery Reports for Team Reports

- **Decision**: Add additive L2 runner frames `HookDelivery { seq, delivered }` and `HttpDelivery { stream_id, delivered }`, advertised by runner capability `agent_delivery_ack`. `tmated` reserves pending Team reports while a hook/MCP response is in flight and marks them delivered only when the runner reports that the response reached the agent; a negative report, cancel or bridge disconnect returns them to unread. Without the capability, hooks inject no reports (inbox and Desktop unread still apply). IPC `TakeTeamReports` confirms only after the response frame is written.
- **Previous design**: The 2026-12-31 Team replies decision limited changes to L1/L3/storage; reports were marked delivered when `tmated` built the hook/inbox response, so replayed hooks, runner sync timeouts and abandoned waits lost them.
- **Reason**: Simplest reliable way to tell "notified" from "delivered" without guessing deadlines; L2 frames are additive and ignored by older peers (`#[serde(other)]`). Delivery is at-least-once in rare crashes, never silently lost.
- **Approver**: `@majian4work` (user: "L2改动就动啊。L0才需要谨慎评估")

## 2026-12-31 — Epoch 2 minimal pane host and execution environments (design only)

- **Decision**: [Epoch 2 §§1.1–1.3](EPOCH2.md#11-a-pane-is-a-terminal-session-not-an-agent) separates execution environment, terminal session and observed agent. The host runner retains PTY and transport continuity; `tmated` owns launch policy, agent and shell interpretation, search and Dev Container orchestration. Each container pane holds a separate `exec` session, not the container lifecycle.
- **Previous design**: Epoch 1 mixes shells, agents and Dev Containers in `RuntimeKind`; the runner also interprets shell metadata, detects agents and searches history.
- **Reason**: Let shell, agent and container integrations evolve without replacing live PTY hosts or interrupting sibling panes.
- **Approver**: `@majian4work` (user)

## 2026-12-31 — Copilot working state from OSC 7501

- **Decision**: For a detected Copilot session, the owning `tmated` uses live Copilot OSC 7501 state for the existing `agent_turn_active` presentation signal, with hooks as fallback when unavailable. Scope observations to the current session, not replayed scrollback. Keep approval and failure indications higher priority. Terminal output never authorizes actions, establishes liveness, or closes a pane.
- **Previous design**: The owner relied on agent hooks for turn boundaries, including interrupted turns.
- **Reason**: Copilot can omit its end hook on Ctrl+C. Its own state distinguishes an interrupted foreground tool from a still-attached background task.
- **Approver**: `@majian4work` (user: “批准增加 OSC 7501，保留 hook 作为回退”)

## 2027-01-01 — Right Vertical Tool Rail (`Files` / `Changes` / `Todo`) & Synced Agent-Managed Todos

- **Decision**: Replace the top-bar Inspector toggle button and secondary horizontal tabs (`Files | Changes`) with a right-edge vertical Tool Rail mirroring the left Activity Bar (`Files` / `Changes` / `Todo` in Workspaces; `Todo` also accessible in Teams). Clicking an icon opens/switches directly to that drawer; clicking the active icon collapses it; the drawer header shows only the active tool name and 1–2 panel actions. Add a `tmated`-owned, SQLite-persisted, L3 Mesh-synced `TodoItem` domain entity (keyed strictly by stable IDs `todo-*`, optional `team_id`/`workspace_id`/`assignee_pane_id`), additive L1/L3 RPCs and subscription events (L0/L2 untouched), 4 pane-scoped MCP tools (`tmate_todo_list`, `tmate_todo_add`, `tmate_todo_update`, `tmate_todo_delete`) + CLI `tmate todo`, and `.agents/skills/dev-team/SKILL.md` guidance. Full spec: `docs/design/todo/TODO_PANEL.md`.
- **Previous design**: Right inspector was toggled from a top-bar button and switched between `Files` and `Changes` via an internal horizontal tab bar; no built-in synced Todo entity or MCP Todo interface existed.
- **Reason**: Eliminates one click and redundant secondary tab/toggle chrome via a clean mirrored right rail, and lets users see upcoming work grouped by Agent at a glance while agents maintain todos automatically over MCP.
- **Approver**: `@majian4work` (user: “不应该用二级tab，应该跟左边active bar一样，直接在右边竖条排列，去掉顶部inspector图标。” / “行，先按这个设计来”)

## 2027-01-01 — Two-Phase Idle Wakeup for Pending Team Reports (60s Human Silence Guard)

- **Decision**: Add a two-phase wakeup mechanism for locally owned panes with undelivered `TeamReportDelivery` / `context` dispatches so unattended agents wake automatically without polling loops:
  - **Phase 1 (Safe Idle PTY Nudge)**: Only when ALL guards hold simultaneously — (1) locally owned pane has undelivered Team reports / `context` dispatches, (2) pane is `Idle` (not in an active agent turn), (3) `tmate-runner` reports ≥ **60 seconds** of silence since the last real human PTY input (distinguishing human writes from Teammate internal writes) with no uncommitted user draft in progress, and (4) single-flight cooldown per pane — owner `tmated` sends a minimal one-line nudge + CR to PTY so the agent starts a turn and consumes the actual message body from the non-PTY hook queue. If a human is typing, nothing is written to PTY.
  - **Phase 2 (Native Non-PTY Wakeup)**: Introduce per-runtime wakeup capability tiers (`NativeNonPty` > `IdlePtyWakeup` > `HookQueueOnly`), preferring native non-PTY delivery/wakeup channels (building on `TakeTeamReports` and supported agent control protocols) and falling back to Phase 1 only for runtimes without a native non-PTY wakeup interface.
- **Previous design**: `2026-12-31 — Non-interrupting Team Replies and Reliable Delivery` prohibited writing any characters to PTY for Team reports, leaving idle unattended agents waiting indefinitely until manual interaction or external polling.
- **Reason**: Enables reliable unattended multi-agent workflows without losing human input protection (60s silence + empty-draft guard in Phase 1) while transitioning cleanly to zero-PTY native wakeup in Phase 2.
- **Approver**: `@majian4work` (user: “那可不可以分两阶段。如果完全没有用户输入，先走pty解决一部分问题，这样在无人值守的时候，也不依赖定时巡检。然后第二阶段继续调用完全不依赖pty输入的方案？在0.5.0之前做完这些。”; confirmed `idle_silence_secs = 60`)

## 2027-01-01 — Epoch 2 L1 Delta Push and on-demand low-frequency panels (design only)

- **Decision**: Within the approved Epoch 2 protocol direction (Buffa Protobuf, Buf governance, committed generated code, minimal JSON L0 Hello for epoch identification, layered frames), [Epoch 2 §§8–11](EPOCH2.md#8-cross-epoch-handshake-and-foreign-classification) specify: Epoch 1 and Epoch 2 peers classify each other as Foreign from the shared first JSON Hello and offer only SSH reinstall; L1 replaces untyped `DaemonEvent` JSON with a typed whole-entity Delta catalog on one monotonic per-instance revision, with snapshot-then-tail and Resync as the only post-startup full-snapshot path; the core snapshot keeps only always-visible data, and credentials, environment, shared settings, bots, audit log, full incompatible reports and dispatch lists load on the visible edge of their views; implementation follows §11 on the `v0.5.0` tag: cost baseline E2-00, then Milestone 1 (E2-01 Buffa/Buf toolchain, E2-02 `proto/` schema skeleton, E2-03 minimal JSON L0 Hello plus pure-Protobuf L1/L2/L3 frames, E2-04 L1 native Delta Push and on-demand panels, E2-05 cross-epoch Foreign rejection and SSH reinstall), then Milestone 2 (Mesh deltas, L2, L3, storage cutover).
- **Previous design**: Epoch 2 §§1–7 fixed codec, framing, persistence and cutover but not the L1 push model. At `af2161c`, most daemon events make Desktop refetch a 12-RPC full snapshot, and low-frequency panel data is loaded with every refresh. The 2026-12-31 Epoch 2 entries are unchanged.
- **Baseline**: Code references were refreshed to the released `v0.5.0` tag (`876e3f7`); see the code-baseline table before [Epoch 2 §8](EPOCH2.md#8-cross-epoch-handshake-and-foreign-classification). This refresh records facts already on `main` and does not widen the approved scope.
- **Reason**: Remove full-snapshot refetches and unneeded RPCs on every change, keep the UI responsive with many panes and servers, and make cross-epoch failures immediate and recoverable instead of parse errors or retry loops.
- **Approver**: `@majian4work` (user, relayed by the lead: approved option A, “严格沿用已批准的 … 既有设计 … 在 DECISIONS.md 新增条目记录用户已批准的 Epoch 2 L1 Delta Push and on-demand low-frequency panels”)

## 2027-01-01 — Three-Tier Bundled Agent Skills, Injected Per Launch

- **Decision**: Classify every `.agents/skills/*` skill into three tiers (full spec: `docs/design/SKILLS_DISTRIBUTION.md`): **Tier 1 Collaboration** (`teammate`: MCP tools, Team Chat, addressing) is embedded into Teammate binaries and materialized per launch into every managed agent pane; **Tier 2 Self-Improve** (`self-evolve`, `ui-craft`) is embedded but materialized only for panes of a Self-Evolve workspace (owner `tmated` decides by the workspace's Self-Evolve id marker); **Tier 3 Repo-only** (`dev-team`, `product-audit`, `stability-audit`) is never embedded or packaged. Skills are written only under `<data_dir>/agent-hooks/<pane_id>/` and passed per launch (Copilot `--plugin-dir` plugin `skills/`, Claude Code an extra skills-only `--plugin-dir`, `TMATE_SKILLS_DIR` for other agents). No protocol, storage, or user-global config change.
- **Previous design**: Skills lived only in the source repository's `.agents/skills/`; installed Teammate shipped none, and agents outside a Teammate checkout had no guidance. An unapproved draft (`docs/design/todo/BUILTIN_SKILLS.md`) proposed a separate `crates/skills`, session-scoped runtime dirs, and a `tmate skills link` command.
- **Reason**: Let every user's agents collaborate through Teammate correctly out of the box, keep self-improve guidance out of ordinary work panes, and keep contributor-only workflows out of the product, while staying within the Per-Launch Agent Wiring Only rule.
- **Approver**: `@majian4work` (user, 2027-01-01: three-tier distribution approved to follow `v0.5.0`)
