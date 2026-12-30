# Teammate User Guide

Welcome to **Teammate** — a native, low-memory, multi-machine coding-agent workbench for Windows and Linux.

> **Consistency guarantee**: Every rule in this guide reflects the current implemented behavior of Teammate. Whenever a user-facing rule or workflow changes, this document is updated in the same change.

---

## 1. Core Concepts & Addressing

Teammate organizes all local and remote work into a strict four-level hierarchy:

```text
Server  ->  Workspace (w1, w2, ...)  ->  Tab (t1, t2, ...)  ->  Pane (p1, p2, ...)
```

- **Server (`server_id`)**: A machine running `tmated` — either this computer (shown in addresses using a readable lowercase hostname slug such as `my-pc`, while also accepting `local`) or a remote server (e.g., `bmg-dev`, `dvt02`).
- **Workspace (`w1`, `w2`, …)**: A project working directory on a Server. Owns its terminal Tabs, Git status, and right-hand `Files` / `Changes` view.
- **Tab (`t1`, `t2`, …)**: An interactive terminal or coding-agent view inside a Workspace. A Tab can contain one or more split Panes (`Row` side-by-side or `Column` top-to-bottom); its split layout is owned by the Workspace's Server and replicated across all connected clients, while active focus and pane zoom (**Toggle pane zoom**) stay strictly client-local. Dragging a split divider previews locally and commits the updated ratio once on release. Closing the last Pane in a Tab clears that Tab's layout so reused Tab numbers always start clean.
- **Pane (`p1`, `p2`, …)**: An individual PTY / Login Shell / Agent process (`tmate-runner`) inside a Tab. Use the titlebar **Split right** / **Split down** buttons to split the active Pane, or inspect/drive panes from the CLI with `tmate panes ls|read|send|stop`.
- **Hierarchical Address (`server_id/wx/ty/pz`)**: Indices `x`, `y`, `z` are 1-based and stay short by allocating the smallest free number; when you close a Tab or Pane (or remove a Workspace), its number can be reused by the next one you open.

---

## 2. Workspaces & Directory Rules

### Creating a Workspace
- Click **`+`** next to any online Server in the left `Workspaces` sidebar to open a new Workspace immediately in that server's home directory (`~`) — no modal interruption.
- Offline servers display a **Reconnect** button with a red status dot; clicking it attempts direct Mesh mTLS reconnection first and falls back to SSH bootstrap if needed.
- Servers that need an update keep their server header row in the Workspaces sidebar with a warning status dot and a **Needs update** tooltip (or **Newer version — update this machine** when the remote server is newer); their workspaces stay hidden and clicking the header row jumps to **Servers** and highlights that server card.

### How Workspace Path (`root_path`) Follows and Locks
Teammate automatically injects **OSC 7** directory reporting into launched Login Shells (PowerShell `pwsh`/`powershell` and `bash`) without breaking custom prompts (Starship, Oh-My-Posh, etc.).

1. **Single-Tab Exploration (Auto-Follow)**:
   - Each Workspace automatically elects a **Lead Tab/Pane** (starting with the first Tab/Pane), marked by a subtle muted dot on the Tab bar with a hover tooltip. Running `cd` inside the Lead Tab/Pane automatically updates the Workspace's `root_path`, sidebar display name (folder basename, or `~` for your home directory), and right-hand `Files` / `Changes` panel via OSC 7, Windows OSC 9;9, or Linux `/proc/<pid>/cwd`.
   - You can `cd` multiple times (e.g., `cd code` -> `ls` -> `cd teammate`) and the Workspace follows naturally.
2. **Automatic Lead Succession**:
   - Closing the current Lead Pane promotes the next Pane inside the same Tab; closing that Tab promotes the first Pane of the next Tab (wrapping cleanly).
   - Non-lead Tabs/Panes can freely `cd` anywhere without hijacking the Workspace's name or `Files` / `Changes` root.
