# AGENTS.md — Teammate Engineering & Self-Evolve Guide

This repository contains **Teammate**, a lightweight, low-memory, native Rust multi-machine coding-agent workbench for Windows and Linux.

## 0. Design Change Gate (Hard Red Line)

**Never change the design silently.**

- Any change to **component ownership or responsibility** — including who owns upgrade/restart/rollback, which process holds PTYs, which crate talks to storage, the Mesh trust/pairing model, or protocol layer boundaries — or any **new long-lived wire concept** MUST first:
  1. Explicitly state whether the work **"continues existing design"** or **"changes design"**.
  2. Cite the existing design (`AGENTS.md` section, `docs/design/*`, or prior commit).
  3. Obtain **explicit user approval BEFORE implementation** — never sneak a redesign into a bugfix or feature PR.
- Every user-approved design change MUST be recorded as a short entry in [`docs/design/DECISIONS.md`](docs/design/DECISIONS.md) (date, decision, previous design, reason, approver).

## 1. Architecture & Strict Dependency Boundaries

- **Core Domain Hierarchy & Addressing (`Server -> Workspace -> Tab -> Pane` + `Team`)**:
  - **Owner-Authoritative Synced State**: Every state that must stay consistent across clients or Mesh peers is decided, persisted, and replicated exclusively by the owning `tmated`. Desktop and CLI are pure presenters — never run local election logic or store synced state in machine-local prefs.
  - **ID-Only Identity, Display-Only Name**: A Workspace is identified solely by its stable ID `ws-*` (and ephemeral short address `server/wN`, resolved right before use). Its `name` is a pure UI display attribute that may duplicate and change on `cd`; no protocol key, storage key, lookup, grouping, or filesystem path may depend on `name`.
  - **Server** (`server_id`, slug-safe `[a-zA-Z0-9._-]`, never contains `/`): a machine running `tmated` (`local` or a remote Mesh peer).
  - **Workspace** (`w1`, `w2`, …): a container of Tabs/Panes on a Server, keyed solely by `ws-*` (multiple Workspaces may share the same directory; see `docs/design/WORKSPACE.md`). Its owner `tmated` maintains a sticky **Lead Pane** (`WorkspaceRecord.lead_pane_id`) whose live `cd` (OSC 7 / Windows OSC 9;9 / Linux `/proc/<pid>/cwd`) updates `WorkspaceRecord.root_path` and (unless `name_pinned`) its sidebar display `name`.
  - **Tab** (`t1`, `t2`, …): an interactive view inside a Workspace.
  - **Pane** (`p1`, `p2`, …): a single PTY / Login Shell / Agent process (`tmate-runner`) inside a Tab (an unsplit Tab has one Pane `p1`).
  - **Team**: a daemon-managed, Mesh-synced group linking Panes across local/remote Servers for multi-agent **Team Chat** (`@mention` dispatch). Cross-machine work is coordinated by agents themselves (git, `tmate_dispatch_pane`); Teammate provides no handoff/remote-verify primitive.
  - **Hierarchical Address (`server_id/wx/ty/pz`)**:
    - `server_id` → whole Server
    - `server_id/w1` → Workspace #1 on that Server
    - `server_id/w1/t2` → entire Tab #2 in Workspace #1
    - `server_id/w1/t2/p1` → Pane #1 in Tab #2
    - Indices `x`, `y`, `z` are **1-based** and allocate the **smallest free number** among live items (`wX` is held while the Workspace exists; `tY`/`pZ` among live `Running`/`Starting` panes), so addresses stay short; a closed number is reused immediately (a 5 s in-memory reservation only prevents concurrent allocations from colliding before persistence). Long-lived references (audit, cross-machine dispatch) must anchor on stable IDs (`pane-*`, `ws-*`), and agents/CLI should resolve an address right before acting rather than caching it. UI displays these numbers directly.
- **Single Cargo Workspace**: all daemons, binaries, shared libraries, and UI live under `apps/*` and `crates/*`.
- **Shared Client Control Crate (`crates/client`)**:
  - `apps/desktop` (`tmate-desktop`) and `apps/cli` (`tmate`) MUST communicate with the local `tmated` (`apps/daemon`) exclusively through `crates/client`.
  - Neither `apps/desktop` nor `apps/cli` may depend on `tmated`, `tmate-storage`, or `tmate-mesh-sync`.
