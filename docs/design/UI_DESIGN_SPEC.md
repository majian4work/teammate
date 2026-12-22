# Teammate UI Design Specification (Stage 1)

Version: v3.0 (Review Draft) · Stack: [GPUI](https://github.com/zed-industries/gpui) + [GPUI Kit](https://github.com/longbridge/gpui-kit) · Normative Guide: `gpui-kit-design-guides` · Default Locale: **English (`en`)** with pluggable i18n (`en` / `zh-CN`).

> Thesis: **Native, quiet, precise, and ruthlessly lightweight.** Built like Zed and VS Code for directing parallel multi-machine agents and reviewing real outputs without Electron memory overhead.

---

## 1. Design Goals & Low-Memory Budget

| Dimension | Design Requirement | `gpui-kit` Constraint |
| --- | --- | --- |
| **Startup & RAM** | Cold launch < 300ms; 4–6 concurrent cross-host sessions stay in the tens-of-MB range (benchmarked in Stage 2) | Pure native Rust + GPUI GPU rendering; **zero Electron / Chromium / WebView** |
| **Parallel Isolation** | Operate multiple multi-repo Task Folders across hosts simultaneously with zero file, env, or terminal interference | `DockArea` tabs & splits; inactive tabs retain only lightweight state projections and evict heavy terminal/preview buffers |
| **Native Deliverable Previews** | Review **Multi-Repo Diffs**, **Markdown** docs, and **HTML** reports right inside Teammate | Native `gpui-kit` Tree-sitter code/diff, `Markdown`, and `HtmlView`; external browser `Link` for JS-heavy pages |
| **Internationalization (i18n)** | English by default; clean interface for English / Simplified Chinese switching | Typed key lookup (`crates/i18n`), sentence-case English defaults, CJK font fallbacks, and resilient control widths |

---

## 2. Dark-First Semantic Tokens

Per `gpui-kit-design-guides`, **feature views must never embed raw hex or `rgb(...)` values**. All colors resolve from `cx.theme()` (and product semantic extensions defined strictly inside `crates/ui/src/theme/`), keeping a light theme drop-in compatible at the token layer.

### 2.1 Surfaces & Elevation

Flat workbench surfaces separated by brightness contrast and **single-owner `1px` hairlines**—no nested cards inside cards; shadows reserved for floating overlays:

| Semantic Role (`cx.theme()` / Ext) | Dark Reference | Usage |
| --- | --- | --- |
| `title_bar` / `workbench` | `#15181e` | Window title bar, Activity Bar, Status Bar |
| `sidebar` | `#1a1e26` | Primary Sidebar, Dock tab strip, Right Inspector |
| `background` | `#1e222b` | Main work canvas (Chat, Terminal, Diff, Markdown, HTML) |
| `secondary` / `elevated` | `#242934` | Inputs, tool headers, table headers, segmented track |
| `list_hover` | `#262c38` | Subtle pointer hover on rows and navigation items |
| `list_active` / `selected` | `#2b3446` | Persistent selection (**own surface fill + stronger foreground; never a left colored bar**) |
| `popover` | `#252a36` | Command palette, dialogs, context menus (with elevation shadow) |
| `border` | `#2a303d` | Single-owner `1px` region boundaries |
| `border_strong` | `#394153` | Control frames, focused/confirmation borders |

### 2.2 Foreground & Semantic Status

| Semantic Role | Dark Reference | Usage Policy |
| --- | --- | --- |
| `foreground` | `#e4e8f0` | Primary titles, body copy, active tab, terminal text |
| `muted_foreground` | `#9aa3b5` | Supporting metadata (server names, branches, timestamps, table headers) |
| `subtle_foreground` | `#6b7488` | Placeholders, disabled text, path prefixes |
| `primary` | `#4c8dff` | **Scarce**: only the default decision commit button (e.g., `Create session`, `Approve`, `Save`) and focus rings |
| `success` | `#3fb97a` | Running, CI passed, online nodes, passed verification |
| `warning` | `#e5a63d` | Needs You approvals, changes requested, offline/stale alerts |
| `info` | `#38bdf8` | Dev Container isolation, online upgrade progress, read-only verify / preview badges |
| `credential` *(ext)* | `#a78bfa` | `waiting_credential` state and active credential forwarding |
| `danger` | `#ef5d66` | Failed tasks/CI, unreachable errors, irreversible delete buttons |

Accessibility rule: status is **never** communicated by color alone (always icon + text + semantic token); body contrast $\ge 7:1$, muted text $\ge 4.5:1$.

---

## 3. Typography, Spacing, Radii & Alignment Spines

All layout dimensions use `gpui-kit`'s `rem`-relative scale (compact engineering base `13px` that zooms cohesively):

- **Font Stacks**:
  - UI Sans: `Inter` / `IBM Plex Sans` + OS CJK fallback (`Microsoft YaHei UI` on Windows, `Noto Sans CJK SC` on Linux).
  - Monospace: `JetBrains Mono` / `Cascadia Mono` / `Fira Code` + CJK fallback (used for terminals, diffs, paths, `.tm/` alias paths, branches, token names, shortcuts, and metrics).
  - Tabular numerals (`tabular-nums`) for all counts, line numbers, latencies, and durations; comparable numbers right-aligned.
- **Scale**: Page title `15–16px (600)` · Section header `13px (600)` · Body/list `13px (400)` · Dense table/meta `12px (400)` · Short eyebrow `11px (600, tracking 0.04em)`.
- **Spacing**: `2 / 4 / 8 / 12 / 16 / 24 / 32px` semantic progression.
- **Concentric Radii**: Overlays `10px`, inputs/group boxes `6px`, compact buttons/segmented items `4px`.
- **Alignment Spines**: Fixed `16px` leading icon slots in trees and lists; stable trailing status/action lanes; scrollbars flush to their scrolling container edge.
- **Pointer & Copy Rules**:
  - Default arrow cursor on buttons, switches, tabs, and rows; pointing hand + underline strictly on external `Link` URLs (`GitHub ↗`, `Open in browser ↗`).
  - Sentence-case English labels naming object + verb (`Delete "JIRA_TOKEN"?` with `Delete`, not `Are you sure?` with `OK`); append `…` to any button opening a dialog or multi-step choice.

---

## 4. Five-Zone Desktop Shell (Zero Duplicate Navigation)

Each zone has one clear job—never duplicating the session list in both sidebar and top tabs, and never mixing Chat, Terminal, Diff, Markdown, and HTML into one confusing mode strip:

```text
┌────────────────────────────────────────────────────────────────────────────────────────┐
│ Title Bar (36px): Teammate · [Ctrl+K Search…] · [Improve Teammate…] · [EN|中文] · RSS  │
├──┬──────────────────┬──────────────────────────────────────────────┬───────────────────┤
│A │ Left Sidebar     │ Center Workbench (flex_1, min_w_0)           │ Right Panel       │
│c │ 252px (210–320)  │ ┌────────────────────┬─────────────────────┐ │ 276px (toggle)    │
│t │                  │ │ Active Session     │ Preview Split       │ │ [Files][Changes]  │
│i │ Workspace|Server │ │ (Agent Chat OR     │ (appears when a     │ │ [Env]             │
│v │                  │ │  Login Shell)      │  file/diff opens)   │ │                   │
│i │ ▾ llm-stack (3r) │ │                    │ [kv_cache.rs (Diff)]│ │ ▾ llm-serving/    │
│t │   ● kv-quant(g1) │ │  Conversation /    │ [quant-plan.md]     │ │   src/kv_cache.rs │
│y │   ● eval (g2)    │ │  Approvals /       │ [benchmark.html]    │ │   docs/plan.md    │
│  │   ○ shell (g1)   │ │  Verify & Handoff  │                     │ │ ▾ artifacts/      │
│46│ ▾ teammate-dev   │ │  cards             │ Native Highlight /  │ │   benchmark.html  │
│px│   ● sync (dev)   │ ├────────────────────┴─────────────────────┤ │                   │
│  │                  │ │ Collapsible Bottom Terminal Drawer (Ctrl+`)│ │ (or Changes / Env)│
├──┴──────────────────┴──────────────────────────────────────────────┴───────────────────┤
│ Status Bar (24px): teammated v0.4.2 | Mesh 4/4 | gpu-01·DevContainer | Creds | Proto   │
└────────────────────────────────────────────────────────────────────────────────────────┘
```

### Why This Layout Works
- **Left Sidebar exclusively owns Sessions**: No redundant session tab bar on top. Clicking a session switches the active Task Folder workspace cleanly.
- **Unified `Files` Explorer + Native Preview Split**: Markdown (`.md`), HTML (`.html`), and source files (`.rs`, `.py`, `.toml`) are all just **files in the Workspace**. Clicking any file in the right `Files` tree opens a tab in the side-by-side Preview Split with automatic native rendering (Tree-sitter syntax highlight for code, native `Markdown` with `Rendered | Source` toggle for `.md`, native `HtmlView` with `Rendered | Source` + external browser link for `.html`). Close the preview split (`×`) anytime to give the Agent full width.
- **Clear role for Terminal**:
  1. A **Remote Login Shell** session IS a full terminal directly in the primary pane.
  2. Any **Managed Agent** session (`copilot-cli` / `opencode`) has a VS Code-style **Collapsible Bottom Terminal Drawer** (`Terminal` button or `Ctrl+\``) attached directly to that Task Folder / Dev Container for ad-hoc commands (`pytest`, `git status`, `nvidia-smi`, or CLI debugging).