3. **Workspace Context Menu & Mesh-Synced Locked Name Indicator**:
   - Right-click any Workspace in the left sidebar for **Rename** and **Close workspace**.
   - Manually renaming a Workspace pins its display name on the Workspace's owner daemon (`name_pinned = true`) and syncs both the custom name and lock state across all Mesh clients so it stops changing when the Lead Tab runs `cd`. Pinned Workspaces display a muted lock icon next to their name on every connected client, show the real `root_path` on hover tooltip, and offer **Reset to auto name** in the right-click menu to unpin and resume following the Lead directory.
   - Auto-names are always computed by the Workspace's owner machine using its own OS path and home-directory semantics (e.g., Windows `C:\Users\...\code` displays as `code` even when viewed from a Linux client).

---

## 3. Right Inspector (`Files` & `Changes`)

Toggle the right inspector from the top-right panel icon (`Toggle inspector panel`).

- **`Files` tab**:
  - **Live auto-refresh**: While the `Files` tab is visible, the Workspace's owner daemon watches only the currently viewed directory (non-recursively, debounced over 300 ms) and pushes a lightweight invalidation to local or remote Desktop clients whenever files or folders are created, modified, or deleted on disk. Watching stops automatically when you switch tabs, close the inspector, or leave the view.
  - **Fuzzy filter input**: Type any exact name, prefix, substring, or ordered subsequence (e.g., `crgt` -> `Cargo.toml`) to filter and rank entries in the current directory. Press **`Enter`** to enter the top-matched folder or open the top-matched file preview. Click `×` to clear.
  - **Clean breadcrumbs**: Shown only inside subdirectories as `~ / dir / subdir` (click `~` or any ancestor segment to jump back).
- **`Changes` tab**:
  - Lists Git modifications in the Workspace's `root_path` (refreshes when switching to `Changes` or when the window regains focus). Click an entry to open the native Diff preview and send inline review comments directly to the active agent.
- **Coherent preview & focus lifecycle**:
  - Switching `Files` <-> `Changes`, collapsing the right inspector, or switching to another Workspace automatically closes stale file/diff previews.
  - Returning focus to the Teammate window automatically refreshes whichever right-inspector tab (`Files` or `Changes`) is currently open.

---

## 4. Servers & Environment