- **Minimal Pane Host (`apps/runner`)**:
  - `tmate-runner` directly holds PTY/ConPTY, Login Shells, agent subprocesses, and Dev Container `exec` sessions so `tmated` can upgrade online with zero disruption.
  - `apps/runner` MUST NOT depend on SQLite, Mesh networking, or GUI crates.
- **`tmated` Self-Managed Lifecycle (`apps/daemon`)**:
  - `tmated` owns its own upgrade, restart, and rollback lifecycle (in-place replacement preserving `*.prev` + SQLite WAL backup + detached self-restart/health-check helper). There is no separate resident lifecycle binary; self-evolve trials live in `tmate evolve trial` / `sandbox-trial` (`apps/cli`).
- **No Electron / Chromium / WebView**:
  - All previews (Diff, Code, Markdown, static HTML reports) render natively via `gpui-kit`. Never add Electron, CEF, or WebView dependencies.
- **No FUSE / VFS (`tm://`)**:
  - Model weights and Python venvs live strictly on each server's own local disk and are never synced. Use **Server-Local Path Aliases** (`.tm/<alias>` symlinks / Windows NTFS Junctions, `$TM_<ALIAS>`, container `/tm/<alias>:ro`) and **Server-Local Venvs**.
- **Read-Only `~/.ssh/config`**:
  - `crates/ssh-bootstrap` MUST NEVER modify `~/.ssh/config`. Manually added servers are saved exclusively in Teammate's own `servers.toml`.
- **Per-Launch Agent Wiring Only (Zero User-Global Agent Config Writes)**:
  - Teammate MUST NEVER write user-global agent configuration or shell rc files (`~/.copilot`, `~/.claude`, `CODEX_HOME`, `~/.gemini`, `~/.bashrc`, `~/.zshrc`, PowerShell `$PROFILE`). All agent hooks and MCP configs are materialized strictly per-pane under `<data_dir>/agent-hooks/<pane_id>/` and passed per-launch (Copilot `--plugin-dir` + `--additional-mcp-config`, Claude `--settings` + `--mcp-config`, Codex `-c` overrides, Gemini `GEMINI_CLI_SYSTEM_DEFAULTS_PATH`), both for direct agent launches and via Teammate's pane-scoped Login Shell wrappers (`ensure_shell_env_hooks`).
- **Environment & Dynamic Credentials**:
  - Dynamic/External credentials (`Local SSH Agent`, `GitHub CLI (gh)`) expose **On/Off toggle ONLY** (disabled & dimmed when not detected locally) — never read, display, edit, or persist key/token material.
  - User environment variables live in the `Environment` configuration (persisted in `tmated.db` `meta` + `<data_dir>/env-sync/gen` generation marker, global + per-server overrides; no plaintext `.env` file on disk) with live Login Shell refresh.
- **Agent-Driven Cross-Machine Mesh**:
  - Cross-machine work is coordinated by agents themselves (git, `tmate_dispatch_pane`); Teammate provides no handoff/remote-verify primitive and no built-in agent memory layer.

## 2. Protocol, Migration & Compatibility Sunset Discipline (Epoch 1)

- **Epoch 1 Baseline (`v0.4.0`, `epoch = 1`)**:
  - `v0.4.0` is the clean baseline of **Epoch 1** (see `docs/design/EPOCH1.md`). All four protocol layers (`L0`/`L1`/`L2`/`L3`) and SQLite storage schema start at **`1`**, while application SemVer continues monotonically from `0.4.0`.
  - Carry **zero** pre-`v0.4.0` compatibility shims. Any peer whose handshake omits `epoch` (or advertises an unsupported epoch) is classified as **Foreign** and offers **SSH reinstall** only.
