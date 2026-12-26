# Teammate User Guide

Welcome to **Teammate** — a native, low-memory, multi-machine coding-agent workbench for Windows and Linux.

> **Consistency guarantee**: Every rule in this guide reflects the current implemented behavior of Teammate. Whenever a user-facing rule or workflow changes, this document is updated in the same change.

---

## 1. Core Concepts & Addressing

Teammate organizes all local and remote work into a strict four-level hierarchy:

```text
Server  ->  Workspace (w1, w2, ...)  ->  Tab (t1, t2, ...)  ->  Pane (p1, p2, ...)
```

- **Server (`server_id`)**: A machine running `tmated` — either `local` (this computer) or a remote Mesh peer (e.g., `bmg-dev`, `dvt02`).
- **Workspace (`w1`, `w2`, …)**: A project working directory on a Server. Owns its terminal Tabs, Git status, and right-hand `Files` / `Changes` view.
- **Tab (`t1`, `t2`, …)**: An interactive terminal or coding-agent session inside a Workspace.
- **Pane (`p1`, `p2`, …)**: An individual PTY / Login Shell / Agent process (`tmate-runner`) inside a Tab.
- **Hierarchical Address (`server_id/wx/ty/pz`)**: Indices `x`, `y`, `z` are 1-based and monotonically increasing per parent (never recycled after deletion), so CLI automation and cross-machine agents always target the exact intended session.

---

## 2. Workspaces & Directory Rules

### Creating a Workspace
- Click **`+`** next to any online Server in the left `Workspaces` sidebar to open a new Workspace immediately in that server's home directory (`~`) — no modal interruption.
- Offline servers display a **Reconnect** button (`↻`) with a red status dot; clicking it attempts direct Mesh mTLS reconnection first and falls back to SSH bootstrap if needed.

### How Workspace Path (`root_path`) Follows and Locks
Teammate automatically injects **OSC 7** directory reporting into launched Login Shells (PowerShell `pwsh`/`powershell` and `bash`) without breaking custom prompts (Starship, Oh-My-Posh, etc.).

1. **Single-Tab Exploration (Auto-Follow)**:
   - While a Workspace has **only 1 active Tab** and has not been locked, running `cd` in that Tab automatically updates the Workspace's `root_path`, sidebar display name (folder basename, or `~` for your home directory), and right-hand `Files` / `Changes` panel.
   - You can `cd` multiple times (e.g., `cd code` -> `ls` -> `cd teammate`) and the Workspace follows naturally.
2. **Multi-Tab Graduation (Auto-Lock)**:
   - When you click **`+`** in the top terminal tab bar to open a **2nd Tab** inside that Workspace, the new Tab opens in the Workspace's current `root_path` and **locks `root_path` onto the Workspace itself**.
   - Once locked, closing Tab 1 or running `cd` in any Tab will **never** hijack the Workspace's name or `Files` / `Changes` root.
3. **Manual Override Anytime**:
   - Right-click any Workspace in the left sidebar and choose **Use current tab folder** (`设为当前标签目录`) to bind and lock the Workspace's `root_path` to the active Tab's current directory.
   - Right-click also provides **Switch Server** (Handoff / Remote Verify), **Rename**, and **Close workspace**.

---

## 3. Right Inspector (`Files` & `Changes`)

Toggle the right inspector from the top-right panel icon (`Toggle inspector panel`).

- **`Files` tab**:
  - **Fuzzy filter input**: Type any exact name, prefix, substring, or ordered subsequence (e.g., `crgt` -> `Cargo.toml`) to filter and rank entries in the current directory. Press **`Enter`** to enter the top-matched folder or open the top-matched file preview. Click `×` to clear.
  - **Clean breadcrumbs**: Shown only inside subdirectories as `~ / dir / subdir` (click `~` or any ancestor segment to jump back).
- **`Changes` tab**:
  - Lists Git modifications in the Workspace's `root_path`. Click an entry to open the native Diff preview and send inline review comments directly to the active agent.
- **Coherent preview lifecycle**:
  - Switching `Files` <-> `Changes`, collapsing the right inspector, or switching to another Workspace automatically closes stale file/diff previews.

---

## 4. Multi-Machine Servers & Environment