- **Dedicated `Changes` tab**: Lists modified files grouped by member sub-repo; clicking a file opens its native Diff tab in the Preview Split (with `+` inline review comments sent back to the Agent).
- **Clean `Env` tab**: Host & GPU state, Task Folder / Dev Container mounts, forwarded credentials, and cross-host continuity actions (**`Remote verify…`** and **`Handoff…`**).

### Narrow-Window Responsive Policy (minimum width `920px`)
- `< 1180px`: Right Workspace Panel auto-collapses (one click from the `Panel` toggle in the session header).
- `< 1000px`: Preview Split overlays or swaps cleanly with the primary session pane; Sidebar narrows to `212px` while all commands stay reachable via `Ctrl+K`.

---

## 5. `gpui-kit` Component Mapping

| Area / Capability | `gpui-kit` Primitive | Notes |
| --- | --- | --- |
| Dock tabs & splits | `DockArea`, `TabBar`, `ResizablePanel` | Serialized layout restored after client upgrade/restart |
| Sidebar tree | `Sidebar`, `Tree` / `VirtualList` | Default `By Workspace`, segmented toggle to `By Server` |
| Dense data tables | `Table` (virtualized, resizable columns) | PRs, Servers, Path Alias & Venv tables, Custom Credentials, Audit & Bot Runs |
| Agent Chat stream | `VirtualList`, `Markdown`, `Accordion` | Inline Approval, Remote Verify, Handoff, and Self-Evolve progress cards |
| Remote Login Shell / PTY | Custom GPU cell grid on `gpui-base` | Reuses theme tokens, focus, and scroll; renders visible viewport only |
| **Multi-Repo Diff** | `gpui-kit` Tree-sitter code/diff view | File tree grouped by member repo + root files; `+` line comments sent to agent |
| **Markdown Preview** | `gpui-kit` native `Markdown` | Zero WebView; tables, code fences, checklists |
| **HTML Preview** | `gpui-kit` native `HtmlView` | Built for agent benchmark/test reports; header shows native badge + external `Link` |
| Overlays & Forms | `Modal`, `Dialog`, `AlertDialog`, `Input`, `Select`, `Switch` | Full keyboard focus management; `Esc` closes topmost surface |
| i18n | `crates/i18n` catalog | `Locale::En` default, `Locale::ZhCn` toggle in Settings / Title Bar |