- **Four-Layer Protocol Architecture (`L0` / `L1` / `L2` / `L3`)**:
  - **L0 Bootstrap / Lifecycle / Artifacts (`crates/protocol/src/l0.rs`, Mesh L0 control-only session, frozen SSH contract)**:
    - Owns independent `L0_VERSION` / `L0_MIN_COMPAT_VERSION` with `epoch = 1`; both sides advertise `[min, max]` ranges and `BuildInfo` and negotiate the highest common version.
    - **Long compatibility window**: every release MUST continue speaking all L0 versions shipped within the last **≥ 12 months / ≥ 2 minor app releases** (whichever is longer).
    - **Rules**: additive-only optional fields (`#[serde(default)]`); never rename/remove/retype; unknown fields ignored and unknown variants answered with `Unsupported`; negotiate new features via `control_capabilities: Vec<String>` before bumping `L0_VERSION`; carry **NO L1/L2/L3 business structs** (`ServerCapabilities`, `ServerRecord`, `DaemonStatus`, `VersionVector`, etc.).
    - **Outer transport & SSH contract are part of L0**: 4-byte BE length-prefixed UTF-8 JSON framing (`plane: "l0"`, `epoch: 1`), IPC endpoint naming, Unix socket `0600` / Windows Named Pipe ACL, Mesh mTLS + pairing cert format, artifact transfer primitives (`ListArtifacts`/`FetchArtifact`/`PushArtifact` + signed `Manifest`), and frozen SSH install/version/daemon CLI conventions.
    - If even L0 ranges have no overlap, UI reports "unrecognized / incompatible version" and offers SSH reinstall as the permanent fallback.
    - **Mandatory change guard**: any modification to L0 MUST update the golden JSON snapshots in `crates/protocol` and pass cross-version compatibility tests; static tests enforce that `L0` never references `L1`/`L2`/`L3` types.
  - **L1 Local Control (`ClientRequest` / `ClientResponse` + Subscription Stream)**: Desktop/CLI ↔ local `tmated` short-lived business RPCs and long-lived subscription stream (`Subscribe { since_revision }` + `Resync`). Enforces `N` / `N-1` rolling compatibility.
  - **L2 Daemon ↔ Runner (`tmated` ↔ `tmate-runner`)**: PTY I/O, zero-loss re-attach, transparent Agent HTTP forwarding frames, and bounded hook queue drain. Compatible for the **entire lifetime of any older live `tmate-runner`** (retired only after the last old runner exits); core frozen, additive fields only, reuses L0 framing & range negotiation, and static tests enforce that `L2` never references `L1`/`L3` types.
  - **L3 Mesh Data Plane (`tmated` ↔ `tmated`)**: cross-machine workspace/tab/pane state sync, owner forwarding, Team Chat, and presence. Enforces `N` / `N-1` with per-capability negotiation and `#[serde(flatten)] extra` to preserve unknown fields across `N-1` relays.
- **Distinguish Backward vs. Forward Compatibility**:
  - **Backward compatibility** (`N` reads `N-1`): new `tmated` / `tmate-desktop` reads older SQLite schemas, config files, and requests from older Epoch 1 peers.
  - **Forward compatibility** (`N-1` tolerates `N`): older peers ignore unknown wire fields (`#[serde(default)]`, `#[serde(flatten)] extra`, non-destructive schema expansion) so multi-machine Mesh rolling upgrades and crash rollbacks stay safe.
- **Storage Schema Discipline**:
  - SQLite schema starts at **baseline `v1`** and moves forward only via Expand-Contract migrations; downgrading to a lower `storage_schema` MUST restore a matching pre-upgrade DB backup (otherwise rejected).
- **Scope Matrix (What Needs Compatibility vs. Delete Immediately)**:
  - **No compatibility needed (delete directly)**: pure UI state, in-memory structs, internal helpers, and unpublished/in-progress concepts not yet shipped in an Epoch 1 tagged release.
  - **Compatibility required (from Epoch 1 `v0.4.0` onward)**: wire protocols in `crates/protocol` (`L0`/`L1`/`L2`/`L3`), local persisted state in `crates/storage` (SQLite, including `env-sync` metadata) / `servers.toml`, and frozen SSH/CLI contracts from already-released Epoch 1 versions.
- **Mandatory Sunset Tag (`COMPAT(sunset: ...)`) & Expand-Contract Cleanup (Post-`v0.4.0`)**:
  - After `v0.4.0` ships, every field, branch, or migration shim kept solely for Epoch 1 compatibility MUST carry a grep-able sunset tag:
    `// COMPAT(sunset: v0.x.0, scope: l0|l1|l2|l3|storage, reason: ...)`
  - Once the minimum supported version advances past the sunset target, delete expired shims in a dedicated cleanup commit.