- **Servers -> Nodes**: Manage `local` and remote Mesh peers, reconnect offline machines, or click **Add Server** to connect via SSH command, read-only `~/.ssh/config` discovery (Teammate never modifies `~/.ssh/config`), or Mesh pairing.
- **Servers -> Environment**: Dedicated panel for global and per-server `.env` variables, server-local path aliases (`.tm/<alias>` / `$TM_<ALIAS>`, never synced across machines), and dynamic credential toggles (`Local SSH Agent`, `GitHub CLI (gh)` — On/Off only, key/token material is never read or stored).
- **Servers -> Version**: Inspect versions across Mesh nodes and trigger coordinated online upgrades (running sessions stay alive via `tmate-runner`).
  - **Protocol Compatibility & Isolation**: Peers or local `tmate-runner` processes outside the supported protocol window (`MIN_COMPAT_PROTOCOL_VERSION..=PROTOCOL_VERSION`) are strictly hidden from main views (Servers, Workspaces, Sessions, Team Chat, Sync). When detected, Desktop presents an **Incompatible Nodes Detected** modal (**Exit** or **Ignore Incompatible & Continue**), and **Servers -> Version -> Compatibility & Cleanup** (or CLI `tmate compat ls` / `tmate compat cleanup --all`) lets you inspect, terminate incompatible runners, or forget incompatible peers.
  - **Automatic Rolling Upgrades**: Compatible older Mesh peers (`N-1` protocol, older app version) are automatically queued for debounced rolling auto-upgrade with per-peer cooldown backoff.

---

## 5. Teams & Team Chat (`@mention` Dispatch)

- **Pane-Typed Teams (`Agent Team` vs `Shell Team`)**: Teams bind members to specific **Panes** across local and remote Servers (creating a new team requires at least 2 members). Selecting the first pane automatically locks the team's kind (`Agent Team` for coding-agent panes, `Shell Team` for plain shell panes), and the **Add Member** (`+` at the right edge of each team row in the left `Teams` sidebar) modal filters out the opposite kind and supports live search filtering (removing all members unlocks the team). If an Agent exits back to a plain shell inside an `Agent Team`, that member stays visible as **offline** and cannot be `@`-mentioned until an agent resumes; if a bound pane is closed on its server, the member is automatically removed from the team. Right-click any team in the left `Teams` sidebar to **Add Member** or **Delete Team** (with two-step confirmation).
- In **Team Chat**, the composer starts at a single line and auto-wraps / grows up to 6 lines for long messages (`Enter` sends, `Shift+Enter` inserts a newline). Type **`@`** to open keyboard-navigable autocomplete (`↑`/`↓` to select, `Tab`/`Enter` to insert, `Esc` to dismiss) targeting any live member Pane or `@all`.
- **Loop & Hop Safety**: Self-mentions are ignored, and cross-agent relays enforce a hop limit (`max_hops = 3`) with visible `hop X/3` and `Hop limit reached` badges.
- **Switch Server Fast-Path**: Running **Switch Server** (`Handoff` / `Remote Verify`) from a Pane automatically creates a 2-member cross-server `Team` (typed as `Agent Team` or `Shell Team` matching the source Pane); switching again appends the new server's Pane as an additional member of that same `Team`. Cross-server `Teams` also appear under **Sync & Memory -> Sync** for opt-in Auto-Checkpoint.
- **Chain Approval Policy**: Toggle the **Chain Approval** (`链式审批`) switch to the left of `+` on any team row in the left `Teams` sidebar to gate multi-hop (`hop_depth > 0`) agent-to-agent `@mention` dispatches behind the **Needs You** approval queue. Approving enqueues the dispatch; rejecting or timing out cancels it cleanly.

---

## 6. Keyboard & Ergonomics

- **`Esc`**: Dismisses any open modal or autocomplete popover regardless of focus.
- **Terminal**: Full native rendering (Powerline, Block/Shade, Box Drawing glyphs), mouse selection & clipboard, `Ctrl+Shift+F` scrollback search, and `Ctrl+`/`Ctrl-` font scaling.
- **Language**: Switch between English (default) and Simplified Chinese (`zh-CN`) in **Settings**.