---

## 6. View-by-View Interaction Specification

### 6.1 Sessions Workbench *(Default View)*
- **Sidebar**: Segmented **`By Workspace`** *(default)* / **`By Server`**, filter input, and **`+ New session…`**. This is the **single** list of sessions (no duplicate top session tab bar). Each Workspace header shows its member repo count (e.g., `llm-stack · 3 repos`); each session row displays status, branch/task name, current host, and runtime (`DevContainer`, `Native`, `zsh -l`). Handed-off sessions stay cleanly under their Workspace.
- **Primary Center Pane**:
  - **Managed Agent sessions (`copilot-cli` / `opencode`)**: Shows the structured conversation, tool blocks, approval cards, **Remote Verify result cards**, **Handoff records**, and composer. Header has one clean row: session title, host & runtime badges, **`Terminal`** drawer toggle (`Ctrl+\``), and **`Panel`** toggle.
  - **Login Shell sessions (`zsh -l` / PowerShell)**: Renders the full persistent remote terminal directly as the primary pane.
- **Side-by-Side Preview Split (on demand)**: Opens automatically when clicking any file in `Files` or any diff in `Changes` (with clean file tabs + `×` close button):
  - Code files (`.rs`, `.py`, `.toml`, …): native Tree-sitter syntax-highlighted preview.
  - Markdown files (`.md`): native `gpui-kit` `Markdown` renderer with `Rendered | Source` toggle.
  - HTML files (`.html`): native `gpui-kit` `HtmlView` renderer (zero Chromium/WebView) with `Rendered | Source` toggle + `Open in browser ↗` external link.
  - Changed files (from `Changes`): native syntax-highlighted Diff viewer with `+` inline review comments sent directly back to the active Agent.