- **Wire Rules**:
  - Always use `#[serde(default)]` on newly added wire fields in `crates/protocol`.
  - Never rename or remove an existing released Epoch 1 wire variant or SQLite column needed by `N-1` before its sunset version.
  - **Stable-ID Rule**: Every new L1/L3 wire type MUST key cross-machine references strictly by stable IDs (`NodeId`, `ws-*`, `pane-*`, `team-*`), never by the mutable `server_id` slug or ephemeral `wN`/`tN`/`pN` indexes. `server_id` slugs are display/local aliases that may later be namespaced per user.

## 3. UI & Localization Rules (`docs/DESIGN.md` & `ui-craft` Skill)

- **Product Positioning — Visual & Interactive Craft First**: Teammate is positioned to deliver a superior native visual and interactive workbench experience, not merely a checklist of features. When evaluating any addition or change, prioritize visual clarity, low-latency responsiveness, restraint, and daily-driver polish over accumulating redundant feature menus or capabilities that agents already handle naturally.
- **UI Smoothness & Zero UI-Thread Blocking (Hard Red Line)**:
  - **Never block the GPUI UI thread**: Never call `self.runtime.block_on(...)`, synchronous `refresh_sync()`, blocking IPC, subprocesses (`std::process::Command`), or blocking filesystem syscalls inside GPUI `render()`, event listeners, or `weak.update(...)` callbacks. Always offload IPC, Git, and filesystem work to `cx.background_executor()` via `cx.spawn` / `cx.spawn_in` and apply results back on the UI thread with stale-result guards. (The only permitted synchronous IPC is Stage-1 core startup `fetch_core_snapshot` before first paint so the window opens populated without flashing empty.)
  - **On-demand & cached panel fetching**: Never fetch data for closed panels or inactive sub-tabs (e.g., do not run `git diff` when the right inspector is closed or on the `Files` tab; do not stat binaries inside `render()`). Cache static metadata with `OnceLock` and trigger refreshes only when a panel/tab is actually visible.
  - This invariant is enforced by unit test `ui_thread_never_calls_blocking_runtime_block_on_or_refresh_sync` in `apps/desktop/src/lib.rs`.
- **Mandatory UI Craft Skill & Design System**: Before designing, implementing, or polishing any UI in `apps/desktop` (GPUI) or any future Web UI, invoke the **`ui-craft`** skill (`.agents/skills/ui-craft/SKILL.md`) and follow **`docs/DESIGN.md`** as the single source of truth (semantic token contract, zero title duplication, Tier 1/2/3 action placement with infrequent/destructive actions in context menus, subtraction pass, and real-screenshot redline review).
- **Dark-first semantic tokens**: Always read colors, borders, and radii from `cx.theme()` (`ActiveTheme`) on GPUI (or `--tm-*` CSS variables on Web UI). Do not hardcode raw hex/RGB literals in feature views.
- **English-first with i18n**: Default language is English (`Locale::En`). Every user-facing string MUST be added to `crates/i18n` with both `en` and `zh-CN` entries.
- **Desktop ergonomics**: Arrow cursor on native controls; hand + underline only on external HTTP(S) links; no hover-only essential actions; single pane list ownership in the left sidebar (no duplicate top pane tab strip). **Never use `.ghost()` (transparent borderless text-only style) for text-labeled action buttons** — every text action button MUST have a visible surface/border (`.outline()`, `.primary()`, or `.danger()`); reserve `.ghost()` strictly for compact icon-only toolbar buttons (`+`, `×`, sidebar nav icons), inline breadcrumbs, tab strip headers, and disclosure chevrons.
- **UI coherence & self-consistency (协调自洽)**:
  - Eliminate redundant controls and duplicate entry points (e.g., no extra footer `Close` button when header `×` and `Esc` already dismiss a modal; do not duplicate a feature inside a sub-tab if it already owns a dedicated primary panel).
  - Keep state transitions tightly coupled and predictable: switching tabs (`Files` ↔ `Changes`), collapsing an inspector, or switching workspaces MUST clear or close stale previews, filters, and breadcrumbs from the previous context.
  - Keep labels, paths, and controls minimal and natural (e.g., no lone `/` root bar or `//` double slashes in breadcrumbs; support direct keyboard/fuzzy input where users expect to filter and confirm).