- **Servers → Servers**: Manage the local machine and remote servers, reconnect offline servers, check GitHub Releases (resolving `releases/latest` via redirect first, then `gh api` when `GitHub CLI (gh)` is detected and enabled, and finally the REST API with 10-minute 403/429 backoff; the header shows only `Latest release: vX` on success, while manual update-check failures route to the bottom-right notification center with categorized reason — network error, GitHub rate limit, or unexpected error — and background check failures stay silent), and trigger coordinated online upgrades (`Update`, `Update All`, or conditional local `Sync Build` when running a newer local dev build with outdated same-platform targets — the Dev Build Sync card is hidden when nothing is outdated and shows only the build profile label such as `debug`/`release`, with the full local path in a hover tooltip; running panes stay alive via `tmate-runner`). Inline row buttons show only state-driven primary actions (`Update`, `Sync Build`, `Reconnect` / `Connect`, or progress spinners) with `…` anchored on the right; secondary and destructive actions (**Environment variables** / **Environment variables (on)**, **Rename**, **Restart daemon**, and **Remove server** with two-step confirmation) live in the row `…` overflow / right-click menu. Click **Add server** to connect via SSH command, read-only `~/.ssh/config` discovery (Teammate never modifies `~/.ssh/config`), or Mesh pairing:
  - **SSH-Verified Add Server & Friendly Errors**: When adding a server via SSH command in **Add server**, Teammate verifies non-interactive SSH connectivity (`BatchMode=yes`) inside the modal before persisting anything to `servers.toml` or the server list (duplicate IDs or hosts are rejected before probing). While verifying, the input is locked and the **Connect** button shows a spinner; pressing `Esc` or `×` cancels verification and persists nothing. If SSH verification fails (unknown host, refused/timed-out port, or missing SSH key / `ssh-agent`), the modal stays open with a concise localized error and an expandable/copyable **Details** drawer so you can edit and retry directly. Once SSH succeeds, the modal closes, the server row appears in **Servers → Servers**, and installation/connection progress (delegation, artifact fetch `x/y MiB (z%)`, installation, startup) runs inline on that row; if installation fails after SSH succeeded, the verified server remains in the list as **Not installed** with **Retry Install** and **Dismiss** actions (and no duplicate corner toast while visible on **Servers → Servers**).
  - **Single Canonical Mesh Server Name (Unified Naming & Stable Order)**: Every Mesh-joined machine displays one canonical name (`server_slug`) across the entire Mesh (sidebar primary rows, Servers page, New Pane picker, address prefixes `<name>/wX/tY[/pZ]`, events, Team Chat, and error messages):
    - **Local SSH / Custom alias as secondary info**: If your machine connects to a joined Mesh peer via a different local `~/.ssh/config` alias or `Custom` name, the sidebar always shows the canonical Mesh name while the **Servers** page subtitle displays `SSH alias: <alias>` as secondary metadata. Unjoined `SshConfig` / `Custom` entries (not yet in the Mesh) continue showing their alias until connected.
    - **First-time auto-claim**: When you first bootstrap or join a new node whose name is still unclaimed (default hostname), your SSH/Custom alias is automatically claimed as its canonical Mesh name (receiving `-2`, `-3`, … on collision). If the target has already claimed a canonical name, joining via a different local alias preserves the target's canonical name. Local defaults to `--node-name` (if set) or the sanitized hostname.
    - **Stable server ordering**: The sidebar, **Servers** page, and New Pane picker pin the local machine first and sort remote servers deterministically by canonical name (case-insensitive) then ID — status changes (`Online`, `Offline`, `Upgrading`, `Needs update`) update only the status dot and subtitle and never cause rows to jump.
    - **Naming Rules & Uniqueness**: Allowed characters are `[a-z0-9._-]`. Reserved names (`local`, `node-*`, and `w<N>` / `t<N>` / `p<N>`) are rejected. Collisions during add/join automatically receive `-2`, `-3`, … suffixes.
    - **Renaming**: Open the row `…` / right-click menu in **Servers → Servers** and select **Rename** (with real-time validation) or run `tmate servers rename <server> <new-name>` to update a server's canonical name and sync it across all Mesh peers without touching `~/.ssh/config`.
  - **Three-Layer Control Plane & Version Mismatch UX**: Teammate separates the **L0 Bootstrap/Upgrade plane** (long compat window `≥ 12 months / ≥ 2 minor releases`) from **L1 Full Control** and **L2 Data**:
    - **Local Desktop ↔ `tmated` mismatch**: Detected in milliseconds via L0 `ControlHello`; Desktop shows a full-window blocking screen with a single primary action (**Restart daemon** when `tmated` is older, or **Update Desktop** when Desktop is older; if even L0 has no overlap, it prompts for manual/SSH reinstall). CLI `tmate status` prints a single-line mismatch with the suggested command (`tmate daemon restart` or upgrade) and exits non-zero immediately.
    - **Restarting any server's daemon**: Use `tmate daemon restart [<server>]` from CLI, or click the `…` menu / right-click any server row (online, offline, or incompatible) in **Servers** and select **Restart daemon**. Remote restarts prefer Mesh L0 `ControlRestart` (including `control_only` sessions) and fall back to SSH when Mesh is unreachable; live `tmate-runner` panes keep running and reconnect automatically.
    - **Remote servers needing updates**: Every Mesh peer must pass an L0 `Hello`/`HelloAck` compatibility check in the current daemon lifetime before it is treated as Online or receives business (`L1`/`L2`) frames. Transient `Hello` drops are treated as offline backoff rather than permanent incompatibility; pre-Epoch-1 peers (e.g. `v0.2.x` daemons) remain isolated across `tmated` restarts (persisted in SQLite) and are periodically re-probed with `Hello` only so servers updated over SSH recover automatically without restarting local `tmated`. Each such server appears once in **Servers → Servers** with a warning dot, a unified **Needs update** subtitle (or **Newer version — update this machine** with no downgrade button when the peer is newer than this machine), and a primary **Update over SSH** / **Update** button (showing **Updating…** in-place and **Update failed** toast on error; SSH bootstrap resolves artifacts in order: for cross-platform Foreign targets, it first delegates over Mesh (L3) to an online same-OS/arch Epoch-1 peer so that peer pushes its own binaries directly over its own SSH credentials (CLI/Desktop report the actual executor, e.g. `Updated via <peer>` / `由 <peer> 更新`); if delegation is unavailable or fails, the initiator falls back to ① SHA-256-verified local artifact directory `<data_dir>/artifacts/<version>/<os>-<arch>/`, ② local running `tmated`/`tmate-runner`/`tmate` binaries when target OS/arch matches this host, ③ L0 chunked `ListArtifacts`/`FetchArtifactChunk` pull (SHA-256 verified) from an online same-OS/arch Epoch-1 peer pushed over the initiator's SSH, and ④ GitHub Releases with pre-SSH 404 fast-fail. Mesh OTA upgrades also use the L0 `StageUpgrade` / `ActivateUpgrade` split with SHA-256 verification before swapping binaries and automatic `*.prev` rollback on partial failure). Secondary actions (**Restart daemon** / **Remove server**) live in the row `…` / right-click menu. CLI `tmate servers ls` and `tmate compat ls` display `NeedsUpdate` in text tables while keeping `--json` enum values unchanged for script compatibility.
  - **Automatic Rolling Upgrades**: Compatible older servers (`N-1` protocol, older app version) are automatically queued for debounced rolling auto-upgrade with per-server cooldown backoff.
  - **Linux User-Level Install & Read-Only / Duplicate Install Detection**: On Linux, install and upgrade with `scripts/install.sh` (into `~/.local/bin`, registering `teammate.desktop` / `teammate` icons without root; `.deb` packages are no longer published). Upgrading a running install via `scripts/install.sh` safely restarts `tmated` (`tmate daemon restart`) while keeping live `tmate-runner` panes running and preserving the machine's Mesh identity (`--server` → `--desktop` upgrades stay the same Mesh node), cleans up legacy `dev.tmate.desktop.*` desktop/icon files, and checks `tmate-desktop` shared libraries via `ldd` with distro install hints if any are missing. If `tmated` is installed in a non-writable system directory (e.g. `/usr/bin` or `/usr/local/bin`), self-upgrade skips file writes cleanly, reports a localized read-only install notice, and lists skipped machines separately in **Update All**. If Desktop and the running `tmated` reside in different directories, **Settings → General** displays a non-blocking duplicate-install notice with both paths.
  - **Startup Guard & Automatic Rollback**: After an in-place upgrade or self-restart, the detached helper verifies both daemon readiness (SQLite storage open + IPC bound) and a live L0 `ControlHello` probe against the new PID within a bounded window; if the candidate fails or crashes repeatedly in a boot loop after upgrade, `tmated` automatically restores all `*.prev` binaries and the recorded pre-upgrade SQLite WAL backup, re-execs the previous version, and surfaces a friendly rollback notice in `tmate status` and **Servers → Servers**. Downgrading to a binary with a lower `storage_schema` requires a matching pre-upgrade SQLite backup and is otherwise rejected before any binary is swapped.
- **Servers → Environment**: Dedicated panel for Mesh-wide shared global and per-server `.env` variables (merged per-key with LWW so concurrent edits from multiple clients converge cleanly, with live prompt refresh in `zsh`, `bash`, and `pwsh`/`powershell`, plus fresh HKLM/HKCU `PATH` rebuild on Windows pane spawn). Only machines where you have edited settings persist the shared document locally; non-editing remote servers hold synced `.env` strictly in memory and never write it to disk. When a machine with existing local `.env` joins an existing Mesh, its local settings are archived as a backup that you can merge on demand via **Import local backup**. Also manages server-local path aliases (`.tm/<alias>` / `$TM_<ALIAS>`, never synced across servers) and shared dynamic credential toggles (`Local SSH Agent`, `GitHub CLI (gh)` — On/Off only, showing the active source server and an explicit **Use this server** button when detected locally; polling `gh` `hosts.yml` mtime every 30s with a 10-minute full-check fallback plus immediate refresh on Environment open; key/token material is never read or stored).

---

## 5. Teams & Team Chat (`@mention` Dispatch)

- **Pane-Typed Teams (`Agent Team` vs `Shell Team`)**: Teams bind members to specific **Panes** across local and remote Servers (creating a new team requires at least 2 members). Selecting the first pane automatically locks the team's kind (`Agent Team` for coding-agent panes, `Shell Team` for plain shell panes), and the **Add Member** (`+` at the right edge of each team row in the left `Teams` sidebar) modal filters out the opposite kind and supports live search filtering (removing all members unlocks the team). If an Agent exits back to a plain shell inside an `Agent Team`, that member stays visible as **offline** and cannot be `@`-mentioned until an agent resumes; if a bound pane is closed on its server, the member is automatically removed from the team. Right-click any team in the left `Teams` sidebar to **Add Member** or **Delete Team** (with two-step confirmation); use a member row's `…` / right-click menu to remove a member (also with two-step confirmation).
- In **Team Chat**, the composer starts at a single line and auto-wraps / grows up to 6 lines for long messages (`Enter` sends, `Shift+Enter` inserts a newline). Type **`@`** to open keyboard-navigable autocomplete (`↑`/`↓` to select, `Tab`/`Enter` to insert, `Esc` to dismiss) targeting any live member Pane or `@all`.
- **Loop & Hop Safety**: Self-mentions are ignored, and cross-agent relays enforce a hop limit (`max_hops = 3`) with visible `hop X/3` and `Hop limit reached` badges.
- **Chain Approval Policy**: Toggle the **Chain approval** (`链式审批`) switch in the active **Team Chat** top bar to gate multi-hop (`hop_depth > 0`) agent-to-agent `@mention` dispatches behind the **Needs You** approval queue. Approving enqueues the dispatch; rejecting or timing out cancels it cleanly.
- **Reliable Dispatch Tracking & Visual Feedback**: Every Team Chat `@mention` and MCP `tmate_dispatch_pane` call creates a durable, owner-tracked **Dispatch** (`Queued` → `Delivered` → `Running` → `Done` / `Undelivered` / `NoSignal` / `Cancelled`):
  - **Team Chat cards** show live status (`Sent`, `Waiting for next turn`, `Running`, `Done`, `Undelivered` with failure reason tooltip, `No signal`, `Cancelled`), a subtle `quiet >Xm` note when a running task has been silent for over 10 minutes, and `Open pane` / `Cancel` actions (to interrupt a live process with `Ctrl-C`, open the target pane directly).
  - **Target Pane & Sidebar**: Panes with an active `Running` dispatch display a calm 2 px breathing accent bar along the top edge (static when `TMATE_REDUCED_MOTION=1` or `PREFERS_REDUCED_MOTION=1` is set). Workspaces with `Running` or `Undelivered` dispatches show a compact text-free status dot in the sidebar; click the dot to jump directly to the originating Team Chat message.
  - **MCP Dispatch Tools**: Agents can dispatch (`tmate_dispatch_pane`), wait without polling (`tmate_await_dispatch`, up to 600 s), inspect (`tmate_list_dispatches`), and cancel (`tmate_cancel_dispatch`). Completed MCP dispatches automatically inject a one-line summary into the caller agent's next turn.
  - **Shell Pane Completion (OSC 133)**: Plain shell panes report command completion and exit codes automatically when your shell emits standard **OSC 133** prompt markers (`bash` / `zsh` / `pwsh` shell integration). If a shell pane does not emit OSC 133 markers within 5 seconds after delivery, its dispatch settles as **No signal** rather than hanging indefinitely.

---

## 6. Keyboard & Ergonomics

All desktop keyboard shortcuts are managed by a **client-local** keymap registry (`keymap.toml` in Teammate's local config directory, never synced across Mesh) and can be viewed, searched, rebound, unbound (`Backspace`/`Delete`), or reset under **Settings → Keyboard Shortcuts**.

| Category | Action | Linux / Windows | macOS |
|---|---|---|---|
| Navigation | Quick Switcher | `Ctrl+K` | `Cmd+K` |
| Navigation | Command Palette | `Ctrl+Shift+P` | `Cmd+Shift+P` |
| Tabs | New terminal tab | `Ctrl+Shift+T` | `Cmd+T` |
| Tabs | Close terminal tab / pane | `Ctrl+Shift+W` | `Cmd+W` |
| Tabs | Next tab | `Ctrl+Tab` | `Ctrl+Tab` |
| Tabs | Previous tab | `Ctrl+Shift+Tab` | `Ctrl+Shift+Tab` |
| Panes | Split right | `Ctrl+Shift+\|` | `Cmd+Shift+\|` |
| Panes | Split down | `Ctrl+Shift+-` | `Cmd+Shift+-` |
| Panes | Focus pane left / right / up / down | `Alt+Left` / `Alt+Right` / `Alt+Up` / `Alt+Down` | `Alt+Left` / `Alt+Right` / `Alt+Up` / `Alt+Down` |
| Panes | Toggle pane zoom | `Ctrl+Shift+Enter` | `Cmd+Shift+Enter` |
| Terminal | Search terminal | `Ctrl+Shift+F` | `Cmd+F` |
| Terminal | Increase / decrease / reset font size | `Ctrl+=` / `Ctrl+-` / `Ctrl+0` | `Cmd+=` / `Cmd+-` / `Cmd+0` |

- **Pane Navigation & TUI Ergonomics**: `Alt+Left`/`Alt+Right`/`Alt+Up`/`Alt+Down` only intercept when the active Tab has more than one live pane, so single-pane shells keep `Alt+Left`/`Alt+Right` word movement untouched. Note that `Ctrl+Shift+-` (Split down) overrides readline undo (`Ctrl+_`) by default and can be rebound in **Settings → Keyboard Shortcuts**.
- **Terminal Pane Context Menu**: Right-click inside any terminal pane for **Split right**, **Split down**, **Toggle pane zoom / Unzoom pane**, **Copy**, **Paste**, and **Close pane** (hold `Shift` + right-click to bypass TUI mouse reporting).
- **`Esc`**: Dismisses any open modal, context menu, or autocomplete popover regardless of focus (while recording a shortcut in **Settings → Keyboard Shortcuts**, `Esc` cancels recording only).
- **Terminal**: Full native rendering (Powerline, Block/Shade, Box Drawing glyphs), Ghostty-style overlay scrollbar (auto-fades when idle, widens on hover, supports thumb drag and track page jump, hides automatically in TUI alternate-screen apps), runner-authoritative paginated scrollback & full-history search (`Ctrl+Shift+F` / `Cmd+F`) configurable in **Settings → General → Terminal Scrollback** (`1,000–50,000` lines, default `10,000`), mouse selection & clipboard (`Ctrl+Shift+C`/`V` or `Cmd+C`/`V`, sanitized Bracketed Paste), drag-and-drop file paths into the active shell, and `Shift+PageUp/PageDown/Home/End` scrollback navigation.
- **Language & About**: Switch between **English** (default) and **简体中文** (`zh-CN`) using the segmented language switcher in **Settings → General** (persisted across restarts), and view app/daemon/protocol versions plus the Releases link under **Settings → About**.
- **Self-Improve**: Use the header worktree switcher in **Self-Improve & Debug → Self-Improve** to switch between running local Self-Improve worktrees, launch a new isolated worktree, or delete any worktree & `self-evolve/*` branch directly from its row in the switcher (with inline two-step confirmation). When an agent exits (`Ctrl-D`), Teammate automatically switches to another running worktree or returns cleanly to the initial launch screen.