- **Collapsible Bottom Terminal Drawer (`Ctrl+\``)**: Optional persistent shell inside the active Task Folder / Dev Container for running commands side-by-side with the Agent.
- **Right Workspace Panel (3 tabs)**:
  1. **`Files`**: Unified file tree for the active Workspace / Task Folder (member sub-repos, root files like `AGENTS.md`, and `.teammate/artifacts/` reports).
  2. **`Changes`**: Multi-repo modified files grouped by member sub-repo with `+add / -del` counts.
  3. **`Env`**: Host & GPU status, server-local Path Aliases (`.tm/<alias>` / `$TM_<ALIAS>`) & local venv, active forwarded credentials, and **`Remote verify…`** / **`Switch server…` (Handoff)** buttons.
- **Causal New Session Dialog (`Server → Directory/Workspace → Probed Runtime → Server-Local Aliases & Venv`)**:
  1. **Step 1 — Target Server**: Lists `Local` (always ready), online Mesh servers, and uninitialized hosts auto-discovered from `~/.ssh/config` or custom config (picking an uninitialized host reveals an inline **`Setup / Connect…`** action instead of pretending it is ready).
  2. **Step 2 — Directory / Workspace on selected server**: Choose among **(a) Existing Workspace on this server**, **(b) Browse remote folder…** (with optional `Save as Workspace`), or **(c) Create new folder / git clone**; plus an explicit checkbox for **Isolated Task Folder (aligned Git worktrees)** (unchecked by default for plain Login Shells).
  3. **Step 3 — Runtime / Agent (live-probed on selected server, never auto-installed)**: `Login Shell` is always selectable; `copilot-cli` and `opencode` show real probed versions when installed, or appear **disabled** (`Not installed on <server>`) with a transparent **`Open Login Shell`** shortcut. `Dev Container` toggle is enabled only when `docker` or `podman` daemon is detected live on that server.
  4. **Step 4 — Server-Local Path Aliases & Venv (optional)**: Displays **only** the local aliases (e.g., `models -> /mnt/nvme/models` projected as `.tm/models` + `$TM_MODELS`) and local venvs configured on the chosen server—eliminating bogus missing-resource errors.

### 6.2 Needs You *(Blocking Attention Queue)*
- Focuses strictly on items blocking progress across the cluster: command approvals, SSH signing prompts, `waiting_credential` pauses, failing PR checks, and Bot human-approval gates. Every row states host, workspace, exact action/command, and a direct resolve button.