- **Modal & scroll polish**:
  - Keep modal headers concise (title + close button only; avoid redundant explanatory subtitle paragraphs).
  - Every modal MUST be dismissible with `Esc` regardless of focus.
  - Keep peer action buttons the same size within a modal/panel.
  - Reserve right padding (at least `pr_3` / `p_4`) on scrollable containers so overlay scrollbars never obscure buttons or right-aligned content; prefer exact integer-row heights & row-step scrolling on fixed-height list modals so rows are not sliced in half.
- **User Guide consistency (`docs/USER_GUIDE.md`)**: Every user-facing feature, interaction rule, shortcut, or UI behavior change MUST update `docs/USER_GUIDE.md` in the same change so the user guide always stays strictly consistent with the actual implementation — never document unimplemented behavior or leave stale rules behind.
- **First-class terminal emulator**: Treat `crates/term/` (`tmate-term`) as a standalone daily-driver terminal competitor (Ghostty / Alacritty / WezTerm bar) — pixel-exact geometric rendering for Powerline, Block/Shade, and Box Drawing glyphs at any font size, crisp text/color/cursor fidelity, full keyboard/mouse/clipboard/search ergonomics, and zero-jank rendering.

## 4. Verification & Deep Self-Testing

Headless server / CI (no GUI dev headers required):

```bash
cargo fmt --all -- --check
cargo clippy --workspace --exclude tmate-desktop --exclude tmate-term --all-targets -- -D warnings
cargo build -p tmate-runner
cargo test --workspace --exclude tmate-desktop --exclude tmate-term
```

Full desktop build (Windows MSVC or Linux with `libfontconfig-dev libwayland-dev libxkbcommon-x11-dev libx11-xcb-dev libssl-dev libzstd-dev libvulkan1`):

```bash
cargo check --workspace --all-targets
cargo test --workspace
```

### Mandatory Post-Feature Deep Testing (Computer Use & E2E)

After implementing any user-facing feature or fix, **do not rely solely on unit tests or manual user testing**:

- **Design & run end-to-end test cases** covering happy paths, edge cases, empty/error states, and cross-view / CLI ↔ Desktop consistency.
- **Verify live Desktop UI via Computer Use** (launch a debug build during fast iteration, then a `--release` build for final performance & responsiveness verification once obvious bugs are resolved):
  - **UX coherence & consistency**: Check title bars / secondary titles, sidebar hierarchy, button sizing, spacing, scroll behavior, dark-theme tokens, `en` / `zh-CN` localization, and **cross-tab / cross-panel state transitions** (opening a preview then switching tabs/workspaces/collapsing panels, modal open/close/Esc, filter/input/Enter flows, and absence of redundant controls or stale UI state).
  - **Functional completeness**: Exercise real clicks, keyboard input, modals, live state transitions (online/offline, queued/running/done/cancelled), and cross-machine Mesh flows when peers are available; clean up temporary test records afterward.
  - **Resilience to incidental user input**: Do not abort automated UI testing on an occasional `interrupted` event caused by incidental mouse/keyboard movement. Re-read the UI state (`getAXState`), wait briefly, and retry several times (e.g. 3–4 attempts). Only if interruptions persist continuously across retries should you pause and inform the user that automated testing is in progress and ask them not to interact with the window until it completes.
  - **Process hygiene**: Only stop/restart Teammate-owned processes (`tmated`, `tmate-desktop`, `tmate-runner`) when rebuilding/restarting binaries.

### Independent Audits

Run audits in a **separate session** from the one that wrote the code. Auditors do not edit product code; they produce a
prioritized backlog, hand user-approved items to a coding session (one commit per item, no push), and verify the results.

- **`product-audit`** (`.agents/skills/product-audit/SKILL.md`): Consistency after each batch of user-facing changes,
  Usability before each release, Subtraction before adding a major feature or when a surface grows.
- **`stability-audit`** (`.agents/skills/stability-audit/SKILL.md`): before each release and after changes to the daemon,
  runner, protocol, storage, Mesh, or terminal rendering. Measured baselines, sandbox fault injection only.
- Every finding that breaks an existing rule or regresses a baseline gets an automated regression guard.

### Continuous Dogfooding Reflection

When using Teammate itself for daily development and multi-agent collaboration (dogfooding), treat every real session as a
live usability and reliability check:

- **Observe real friction & UX opportunities**: Note concrete observations actually encountered during work across four lenses —
  **usability/workflow friction**, **stability/reliability** (dropped deliveries, stalls, reconnect glitches, resource spikes),
  **UI/UX aesthetics & mainstream interaction craft** (visual clarity, modern mainstream aesthetics and interaction patterns —
  e.g. IM-style chat layout, live activity indicators, ergonomic side rails — plus terminal rendering/focus/scroll polish,
  always grounded in `docs/DESIGN.md` and `ui-craft`), and **subtraction opportunities**
  (redundant steps, noisy output, unnecessary chrome). Stay grounded in real usage; never invent speculative bloat.
- **Strict adoption gate (reliability vs. product/UX)**: Self-reflection findings MUST be gated strictly by category:
  - **Stability & reliability fixes** (confirmed bugs, dropped deliveries, stalls, reconnect glitches, resource leaks/spikes
    within existing design boundaries): may be scheduled and implemented directly with normal review and regression guards.
  - **All other proposals** (usability, UI/UX aesthetics/interaction changes, workflow tweaks, subtraction/removals):
    **record first and NEVER implement autonomously**. Present them periodically to the user (**observed symptom → concrete
    impact → proposed fix or removal**) for explicit human review and approval before scheduling. Any proposal changing
    component ownership or protocol still obeys **§0 Design Change Gate**.

### Multi-Agent Roles

When several agents develop Teammate together (see the **`dev-team`** skill, `.agents/skills/dev-team/SKILL.md`):

- **Separate roles**: one **lead** (talks to the user, designs, writes specs, dispatches, reviews, pushes), one or more
  **implementers** (write code + tests in their own working tree, commit locally, never push), a **reviewer**
  (diagnosis only), and a **milestone auditor** (deep audit before each tag).
- **Reviewer ≠ implementer model**: the reviewing model MUST differ from the model that wrote the code. Changes touching
  concurrency, protocol (`L0`–`L3`), storage, upgrade, or security get a second, cross-model review round.
- **Reviewers diagnose, never patch**: review findings go back to the implementer; code written by a reviewer is never
  merged directly.
- **The Design Change Gate (§0) still applies**: no agent role may approve a design change; only the user can.
- **One source of truth for work**: every scheduled item lives in one shared backlog owned by the lead; handoffs between
  sessions must carry the full backlog (status, dependencies, design-doc links), never a summary.

### Pre-Tag Release Gate (L0 & Design Decisions)

Before cutting the first release of, or any release changing, the L0 protocol:

- **L0 ownership review**: Inspect every field and name in `crates/protocol/snapshots/l0/*.json` to confirm it reflects real long-lived architectural ownership (no temporary concepts or retired binary names).
- **Cross-version compatibility matrix**: The `l0-cross-version` CI job (L0/L2 static isolation, golden JSON snapshots, and real-binary `.github/ci/run-compat-matrix.sh` against all active entries in `.github/ci/compat-baselines.toml`) MUST be green; append the new release tag to `.github/ci/compat-baselines.toml` immediately after tagging.
- **Upgrade & rollback acceptance**: Verify both (1) **kill + auto-spawn after upgrade runs the NEW version** (single unified install path), and (2) **first-ever upgrade failure automatically rolls back** (`*.prev` + SQLite WAL backup).
- **Design log audit**: Diff `docs/design/DECISIONS.md` since the previous Git tag and confirm every entry has explicit user approval.

## 5. Self-Evolve Safety Rules

- Always work in an isolated worktree on branch `self-evolve/<slug>`.
- UI-only changes (`apps/desktop`, `crates/i18n`, `apps/cli`) trial via a Preview Build binary connecting to the live local `tmated` when protocol-compatible.
- Protocol / `tmated` / `storage` changes MUST trial inside an isolated `--sandbox` `tmated` instance (dedicated IPC socket & temporary SQLite copy) before promotion.
- Never auto-push or auto-merge PRs without explicit user confirmation.