### 6.3 Pull Requests *(Dedicated View, Grouped by GitHub Repo)*
- Collapsible groups per `owner/repo` showing PR count, active online `gh` credential provider client, and single-node ETag sync age.
- Each PR row shows `#number`, title, branch, **Workspace badge** (correlating multi-repo PRs from the same feature), origin server/agent, state, CI check breakdown, Review decision, and actions (`Fix CI`, `Preview diff`, `Open session`, external `GitHub ↗` Link).

### 6.4 Bots & Automations
- Master-detail view: left rule list with On/Off `Switch` (new rules start paused), trigger badge, owner node, and last run outcome; right detail with three tabs:
  1. **Pipeline**: `Precheck` gate command, sequential multi-host step spine, and anti-loop guardrails (cooldown, max retries, isolated Task Folder/DevContainer, read-only option).
  2. **Instruct, SSH Discovery & Path Aliases
- **Nodes tab**: Displays all three server states cleanly:
  - **Local** (`win-desktop`, auto-spawned);
  - **Online (Mesh Connected)** (`gpu-01`, `gpu-02`, `dev-linux`) with source badge (`~/.ssh/config` or `Custom`), OS & GPU availability, Mesh link latency, probed CLIs with versions, active sessions, `Re-probe`, and **`Online upgrade`**;
  - **Discovered / Not Initialized** (e.g., `gpu-03` read-only from `~/.ssh/config`) with **`Setup / Connect…`** button.
  - Header includes **`+ Add server…`** (saves to Teammate's own config, never edits `~/.ssh/config`) and **`Pair manually…`**.
- **Server Bootstrap Dialog (`Setup / Connect…`)**: Probes remote OS/arch via SSH → asks confirmation to download verified `teammated`, `teammate-runner`, `teammate-supervisor`, and `tmate` from **GitHub Releases** and join the Mesh → if automatic download fails (no GitHub access / air-gapped network), displays exact copyable **Manual Install & SCP Fallback Instructions**.
- **Path Aliases & Venvs tab *(replaces VFS)***: Per-server local configuration tables (strictly local to each server, never synced):
  1. **Server Path Aliases**: Maps logical alias names (`models`, `datasets`) to each server's physical directory so scripts using `./.tm/models/...`, `$TM_MODELS/...`, or container `/tm/models/...` stay portable across servers.
  2. **Server Local Venvs**: Maps venv names (`cuda124`, `dev-tools`) to each server's local Python venv path for OS-aware auto-activation.
  3. **Workspace Sync Settings**: Shows **Background Auto-Checkpoint: Off (default)** opt-in switch—switching servers uses fast on-demand structured delta transfer by default.

### 6.6 Credentials *(Strict Two-Zone Panel)*
1. **Zone A — Dynamic / External Credentials (Toggle On/Off ONLY; content never managed)**:
   - Explicit notice: managed by OS / external CLI; Teammate only forwards signing/auth requests and never reads, displays, edits, or stores secret material.
   - Rows (`Local SSH Agent`, `GitHub CLI (gh)`) expose **only** the forwarding `Switch` and confirmation policy `Select`—zero view/copy/edit/delete controls.
2. **Zone B — Custom Forwarded Credentials (Full Add / Edit / Delete)**:
   - Table for `HF_TOKEN`, `JIRA_TOKEN`, `WIKI_TOKEN`, etc.: name, mode (`Zero-plaintext domain proxy` vs `Ephemeral memory injection + redaction`), domain allowlist, online provider client, On/Off `Switch`, and `Edit…` / `Delete` actions (destructive `AlertDialog` names the exact secret and cluster impact).
3. **Zone C — Scrubbed Audit Log**: Timestamp, origin server, session, credential name, target host/operation, and outcome (never plaintext).

### 6.7 In-App Self-Evolve ("Improve Teammate…")
- **Trigger**: Quiet **`Improve Teammate…`** button in the Title Bar (also in `Ctrl+K` and Settings).
- **Dialog**: Textarea for the user's improvement idea, optional checkbox to attach scrubbed active-view context, target build server selector (verifies `cargo`/`rustc` toolchain availability), agent selector (`copilot-cli` / `opencode`), and safe trial mode (`Side-by-side Preview Build` for UI changes, `Isolated Sandbox teammated` for protocol/daemon changes).
- **In-Session Progress Card**: Displays the 6 transparent stages inside a dedicated `self-evolve/<slug>` session under `teammate-dev`:
  1. `Clone / fetch & isolated worktree`
  2. `Read AGENTS.md & .agents/skills/self-evolve/`
  3. `Implement & run cargo fmt / clippy / test`
  4. `Compile candidate binary`
  5. **`Launch safe trial`** (shows a non-blocking blue/amber **`Preview Build`** bar at the top with **`Revert to Stable`**, **`Adopt Locally`**, and automatic crash-rollback-to-agent loop)
  6. **`Open GitHub PR…`** (creates PR via forwarded `gh` + SSH Agent and registers it in the PR Panel under `teammate`).

---
GitHub Release download blocked** | Server Setup dialog fallback panel | Shows exact copyable desktop-download + `scp` commands and direct manual install + `tmate join` commands |
| **Agent not installed on server** | New Session Step 3 (disabled row) | Explains `<agent> not detected on <server>` and offers one-click `Open Login Shell` (never silently installs)
## 7. Edge & Failure States

| Scenario | Visual Location | Message & Recovery |
| --- | --- | --- |
| **`teammated` online upgrade** | Non-blocking top banner | Names node, version transition, and active Runner-hosted session count; clears automatically on re-attach |
| **Remote `teammated` unreachable** | Muted node + pane stale bar | Displays exact last-sync time and `Unknown` task state; never auto-redispatches |
| **All credential clients offline** | Purple `waiting_credential` badge + banner | Names missing credential; resumes automatically when any eligible client reconnects |
| **Self-Evolve Preview Build active** | Distinct top preview bar | Shows branch `self-evolve/<slug>`, `Revert to Stable`, and `Open PR…`; auto-rolls back on crash and feeds stderr back to agent |
| **Missing local weight / venv** | Inline warning in New Session / Verify / Handoff | Lists hosts that have the required asset with one-click switch |
| **Output truncated** | Top strip in Terminal / Logs | States retained byte window honestly |

---

## 8. Windows & Linux Fit

| Detail | Windows 10/11 | Linux (Wayland / X11) |
| --- | --- | --- |
| Window chrome | Custom Win32 title bar with native right controls | Wayland CSD (`xdg-shell`) or WM fallback |
| Shortcuts | `Ctrl+K`, `Ctrl+Shift+P`, `Ctrl+\` | `Ctrl+K`, `Ctrl+Shift+P`, `Ctrl+\` |
| Local IPC | `\\.\pipe\teammated-<user>` | `$XDG_RUNTIME_DIR/teammate/teammated.sock` |
| OS SSH Agent | `\\.\pipe\openssh-ssh-agent` / Pageant | `$SSH_AUTH_SOCK` |
| Graphics | Direct3D 11 + DirectWrite | Vulkan / OpenGL + Fontconfig |

---

## 9. `gpui-kit-design-guides` Checklist

- [x] **Task-first**: Multi-repo parallel sessions, continuity (`Remote Verify` / `Handoff`), deliverables, PRs, Bots, Credentials, and Self-Evolve are directly addressable.
- [x] **Honest promises**: Sentence-case object+verb buttons, `…` on dialogs, explicit delete confirmations, transparent trial/sandbox safety.
- [x] **Restrained hierarchy**: `primary` strictly reserved for default commits; neutral default badges; semantic color only for real state.
- [x] **Native desktop conventions**: Arrow cursor on controls, hand cursor only on external links, surface-fill selection (no left bar), keyboard `Ctrl+K` & `Esc`.
- [x] **Exact alignment & i18n**: Fixed `16px` icon slots, `tabular-nums`, single-owner `1px` hairlines, English default with clean `en` / `zh-CN` switching.