## 6. Hard-Won Engineering Lessons & Anti-Patterns

Every contributor and agent MUST check these concrete anti-patterns before marking any task done:

1. **Zero UI-Thread Blocking (`apps/desktop`)**:
   - **Never** call `self.runtime.block_on(...)`, synchronous `refresh_sync()`, subprocesses (`git` / `ssh`), or `std::fs::metadata` inside GPUI `render()`, click handlers, or `weak.update(...)` callbacks.
   - Always run IPC / Git / I/O on `cx.background_executor()` via `cx.spawn` / `cx.spawn_in`, apply results in `weak.update(...)` with stale-context guards, and show an immediate inline loading state for multi-second operations (e.g. `git worktree add`).
2. **Fetch Strictly On-Demand + Cache Static Metadata**:
   - Never run expensive RPCs (`get_workspace_diff`, `list_workspace_files`, diagnostics) for **closed panels or inactive sub-tabs**.
   - Never perform filesystem `stat` / `current_exe()` inside `render()`; cache process-lifetime metadata in `std::sync::OnceLock`.
   - When switching tabs/workspaces, fetch only the newly visible tab's data and discard out-of-order responses.
3. **Never Busy-Poll Idle Streams or Pipes**:
   - Tight `sleep(3ms)` loops reconnecting to idle named pipes / sockets burn ~15–20% CPU per idle terminal.
   - Always use event-driven wakeups (`tokio::sync::Notify` + long-poll `wait_ms`) and adaptive exponential backoff for legacy peers.
4. **Two-Stage Startup — Fast AND Populated First Paint**:
   - Do not block startup on 10+ sequential RPCs, and do not swing to the opposite extreme of opening an empty window that flashes blank for seconds.
   - Synchronously load only the minimal core snapshot (`status`, `servers`, `workspaces`, `panes`) for frame 1, then hydrate secondary panels asynchronously in the background.
5. **No Unwired Placeholder Toggles & Strict Visual Alignment**:
   - Never ship a Labs/Settings toggle that only saves a boolean without an actual wired view.
   - Peer rows in the same list/card (e.g. `Settings → Labs`) MUST share the exact same padding, border, and `flex_1 min_w_0` layout helper so rows never misalign.
6. **Cross-Platform CI Discipline (`Linux` + `Windows`)**:
   - Always mentally expand `#[cfg(target_os = ...)]` branches on *both* OSes so Linux/Windows clippy `-D warnings` never hits dead `.or_else(|| None)` or unused variables.
   - Never assume CI runners have a local SSH agent or desktop services when preserving persisted user toggles.
7. **Always Add a Regression Guard**:
   - Whenever fixing a structural bug (UI-thread blocking, protocol compatibility, credential persistence), add an automated unit/static test (like `ui_thread_never_calls_blocking_runtime_block_on_or_refresh_sync`) so the same mistake cannot silently regress.
8. **Never Pollute or Break the L0 Bootstrap/Upgrade Plane (`crates/protocol/src/l0.rs`)**:
   - Never import or embed L1/L2 business types (`tmate_domain::*`, `DaemonStatus`, `ServerRecord`, `ServerCapabilities`, `VersionVector`, `ClientRequest`, etc.) in `protocol::l0`, and never rename/remove/retype L0 wire fields inside the ≥ 12-month / ≥ 2-minor compatibility window.
   - Always treat L1/L2 `ProtocolMismatch` distinctly from transport errors: never auto-spawn retry loops when a daemon is already running on an incompatible version.
   - Any L0 wire change MUST update golden JSON snapshots and pass cross-version tests.
9. **Never Drop L3 `extra` Unknown Fields (`crates/domain`, `crates/mesh-sync`, `apps/daemon`)**:
   - Every replicated/persisted L3 struct in `crates/domain` MUST carry `#[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")] pub extra: serde_json::Map<String, serde_json::Value>` (enforced by `l3_structs_static_guard_all_carry_serde_flatten_extra`).
   - When updating, sanitizing, or merging an existing L3 record in `crates/mesh-sync` or `apps/daemon`, mutate the loaded record in-place or explicitly copy `existing.extra`; never wipe unknown fields with a fresh `..Default::default()` reconstruction.

