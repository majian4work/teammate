# Teammate — Personal Multi-Machine Agent Workbench Plan

Status: Architecture converged (v8 — `~/.ssh/config` discovery + GitHub Releases server bootstrap with manual fallback, lightweight Server Path Aliases replacing VFS, causal New Session flow, on-demand Server Switching with opt-in checkpoints OFF by default, **Two-Tier Agent Memory with optional Hindsight MCP integration**, Bots & Workflows, and Built-in Self-Evolve). Stage 1 UI design approved; **Stage 2/3 Rust workspace implementation active** (see [docs/design/UI_DESIGN_SPEC.md](docs/design/UI_DESIGN_SPEC.md) and [docs/design/prototype.html](docs/design/prototype.html)). Research date: 2026-12-22.

## 1. Vision, Goals & Scope

Build an **ultra-lightweight, fast, low-memory** personal desktop workbench (VS Code / Zed dark developer aesthetic) for Windows and Linux to direct, monitor, and schedule coding agents running across multiple machines, inspect their deliverables directly (Diff, Markdown, HTML, GitHub PRs), and run multiple tasks in parallel without interfering with each other.

### Core Principles

- **Lightweight & low-memory first (no Electron bloat)**:
  - 100% native Rust stack: desktop client built on standalone [GPUI](https://github.com/zed-industries/gpui) and [GPUI Kit](https://github.com/longbridge/gpui-kit) GPU rendering; **never embeds Chromium, Electron, or WebView**.
  - **Native deliverable previews**: Diff (Tree-sitter highlighting + inline line comments), Markdown, and static/report HTML render natively through `gpui-kit` on demand with zero browser engine overhead; full interactive JS pages offer a one-click link to open in the external OS browser.
  - Bounded local view projections: inactive tabs release large terminal grids and preview ASTs to keep resident memory at a fraction of traditional Electron IDEs.
- **Parallel isolated work (Multi-Repo Workspaces as first-class citizens)**:
  - A real feature often spans multiple cloned Git repositories inside a plain (non-Git) parent directory. Teammate treats a **Workspace** as the primary unit of work.
  - Each parallel task can optionally materialize an isolated **Task Folder** (aligned Git worktrees for member repositories + linked top-level files like `AGENTS.md`), an isolated **`teammate-runner`** host process, an optional **Dev Container**, and an isolated **session-scoped credential proxy socket**.
  - `gpui-kit` split views let you inspect deliverables alongside the active Agent without cross-talk.
- **Unified naming & shared client control crate**:
  - The persistent daemon is named **`teammated`**.
  - Client-to-local-`teammated` communication and control logic live in an independent **`teammate-client` crate**.
  - Both the GPUI desktop app and the standalone **`tmate` CLI** reuse `teammate-client` and talk exclusively to the local `teammated`.
- **Auto-spawned local daemon + peer-to-peer Server Mesh**:
  - Launching the desktop client (or `tmate`) automatically probes and spawns the local `teammated` detached in the background (closing the UI leaves `teammated` running); headless servers can also run `teammated` as a systemd/Windows service.
  - All `teammated` nodes form a peer-to-peer mTLS Mesh. Joining any single online peer automatically propagates the new node across the entire Mesh so every server and every connected client immediately sees an identical view.
- **Decoupled protocols & zero-loss online upgrades**:
  - Client, `teammated`, and `teammate-runner` communicate strictly through versioned protocols. Disconnecting clients never interrupts work; reconnecting restores full state; `teammated` supports **online zero-loss upgrades** without killing live agents, remote Login Shells, or Dev Containers.
- **English-first with clean i18n interface**:
  - All project docs, code, and default UI copy are in **English**. The UI exposes a lightweight localization interface (`en` default, `zh-CN` supported) so switching languages requires no structural changes.
- **Built-in Self-Evolve loop**:
  - Because Teammate is evolving rapidly, users can launch an in-app **"Improve Teammate…"** agent workflow directly from the window to clone/update the repo, read `AGENTS.md` and built-in self-improvement skills, implement and compile changes, safely trial the candidate build (with crash rollback), and open a GitHub PR.
- **Design-first gate**:
  - Complete the `gpui-kit-design-guides` specification and interactive prototype and obtain explicit user approval before writing Rust application code.

### Out of Scope for v1

Custom LLM or coding-agent implementation, embedded Chromium/WebView, unsupervised multi-agent autonomy without approval gates, mobile apps (protocol left extensible), hosted cloud SaaS, enterprise multi-tenancy, and kernel-level distributed filesystems (FUSE / WinFsp / SSHFS).

## 2. Reference Projects & Technology Choices

| Reference / Library | Verified Capabilities | Adoption & Takeaways |
| --- | --- | --- |
| [GPUI Kit](https://github.com/longbridge/gpui-kit) | Apache-2.0 (v1.1+); single crate pinning standalone [GPUI](https://github.com/zed-industries/gpui); 75+ widgets, serializable `DockArea`, virtual `Table`/`VirtualList`, native `Markdown` & `HtmlView`, Tree-sitter code highlighting, Lucide icons, AccessKit, headless UI integration tests, plus official `gpui-kit-design-guides` | **Adopted as UI foundation**; delivers Zed/VS Code density, native previews, and shields us from raw GPUI pre-1.0 churn |
| [Orca](https://github.com/stablyai/orca) | Multi-repo projects & coordinated Task Folders, seamless Chat UI ↔ raw CLI terminal view, inline diff review comments back to agent, split-anything panes, Needs You queue, Bots with plain-text `MEMORY.md` + `Precheck` + schedules, CLI parity | Shapes our **Multi-Repo Task Folders**, dual Chat/Terminal workspace, diff-comment loop, `tmate` CLI parity, and Bot/Precheck practices |
| [T3 Code](https://github.com/pingdotgg/t3code) | Performance-obsessed desktop UX, unified control across native CLI & [ACP](https://agentclientprotocol.com/overview/introduction) agents, per-thread worktrees, multi-client consistent threads, LAN/Tailscale access | Reinforces strict frame-budget discipline, ACP adapter strategy, and consistent multi-client state |
| [Herdr](https://github.com/herdrdev/herdr) | Persistent background terminal daemon, multi-machine overview, `working`/`blocked`/`idle` state sensing, detach/reattach | Informs background runner lifecycle decoupling and honest distinction between reconnect vs host reboot |
| [Rex](https://www.superlogical.com/rex) / [RexPocket](https://github.com/leizhiyuan/rexpocket) | Separate control-event stream and terminal-data stream, terminal snapshot + byte-offset resume, pluggable LAN/Tailscale/SSH transports | Control plane replicates mesh-wide while high-bandwidth terminal bytes relay on demand; transport abstracted early for Tailscale |
| [GitHub Copilot CLI](https://github.com/github/copilot-cli) | First-wave Agent #1; Linux & Windows, interactive CLI, container server mode, `GH_TOKEN`/`GITHUB_TOKEN` auth, MCP/LSP | Supported via native Login Shell, managed adapter, and **Dev Container isolation** |
| [OpenCode](https://github.com/anomalyco/opencode) | First-wave Agent #2; open-source cross-platform coding agent, TUI, `build`/`plan` modes, structured integration | Supported via managed adapter, Login Shell, and Dev Container isolation |

Note: Native Windows GPUI builds require MSVC + Windows SDK (`fxc.exe` for release shaders). Linux requires Wayland/X11 libraries, Fontconfig, and Vulkan/OpenGL drivers.

## 3. Domain Model & Core Workflows

### Unified Hierarchy & Addressing (`Server -> Workspace -> Tab -> Pane` + `VGroup`)

- **Server (`server_id`)**: A machine running `tmated` (`local` or a Mesh peer; `server_id` never contains `/`).
- **Workspace (`w1`, `w2`, …)**: A real working directory on a Server, uniquely keyed by `(server_id, normalized root_path)`. Owns files, Git status, directory env, and its Tabs.
- **Tab (`t1`, `t2`, …)**: An interactive view inside a Workspace.
- **Pane (`p1`, `p2`, …)**: A single detached `tmate-runner` PTY / Login Shell / Agent process inside a Tab (an unsplit Tab contains `p1`).
- **VGroup (Virtual Group)**: Links 2+ Workspaces across different Servers (`Active / Standby / Outdated / Diverged`) for `Handoff`, `Remote Verify`, and opt-in `Auto-Checkpoint`. Only `VGroup` members participate in Sync.
- **Hierarchical Address (`server_id/wx/ty/pz`)**: Prefix-addressable coordinates (`server_id`, `server_id/w1`, `server_id/w1/t2`, `server_id/w1/t2/p1`) with 1-based monotonic numbering (never reused within a parent) surfaced in both UI and CLI/Agent interop.

- **Servers (Auto-Discovered from `~/.ssh/config` + Custom Config)**:
  - Teammate parses `~/.ssh/config` (`%USERPROFILE%\.ssh\config` on Windows) **read-only** to list your SSH hosts automatically (skipping wildcards such as `Host *`), and lets you add extra servers saved strictly in Teammate's own config file without modifying `~/.ssh/config`.
  - Every server has one of three clear states: **`Local`** (auto-spawned local `teammated`), **`Discovered / Not Initialized`** (known SSH host without `teammated` yet — one-click **`Setup / Connect…`** probes OS/arch over SSH and downloads matching binaries from GitHub Releases, or prints exact manual commands if download fails), and **`Online (Mesh Connected)`** (reporting live probed CLIs, Docker/Podman, GPUs, and local path aliases/venvs).
- **`teammated` Node & `teammate-runner` (Session Host)**: Persistent daemon on each online server acting as local IPC gateway and peer-to-peer Mesh node; `teammate-runner` stays minimal and directly holds PTY/ConPTY, Login Shells, agent subprocesses, and Dev Container `exec` sessions so `teammated` upgrades online with zero disruption.
- **Multi-Repo Workspace & Optional Task Folder**: A real directory on a server (may be a plain non-Git parent folder containing multiple cloned Git repos + loose root files like `AGENTS.md`). Saved as a reusable Workspace once selected or created. Parallel tasks can opt into isolated **Task Folders** (aligned member Git worktrees + linked root files) or attach directly to the directory for quick shell debugging.
- **Server-Local Path Aliases & Local Venvs *(replaces VFS)***: Per-server local settings only—no virtual filesystem or FUSE. Each server maps named aliases (e.g., `models -> /mnt/nvme/models` on `gpu-01`, `models -> /data/weights` on `gpu-02`) and local Python venvs (e.g., `cuda124 -> /opt/venv/cuda124`) stored on **that server's own disk** (never synced across machines). Sessions project `.tm/<alias>` symlinks/Junctions + `$TM_<ALIAS>` env vars (and `/tm/<alias>` RO bind-mounts inside Dev Containers) so scripts remain portable across servers with zero code edits.
- **Credentials & Forwarding**: Dedicated client-side Credentials panel cleanly separated into **Dynamic / External credentials** (SSH Agent, `gh` CLI — toggle On/Off only, content never read or managed) and **Custom credentials** (`HF_TOKEN`, `JIRA_TOKEN`, `WIKI_TOKEN`, etc. — full Create/Edit/Delete; metadata synced across all `teammated` nodes).
- **Sessions, Deliverables & GitHub PRs**: Cross-machine sessions with Agent Conversation (or full Login Shell), collapsible Bottom Terminal Drawer, unified `Files` previewer (native code highlight / Markdown / HTML), multi-repo `Changes` Diff, and Repo-grouped GitHub PR tracking.
- **Bots, Rules & Self-Evolve**: Declarative scheduled/event-driven automations with low-cost `Precheck` and multi-host linear pipelines, plus an in-app Self-Evolve workflow to improve Teammate itself.

### End-to-End Scenarios

1. **Discover & bootstrap a remote server**: Launch Teammate (local `teammated` starts automatically). Your `~/.ssh/config` hosts appear immediately in **Servers**. Click **`Setup / Connect…`** on `gpu-03`: Teammate detects `linux/x86_64` over SSH, downloads verified `teammated`, `teammate-runner`, `teammate-supervisor`, and `tmate` from GitHub Releases, starts them, and joins the Mesh (or shows exact copyable manual install/SCP commands if the server cannot reach GitHub).
2. **Causal session creation (no magic auto-install)**: Click `+ New session…`: pick **Target Server** → pick an existing Workspace on that server, browse a remote folder, or create/clone a new folder → pick from **live-probed runtimes actually installed on that server** (`Login Shell` always ready; `copilot-cli` / `opencode` / `Dev Container` enabled only when detected, with a transparent `Open Login Shell` link if missing) → optionally attach that server's own local Path Aliases & Venv.
3. **Server unavailable → fast switch to another server**: When `gpu-01` becomes busy or unavailable, click **`Switch server…` (Handoff)** to `gpu-02` (or **`Remote verify…`** to borrow an idle GPU read-only): Teammate automatically creates/updates the workspace folder on `gpu-02`, restores member Git repos + uncommitted in-progress patches + loose root files (skipping build artifacts, weights, and venvs), binds `gpu-02`'s local `.tm/models` / `$TM_MODELS` & venv, and resumes your session with conversation summary + diff context. (Background auto-checkpointing stays **OFF by default** as an opt-in extension for later crash-recovery needs.)
4. **Configure credentials once, use everywhere safely**: Enable OS SSH Agent / `gh` toggles and add `HF_TOKEN` / `JIRA_TOKEN` / `WIKI_TOKEN` on your trusted desktop. As long as any single credential-bearing client is online, all remote servers and Dev Containers can use them without ever writing plaintext keys to server disk.
5. **Repo-grouped GitHub PR tracking**: Agent-created PRs auto-appear grouped by GitHub Repo with CI checks, Review status, conflicts, and parent Workspace badge—polled by a single node using ETag conditional requests via an online client's `gh` credential.
6. **Zero-loss online upgrades & in-app Self-Evolve**: Upgrade `teammated` rolling across nodes without interrupting active sessions; or click **"Improve Teammate…"** inside the window to have an agent modify Teammate using `AGENTS.md` + built-in skills, compile, safely trial the build, and submit a PR.

## 4. UI Design-First Specification (Dark VS Code / Zed Aesthetic + `gpui-kit`)

### 4.1 Visual Direction & Internationalization

Built strictly on `longbridge/gpui-kit` and its normative `gpui-kit-design-guides`:

- **Dark-first semantic tokens**: Layered charcoal/slate surfaces with single-owner `1px` hairlines via `cx.theme()` (zero raw hex/rgb literals in feature views). Scarce `primary` accent reserved for default decision commits; semantic colors (`success`, `warning`, `info`, `credential`, `danger`) used strictly for real status alongside icon + text labels.
- **Compact developer ergonomics**: High information density without crowding; monospace + tabular numerals for paths, branches, terminals, diffs, token names, and metrics. Native desktop pointer rules (arrow cursor on controls; hand + underline only on external `Link` URLs; no left colored selection stripe; no hover-only essential actions).
- **Internationalization (i18n) interface**:
  - **English (`en`) is the default language** across all views, menus, dialogs, and CLI output.
  - All user-facing strings route through a lightweight typed translation interface (`t!(key)` / `Locale::En | Locale::ZhCn`) with hot-swappable runtime locale preference in Settings and CJK fallback font stacks (`Inter` / `IBM Plex Sans` + `JetBrains Mono` with Windows/Linux CJK fallbacks).

### 4.2 Five-Zone IDE Shell & Views

Narrow **Activity Bar** + collapsible **Primary Sidebar** + splittable **`gpui-kit` Dock Workspace** + collapsible **Right Inspector** + high-density **Status Bar**, plus global Command Palette (`Ctrl+K` / `Ctrl+Shift+P`) and `Esc` overlay dismissal.

| Activity Bar View | Core Content (`gpui-kit` primitives) | Key Actions |
| --- | --- | --- |
| **Sessions** *(default)* | **Left Sidebar** (**`By Workspace`** default / **`By Server`** toggle): owns the session list (isolated multi-repo Task Folders, managed agents, persistent Login Shells, Dev Containers—no duplicate top session tab bar).<br/>**Center Workbench**: primary pane is the active **Agent Conversation** (or **Login Shell** directly for shell sessions); clicking any file or diff opens a side-by-side **Previewer Split** with file tabs; a collapsible **Bottom Terminal Drawer** (`Ctrl+\``) attaches an interactive shell inside the same Task Folder/Container.<br/>**Right Workspace Panel** (3 tabs): **`Files`** (unified workspace explorer with native code highlighting, Markdown rendering, and HTML rendering), **`Changes`** (multi-repo Git diffs), and **`Env`** (host/GPU, mounts, credentials, continuity). | `New session…`; click any file in `Files` (`.rs`/`.md`/`.html`) to preview natively beside the agent; click any modified file in `Changes` for multi-repo Diff + inline review comments; toggle bottom `Terminal` drawer; **`Remote verify…`** & **`Handoff…`** when a GPU is unavailable |
| **Needs You** | Unified blocking queue across the entire Mesh: tool approvals, SSH signing prompts, `waiting_credential` stalls, failing PR checks, Bot approval gates | One-click approve/sign/jump to session; authoritative server-side concurrency guard prevents duplicate execution |
| **Pull Requests** | **Dedicated view grouped by GitHub Repo**: PR number, title, branch, parent **Workspace badge**, origin server/agent, Open/Draft/Merged, CI check breakdown, Review decision, conflicts, sync freshness | Filter (`All` / `Needs attention` / `CI failing` / `Ready to merge`); `Preview diff`, `Open session`, `Fix CI…`, external `GitHub ↗` Link |
| **Bots & Rules** | Master-detail view for scheduled/event-driven Bots, `Precheck` gate commands, multi-host linear Workflow pipelines, plain-text `instructions.md` & `memory.md`, run history, and external `tmate events --json` hook | Toggle On/Off (new rules start paused); `Run now` (bypasses precheck); jump into Bot-created Task Folder |
| **Servers** | **Nodes tab**: Local node + read-only `~/.ssh/config` discovered hosts + manually added hosts; live GPU status, probed CLIs (`copilot`/`opencode`/`docker`/`gh`), one-click **`Setup / Connect…`** (GitHub Releases auto-download + manual fallback), and **`Online upgrade`**.<br/>**Path Aliases & Venvs tab**: Server-local path aliases (`.tm/<alias>` / `$TM_<ALIAS>`) and server-local Python venvs (never synced) | `+ Add server…` (saved to Teammate config); `Setup / Connect…`; `Re-probe`; rolling online `Upgrade`; edit server-local path aliases & venvs |
| **Credentials** | **Strictly split into two zones**:<br/>1) **Dynamic / External** (OS SSH Agent, `gh` CLI): **On/Off switch & confirmation policy ONLY—content is never read, shown, or edited**.<br/>2) **Custom Forwarded Secrets** (`HF_TOKEN`, `JIRA_TOKEN`, `WIKI_TOKEN`, …): full **Add / Edit / Delete**, domain allowlist, forwarding mode; plus scrubbed audit log | Toggle dynamic sources; Add/Edit/Delete custom secrets (metadata synced Mesh-wide instantly); emergency `Pause all` |
| **Settings** | Local `teammated` status, `tmate` CLI check, **Language (`English` / `简体中文`)**, theme/font, memory bounds, Dev Container engine, update channel, and **Self-Evolve** config | Switch locale; configure self-dev repo URL & default build host; trigger updates; export scrubbed diagnostics |

In addition, the Title Bar includes a quiet **`Improve Teammate…`** button (also in `Ctrl+K`) launching the **Self-Evolve** workflow.

### 4.3 Stage 1 Approval Gate

Full spec in [docs/design/UI_DESIGN_SPEC.md](docs/design/UI_DESIGN_SPEC.md) and interactive review prototype in [docs/design/prototype.html](docs/design/prototype.html). Rust application coding begins only after design approval.

## 5. System Architecture: `teammated` + `teammate-client` + Peer Mesh

```mermaid
flowchart TB
    subgraph M1[Machine A — Desktop Workstation]
        GUI[GPUI + gpui-kit Desktop] --> CC1[teammate-client crate]
        CLI[tmate CLI] --> CC1
        CC1 <-->|Local IPC: UDS / Named Pipe<br/>Auto-spawned & detached| S1[teammated A]
        GUI -.->|OS SSH Agent + Local Secret Vault| VAULT1[(OS Keychain / SSH Agent)]
        S1 <-->|Local IPC| R1[teammate-runner]
        R1 --> RT1[Native Shell / Agent / Self-Evolve]
        S1 --> DB1[(SQLite)]
    end

    subgraph M2[Machine B — GPU Server 01]
        S2[teammated B] <-->|Local IPC| R2[teammate-runner]
        R2 --> DC2[Dev Container: copilot-cli<br/>RW Task Folder + RO Models + Cred Proxy]
        R2 --> SH2[Login Shell: opencode / debug]
        S2 --> DB2[(SQLite)]
    end

    subgraph M3[Machine C — GPU Server 02 / Newly Joined]
        S3[teammated C] <-->|Local IPC| R3[teammate-runner]
        R3 --> RV3[Remote Verify RO Slot / Handoff Task Folder]
        S3 --> DB3[(SQLite)]
    end

    S1 <==>|Mesh: mTLS over QUIC/TCP<br/>Pluggable Tailscale backend| S2
    S2 <==>|Gossip membership & causal sync| S3
    S1 <==>|Auto-discovered direct / relay link| S3
```

### 5.1 Shared `teammate-client` Crate & Auto-Spawned Local `teammated`

- **`crates/teammate-client`**: Encapsulates local IPC (Linux UDS / Windows Named Pipe), single-instance lock & auto-spawn of local `teammated`, protocol negotiation, typed RPCs, snapshot + incremental event stream, on-demand terminal byte streams, and client-side credential provider callbacks.
- **Full CLI parity (`tmate`)**: `tmate status`, `tmate servers ls`, `tmate join <token>`, `tmate shell <server>`, `tmate run <server> --workspace <ws> --agent copilot --devcontainer`, `tmate verify <session> --on <server>`, `tmate handoff <session> --to <server>`, `tmate prs`, `tmate bot run <id>`, `tmate events --json`, `tmate evolve "<idea>"`, `tmate upgrade`.
- **Detached background lifecycle**: When spawned by the desktop app or `tmate`, `teammated` detaches completely (Linux `setsid`; Windows `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB`) so closing the client leaves all Mesh connections and sessions alive. Headless servers also support `systemd` / Windows Service supervision.

### 5.2 Server Discovery (`~/.ssh/config`), GitHub Releases Bootstrap & Peer Mesh

- **Server discovery without touching user SSH files**:
  - Reads `~/.ssh/config` (`%USERPROFILE%\.ssh\config` on Windows) **read-only** to populate known SSH hosts (ignoring wildcard patterns like `Host *`).
  - Manual **`+ Add server…`** entries are stored exclusively in Teammate's own config (`~/.config/teammate/servers.toml` / `%APPDATA%\teammate\servers.toml`).
- **One-click remote bootstrap with transparent manual fallback**:
  1. Connecting an uninitialized SSH host runs a non-destructive SSH probe (`uname -s/-m` or PowerShell OS/arch check) via the user's existing SSH Agent / config.
  2. After user confirmation, Teammate downloads the matching release archive (`teammated`, `teammate-runner`, `teammate-supervisor`, `tmate`) directly from **GitHub Releases**, verifies SHA-256 / Ed25519 signature, installs to `~/.local/bin/` (or `%LOCALAPPDATA%\teammate\bin`), starts `teammated`, and runs `tmate join` with a short-lived pairing token.
  3. **Automatic fallback on download failure**: If the remote host cannot reach GitHub (firewalled intranet, corporate proxy, air-gapped GPU box), Teammate never fails obscurely—it immediately displays exact copyable **manual instructions** for both options: (a) download the matching archive on the desktop and `scp` it to the server, or (b) run exact `curl`/`PowerShell` + `tmate join` commands manually.
- **Peer-to-peer Mesh & Tailscale hook**:
  - Every `teammated` has a public-key-derived `NodeId` and an mTLS certificate signed by the personal cluster CA. Joining **any** online peer propagates signed membership and probed capabilities across the Mesh via SWIM/Gossip so every server and client sees the new node immediately.
  - `MeshTransport` trait abstracts physical networks: v1 ships QUIC/TCP + mTLS (works seamlessly over LAN, WireGuard, host Tailscale/MagicDNS, plus SSH tunnel fallback when direct ports are blocked) and reserves drop-in userspace Tailscale (`tsnet` / Headscale) or local `tailscaled` API.

## 6. Agent Runtime: Live Capability Probing, Copilot CLI, OpenCode, Login Shell & Dev Containers

**Strict "no black-box auto-install" rule**: Every online `teammated` probes what is actually installed on its own machine (scanning login PATH plus standard user bins such as `~/.local/bin`, `~/.opencode/bin`) and broadcasts exact versions (`copilot-cli`, `opencode`, `docker`, `podman`, `gh`, `git`, `cargo`, GPU inventory). The UI never lets you select an uninstalled runtime and never installs third-party CLIs behind your back—uninstalled agents appear disabled with a one-click **`Open Login Shell`** button so you can install/authenticate them transparently.

1. **Persistent Remote Login Shell (always available)**: Launch `bash -l`/`zsh -l`/`fish -l` (Linux) or PowerShell 7 / Git Bash / WSL (Windows) on any server with workspace directory, server-local path aliases (`.tm/<alias>` + `$TM_<ALIAS>`), selected server-local venv activation, and credential proxy injected. Survives client disconnects and `teammated` online upgrades.
2. **Managed Agent Adapters (`copilot-cli`, `opencode` first)**: `AgentAdapter` trait standardizes version probing, session start/resume, structured events (ACP / SDK / JSON when available, graceful PTY fallback with explicit state provenance), approval interception, and PR link attribution.
3. **Dev Container Security Isolation**:
   - Enabled only when `docker` or `podman` daemon is live on the target server; honors `.devcontainer/devcontainer.json` (or offers a built-in hardened Teammate image template).
   - `teammate-runner` attaches via PTY (`docker/podman exec -it`), keeping sessions alive across disconnects and `teammated` upgrades.
   - **Least-privilege mounts**: only the active Workspace / Task Folder is mounted `rw`; selected server-local path aliases (e.g., `models`) are strictly `ro` at fixed `/tm/<alias>` paths; credentials enter only via session-scoped proxy sockets—**never bind-mount `~/.ssh`, `~/.config/gh`, or host keychains into containers**.

## 7. Multi-Client Consistency, Replication & Reconnect

Personal multi-machine setups routinely experience sleeping laptops and transient partitions; global Raft would stall writes whenever a laptop closes. Teammate uses a hybrid **Authoritative Single-Writer + Causal Event Log Replication + Anti-Entropy** model:

- **Consistent mesh-wide control view**: Cluster membership, workspaces, local resource indices, credential catalog metadata, tasks/sessions, approvals, PR state, and Bot definitions replicate to every `teammated`'s SQLite via `(origin_node_id, origin_seq)` + HLC timestamps. Online clients across different machines converge within sub-second latency; rejoining or newly paired nodes reconcile automatically via Version Vector anti-entropy.
- **Conflict-free write routing**: Mutations on a live session (approve, cancel, send message, handoff) carry `request_id`, `idempotency_key`, and `expected_version` and route to the session's authoritative owner `teammated`. Concurrent approvals from two clients commit strictly once; the second receives a clean conflict/already-handled response.
- **On-demand high-bandwidth relay**: Terminal bytes, large logs, and preview files stay bounded on the executing node and relay with backpressure only while a client actively views them (snapshot + high-water offset + incremental stream).
- **Honest offline state & atomic client reconnect**: Unreachable nodes retain their last known snapshot marked with last-sync timestamp and `unknown` run state (never silently re-dispatched). Client-to-local-`teammated` reconnects atomically bridge snapshot + event cursor, rebuilding snapshot automatically on cursor expiry.

## 8. Seamless & Zero-Loss Online Upgrades

- **Process split**: `teammate-runner` stays minimal and directly owns PTY/ConPTY, Login Shells, agent subprocesses, and Dev Container exec sessions.
- **Online `teammated` upgrade**:
  1. Download and verify Ed25519 signature + SHA-256; run SQLite WAL checkpoint and snapshot backup.
  2. Maintain `N` / `N-1` compatibility across Client IPC, Mesh, and Runner IPC plus Expand-Contract SQLite migrations for rolling cluster upgrades.
  3. Drain in-flight writes and hand off smoothly: Linux via `teammate-supervisor` / socket handoff; Windows via `teammate-supervisor` managing versioned directories (`versions/<ver>/teammated.exe` + `current` pointer) to avoid locked-`.exe` issues and take over the Named Pipe cleanly.
  4. New `teammated` scans the local runner registry, re-attaches live `teammate-runner` instances, and catches up buffered bytes from the last acknowledged offset—**zero dropped agents, zero lost state**.
  5. Automatic rollback to the prior version + backup if health checks fail within the startup window.
- **Client & `tmate` upgrades**: Verified atomic replacement (sourced from release channel or local `teammated` cache); desktop client persists window geometry and `DockArea` layout and restores seamlessly on restart.

## 9. Repo-Grouped GitHub PR Panel (`gh` Credential Forwarding)

- Auto-extracts `owner/repo#number` when agents run `gh pr create` or push branches, binding each PR to its `WorkspaceId`, `TaskId`, `SessionId`, and `ServerId` (manual linking also supported).
- **Shared online `gh` credential + single-node deduplicated polling**: As long as **any single online client** has `gh` forwarding enabled, a single deterministic `teammated` polls GitHub using `ETag` / `If-None-Match` conditional requests and replicates deltas across the Mesh—avoiding rate-limit multiplication. If all credential-bearing clients go offline, the panel displays the last snapshot with explicit staleness metadata and auto-refreshes once any client reconnects.
- Displays PR status, CI checks, Review decisions, merge conflicts, and parent **Workspace badge** (correlating multi-repo PRs from the same feature), with one-click jump to session, native Diff preview, or `Fix CI…` dispatch. `ForgeAdapter` trait reserves future GitLab/Gitea support.

## 10. Security & Two-Tier Credential Forwarding

Core rule: **Secrets stay on trusted user clients; remote servers and Dev Containers never write plaintext private keys or long-lived tokens to disk.**

### 10.1 Dedicated Credentials Panel: Strict Two-Zone Separation

1. **Dynamic / External Credentials (Toggle On/Off ONLY — content never managed)**:
   - Covers OS **SSH Agent** (Linux `$SSH_AUTH_SOCK`; Windows `\\.\pipe\openssh-ssh-agent` / Pageant), local **`gh` CLI auth state**, and future dynamic SSO/cloud CLIs.
   - Teammate detects availability and lets you toggle **Forwarding On/Off** and choose **Confirmation Policy** (`Confirm every sign` vs `Allow for session`), while **never reading, displaying, editing, or storing key/token material**.
2. **Custom Forwarded Credentials (Full Add / Edit / Delete)**:
   - Add, edit, or delete custom named secrets (`HF_TOKEN`, `JIRA_TOKEN`, `WIKI_TOKEN`, etc.) with target domain allowlists and forwarding mode.
   - Plaintext values live strictly in the client's OS Keychain (Windows Credential Manager / Linux Secret Service) or encrypted local client vault; only non-sensitive metadata (name, mode, domain allowlist, active provider client IDs) syncs across all `teammated` nodes so every server sees them immediately.

### 10.2 Forwarding Mechanisms & Least Privilege

1. **SSH Agent Forwarding**: Remote `teammate-runner` exposes a session-scoped UNIX socket (or Windows Named Pipe); signing requests tunnel over mTLS to an online authorizing client with confirmation policy and full audit log (never persists private keys on servers or inside Dev Containers).
2. **Custom Token & `gh` HTTP Proxy Injection (Default — Zero Plaintext on Remote)**: Remote processes receive a session-scoped proxy endpoint; only requests matching the credential's domain allowlist (`api.github.com`, `huggingface.co`, `jira.corp.internal`) receive `Authorization` headers injected on the fly by an authorizing client or memory-only broker.
3. **Ephemeral Memory-Only Env Injection (Opt-In for Tools Incompatible with Proxies)**: Injected strictly into child process memory (`unset` in shell history, never written to `.env`, never printed in logs) with live output redaction.
4. **Revocation & Multi-Client Fallback**: Disconnecting a client immediately revokes its active credential leases; if another online client also has the credential enabled, the Mesh seamlessly routes new requests to it.

## 11. Multi-Repo Workspaces, Server-Local Path Aliases & Fast Server Switching

Teammate deliberately **drops the heavy "VFS / virtual filesystem" abstraction** (no FUSE, WinFsp, or `LD_PRELOAD` path interception). Instead, it combines two simple, rock-solid primitives tailored to real multi-machine workflows:

### 11.1 Server-Local Path Aliases & Local Venvs (Portable Scripts Without FUSE)

Model weights and Python venvs live strictly on **each server's own local disk** and are **never synced** across servers. To keep your training/evaluation scripts working across servers without editing paths:

| Server-Local Config | Example on `gpu-01` | Example on `gpu-02` | How Scripts Consume It Unchanged |
| --- | --- | --- | --- |
| **Path Alias (`models`)** | `/mnt/nvme/models` | `/data/weights` | Projected into the active Workspace as `.tm/models` (Linux symlink / Windows NTFS Directory Junction, no admin needed), env var `$TM_MODELS`, and inside Dev Containers as read-only `/tm/models` |
| **Local Venv (`cuda124`)** | `/opt/venv/cuda124-py312` | `/srv/venvs/cu124` | Auto-activated at session / Login Shell / Remote Verify launch (`bin/` on Linux, `Scripts/` on Windows) via `VIRTUAL_ENV` + `PATH` |

Scripts written against `./.tm/models/qwen2.5-72b-awq`, `$TM_MODELS/qwen2.5-72b-awq`, or `/tm/models/...` run unmodified on every server. Hardcoded machine-specific absolute paths (e.g., `/mnt/nvme/...`) are intentionally left un-intercepted to keep the runtime lightweight and predictable.

### 11.2 Fast Server Switching (On-Demand by Default; Auto-Sync OFF by Default)

Core workflow: create a Workspace on Server A first; when Server A becomes busy or unavailable, switch quickly to Server B with nearly all setup automated.

**Structured Workspace Delta Package** (compact — typically hundreds of KB to a few MB):
1. `workspace.toml` manifest (member Git repos, relative paths, branches, base commits);
2. Incremental Git bundles/refs per modified member repo over mTLS Mesh (**no need to push half-finished branches to GitHub**);
3. In-progress **uncommitted diffs / untracked small files** per repo + non-ignored top-level workspace files (e.g., `AGENTS.md`, `docker-compose.yml`);
4. **Always excludes** build caches (`target/`, `build/`, `node_modules/`), model weights, and Python venvs.

**Two On-Demand Switching Modes**:
1. **Primary — Switch Server / Workspace Handoff (Single-Writer Transfer)**:
   - On `gpu-02`, Teammate automatically creates/updates the Workspace folder under `gpu-02`'s default workspace root (no pre-setup required), restores member Git repos + applies in-progress uncommitted patches + root files, attaches `gpu-02`'s local `.tm/<alias>` & matching local venv, and seeds the continued session with conversation summary + multi-repo diff context.
   - Single-writer ownership transfers atomically to `gpu-02`; `gpu-01`'s old folder is marked **Handed Off / Read-Only Archive** so the two servers never diverge.
2. **Lightweight — Remote Verify (Read-Only Borrowed GPU)**:
   - Pushes the same structured delta one-way into a **strictly read-only ephemeral slot** on an idle GPU server, runs your test/benchmark using that server's local weights & venv, and streams logs + HTML/Markdown reports back into the current session with zero conflict. Includes one-click **`Escalate to Handoff`** if multi-turn debugging is needed.

**Background Auto-Checkpoint / Auto-Sync (OFF by Default — Preserved as Opt-In Extension)**:
- Because workspace change volume varies widely, **automatic background syncing/checkpointing is disabled by default**.
- The protocol and `crates/workspace-sync` keep a clean **opt-in Checkpoint hook** (per-workspace or global toggle in Settings) so users who later want crash-resilient failover even when the original server drops completely offline before clicking `Switch server…` can enable periodic debounced delta snapshots with configurable size caps.

### 11.3 Two-Tier Agent Memory & Optional Hindsight Integration (Seamless Handoff + Long-Term Learning)

Moving code patches alone is only half of seamless server switching — agents also need **immediate task continuity** and **long-term project knowledge accumulation** without bloating `teammated`. Teammate uses a clean two-tier memory architecture:

- **Layer 1 — Built-In Lightweight Handoff & Local Memory (Default, Zero External Dependencies)**:
  - Stored purely in `teammated`'s bundled SQLite (with FTS5 full-text search) plus human-readable, Git-friendly `HANDOFF.md` and per-workspace `memory.md` files replicated cleanly via Mesh causal sync and packaged into Workspace Deltas.
  - **Deterministic Handoff Context**: Whenever you trigger **`Switch server…` (Handoff)** or **`Remote verify…`**, Teammate attaches a structured handoff dossier (active goal, modified repos/files, latest failing test/compiler output, key decisions, and explicit next steps) alongside uncommitted patches so the resumed agent on Server B continues immediately even completely offline.
  - **Secret hygiene**: Memory capture passes through `crates/credentials` live redaction so tokens/PII are never written into `HANDOFF.md` or SQLite memory entries.
- **Layer 2 — Optional External `MemoryProvider` Plugin (First-Class [Hindsight](https://github.com/hindsightai/hindsight) MCP / HTTP Integration)**:
  - Rather than embedding Python, PostgreSQL/`pgvector`, or heavy embedding/reranker models into every `teammated` node, Teammate defines a lightweight `MemoryProvider` trait with **Hindsight** as the first-class optional backend (pointing to a user-hosted Docker `hindsight` instance on any always-on server or Hindsight Cloud).
  - **Per-Workspace Bank Mapping**: Each Multi-Repo Workspace maps cleanly to an isolated Hindsight `bank_id`. When launching `copilot-cli`, `opencode`, or a Dev Container on *any* server in the Mesh, Teammate automatically injects the Workspace's Hindsight MCP endpoint (`http://<hindsight-host>:8888/mcp/<bank_id>/`, optionally proxied over the Mesh so isolated GPUs/containers need zero direct internet/LAN exposure).
  - **Lifecycle Hooks**:
    - On session start / server switch: seed the agent with Layer 1 `HANDOFF.md` plus optional Hindsight `recall` / consolidated **Mental Models & Pages** (settled project architecture, conventions, past pitfalls).
    - On session completion / explicit `Switch server…`: trigger `sync_retain` (with redaction / Hindsight Memory Defense enabled) so verified lessons accumulate across machines and sessions over time.

## 12. Bots, Custom Rules & Extensible Workflow Engine

Inspired by [Orca Bots / Automations](https://orca.dev/docs/bots) while staying lightweight and 100% self-hosted on the `teammated` Mesh:

### 12.1 Core Practices & Safety Guardrails

1. **Plain-text declarative definitions**: Rules in TOML/YAML paired with human-readable, Git-friendly, rollbackable `instructions.md` and `memory.md` (secrets strictly forbidden in memory files).
2. **Low-cost `Precheck` gate**: Runs a fast deterministic check/command before waking an agent (exit `0` continues; non-zero logs `skipped_precheck` with zero model/Copilot quota spent).
3. **Anti-loop & least-privilege guardrails**: New rules start **Paused** (test via `Run now` first); code-editing runs execute inside isolated Task Folders / optional Dev Containers; enforce cooldown windows, max retries per PR, concurrency caps, read-only patrol mode, untrusted-data framing on external PR comments, and mandatory **Needs You** approval gates before push/merge.
4. **Mesh-wide deduplication (Single-Owner Lease)**: Rule definitions and run histories replicate across all nodes, but each cron slot or event fires strictly once via a deterministic idempotency key (`rule_id + pr_sha + check_id` or `rule_id + cron_slot`) claimed by one authoritative `teammated`. `missed_run_grace` prevents wake-up storms on sleeping laptops.

### 12.2 Layered Design: Lean Built-in Core + Open Extension Surface

- **Layer 1 (Built-in Core)**: Cron/preset schedules + self-hosted internal events (`pr.ci_failed`, `pr.review_requested`, `pr.comment_added`, `session.completed`, `session.failed`, `workspace.handed_off`) driving sequential multi-host steps (`precheck` → `agent_session` → `workspace_sync / remote_verify` → `shell` → `artifact_report` → `notify / needs_you`).
- **Layer 2 (Open Extensions without bloating `teammated`)**:
  - **`tmate events --json` + `tmate run`**: Any 20-line Python/Shell/Rust script can subscribe to the live Mesh event bus and act as an external Connector (Slack, Feishu, Telegram, Jira) or custom DAG orchestrator.
  - **Pluggable traits & signed local Webhook**: `crates/automation` reserves `TriggerProvider`, `ActionProvider`, and `WorkflowEngine` traits plus an optional HMAC-verified local Webhook endpoint for future DAG engines or external connectors.

## 13. Built-In Self-Improvement Workflow ("Self-Evolve")

Because Teammate will evolve rapidly through daily dogfooding, the workbench includes a dedicated **Self-Evolve** loop accessible directly from the Title Bar (**`Improve Teammate…`**), Command Palette (`Ctrl+K`), or `tmate evolve "<idea>"`:

### 13.1 End-to-End Self-Evolve Pipeline

1. **Capture Idea & Optional Context**: User enters an improvement idea (e.g., *"Add a filter in the PR panel to hide Draft PRs and persist it per workspace"*), optionally attaches current view metadata or recent scrubbed error logs, chooses target build server (local machine or a faster same-OS/arch peer), agent (`copilot-cli` or `opencode`), and isolation mode.
2. **Clone / Fetch & Isolated Worktree**: Ensures the `teammate` repository is cloned/fetched inside the dedicated `teammate-dev` workspace and creates a clean isolated worktree on branch `self-evolve/<slug>`—never touching your running install or unrelated branches.
3. **Bootstrap from In-Repo `AGENTS.md` & Built-In Skills**: Automatically primes the agent with:
   - Root **`AGENTS.md`**: Workspace layout, crate dependency rules (e.g., `ui` never touches `server-core`/`storage`; `desktop` & `tmate` share `teammate-client`), `N`/`N-1` protocol compatibility, i18n rules (`en` default + translation keys), and verification commands.
   - Built-in **`.agents/skills/self-evolve/`**: Modular skills covering `gpui-kit-design-guides` (semantic tokens only, desktop conventions), headless UI tests, safe candidate-build launch, and PR formatting.
4. **Implement, Verify & Compile**: Agent edits code, runs `cargo fmt --check`, `cargo clippy --all-targets`, `cargo test`, and builds the target binaries (`desktop`, `tmate`, and/or `teammated`).
5. **Safe Trial Run (Never Overwrite Stable Blindly!)**:
   - **Client/UI-only change (`desktop` / `tmate`)**: Launches the candidate `desktop` binary side-by-side (or supervised swap) with a distinct **`Preview Build · self-evolve/<slug>`** banner, connecting safely to the live local `teammated` (when protocol-compatible). Provides one-click **`Revert to Stable`**, **`Adopt Locally`**, or **`Open PR…`**.
   - **Protocol or `teammated` change**: Launches an **isolated sandbox `teammated`** (dedicated IPC pipe/socket, temporary SQLite snapshot copy, isolated test port) paired with the candidate `desktop` client so an experimental daemon build can never corrupt live SQLite state or drop active remote agents. Once verified, you can optionally promote via `teammate-supervisor`'s rollback-protected online upgrade.
   - **Crash Feedback Loop**: If a candidate build panics on startup or fails health check, the launcher immediately restores the stable build and feeds the captured panic/stderr back into the Self-Evolve agent session for automated diagnosis and fix.
6. **Review Diff & Open GitHub PR**: Inspect the native Diff and test report inside Teammate, approve **`Open PR…`** (signed/submitted via forwarded SSH Agent + `gh` credentials), and track CI/Review immediately in the **Pull Requests** panel under `teammate`. Agents never auto-push or auto-merge without explicit confirmation.

## 14. Rust Workspace Layout

Single Cargo workspace managing all daemons, shared client library, CLI, desktop app, and in-repo self-improvement assets (created progressively after Stage 1 design approval):

```text
teammate/
  Cargo.toml                     # Root Cargo workspace (apps/* + crates/*)
  AGENTS.md                      # Architecture boundaries, conventions, protocol & UI rules (used by Self-Evolve)
  .agents/
    skills/
      self-evolve/               # Built-in self-improvement skills (architecture, gpui-kit, safe trial, PR)
  apps/
    desktop/                     # GPUI + gpui-kit desktop app (depends on teammate-client + ui)
    tmate/                       # Standalone CLI `tmate` (reuses teammate-client + `events --json` + `evolve`)
    teammated/                   # Persistent daemon `teammated` (local IPC + Mesh + sync + PR + automation)
    runner/                      # `teammate-runner` (minimal session host: PTY/Login Shell/Agent/DevContainer)
    supervisor/                  # Lightweight upgrade & trial launcher (atomic swap, sandbox, auto-rollback)
  crates/
    protocol/                    # Versioned DTOs: Client<->teammated, Mesh, teammated<->runner
    domain/                      # Pure domain models (Node, Workspace, TaskFolder, Session, PR, BotRule, Cred)
    teammate-client/             # [Shared Control Crate] Local IPC, auto-spawn teammated, RPC, streams, cred bridge
    ssh-bootstrap/               # Read-only ~/.ssh/config parser, SSH OS/arch probe, GitHub Releases installer & fallback
    i18n/                        # Lightweight localization catalog & trait (`Locale::En` default, `Locale::ZhCn`)
    mesh-transport/              # Pluggable transport (QUIC/TCP + mTLS, SSH tunnel fallback, Tailscale backend hook)
    mesh-sync/                   # Gossip membership, causal event log replication, anti-entropy, write routing
    workspace-sync/              # Multi-repo Task Folders, server-local Path Aliases & Venvs, on-demand Handoff/Verify (+ opt-in checkpoints)
    memory/                      # (Planned) Two-tier Agent Memory: built-in Handoff/SQLite FTS5 + optional Hindsight MCP provider
    credentials/                 # Dynamic SSH/gh toggle bridge, Custom Secret Vault, domain-allowlist proxy, redaction
    devcontainer/                # Docker/Podman detection, .devcontainer parsing, RO/RW mounts, container lifecycle
    forge/                       # GitHub PR adapter (`gh` credential forwarding + ETag dedup polling; GitLab/Gitea hook)
    automation/                  # Bot rules, Precheck, linear multi-host Workflows, dedup leases, extension traits
    self-evolve/                 # Self-improvement orchestrator (clone/worktree, skill bootstrap, sandbox trial, PR handoff)
    storage/                     # SQLite transactions, Expand-Contract migrations, WAL checkpoint & backup
    server-core/                 # Scheduling, approvals, on-demand terminal relay, online upgrade coordinator
    runner-core/                 # PTY/ConPTY, Login Shell, bounded ring buffer, re-attach protocol
    agent-adapters/              # `copilot-cli` & `opencode` adapters (structured/ACP + PTY fallback)
    ui/                          # `gpui-kit` dark IDE theme, Dock workbench, native previews, all feature views
  docs/                          # Protocol specs, UI design spec & prototype, ADRs, deployment & upgrade guides
```

Dependency discipline:
- `apps/desktop` and `apps/tmate` communicate with `teammated` strictly through `crates/teammate-client`; neither may depend on `server-core`, `storage`, or `mesh-sync`.
- `crates/ui` depends only on `gpui-kit`, `teammate-client`, `i18n`, `domain`, and view models.
- `apps/runner` keeps a minimal dependency graph with zero SQLite, Mesh, or GUI libraries.

## 15. Phases & Acceptance Criteria

| Phase | Deliverables | Exit Gate |
| --- | --- | --- |
| **0 — Alignment** | This plan (v8) | Architecture, naming, scope, and safety boundaries agreed |
| **1 — UI Design** | English-first dark VS Code/Zed design spec (`gpui-kit-design-guides`) + interactive prototype with `~/.ssh/config` discovery, GitHub Releases bootstrap + fallback, causal New Session flow, Path Aliases, PRs, Bots, Credentials, and Self-Evolve | **Approved — Stage 2/3 implementation active** |
| **2 — Technical PoC & Core Workspace** | Rust Cargo workspace, `teammated` + `teammate-runner` + `teammate-supervisor` + `tmate` + `teammate-client`, read-only `~/.ssh/config` discovery, live capability probing, persistent PTY Login Shell surviving `teammated` restart, SQLite causal store, GPUI Kit desktop shell | Local daemon auto-spawns; `tmate` & Desktop share `teammate-client`; runner survives `teammated` restart |
| **3 — Multi-Machine Mesh, Agents, Memory, Previews & Switching** | Peer-to-peer mTLS Mesh & anti-entropy sync, GitHub Releases bootstrap + manual fallback, `copilot-cli` & `opencode` adapters, Dev Container isolation, two-zone Credentials forwarding, Multi-Repo Workspaces + Path Aliases + on-demand Handoff/Remote Verify, **Layer 1 Handoff/SQLite FTS5 memory**, Repo-grouped PR panel | Multi-server state converges; agents & containers isolated; fast server switching restores code patches + handoff context cleanly |
| **4 — Bots, Optional Hindsight Memory, Zero-Loss Upgrades & Self-Evolve** | Declarative Bots + `Precheck` + multi-host Workflows + `tmate events --json`, **Layer 2 `MemoryProvider` plugin with optional Hindsight MCP/HTTP integration (per-workspace `bank_id`, `sync_retain`/`recall`)**, rolling zero-loss online `teammated` upgrades with rollback, in-app Self-Evolve (`Improve Teammate…`) with Preview/Sandbox trial & PR handoff | Deduplicated Bots across Mesh; optional Hindsight memory bridges cross-server knowledge; zero-loss upgrade verified; Self-Evolve safely trials & rolls back on crash |
| **5 — Ecosystem Extensions** | Userspace Tailscale (`tsnet`/Headscale) transport, external Webhook/chat Connectors & optional DAG Workflow engine, optional E2EE client-to-client secret sync, additional agents & forges (GitLab/Gitea), additional platforms | Prioritized from real dogfooding feedback |

### Core Acceptance Criteria

1. **Auto-spawn, `~/.ssh/config` discovery, GitHub Releases bootstrap & Mesh visibility**: Opening Desktop auto-spawns local `teammated` and lists hosts read-only from `~/.ssh/config` plus custom servers in `servers.toml`; `tmate status` shows identical state via `teammate-client`. Bootstrapping a new Linux/Windows server fetches verified binaries from GitHub Releases and joins the Mesh automatically (propagating to all servers/clients); when GitHub download is blocked, clear copyable manual install/SCP instructions are shown.
2. **Causal session creation & live capability probing**: Selecting a server shows only real folders/workspaces and real probed CLIs/engines on that host; uninstalled agents are disabled with a transparent `Open Login Shell` path (never auto-installed silently).
3. **Parallel multi-repo workspaces, native previews & Dev Container isolation**: Run multiple isolated Task Folders in parallel inside a non-Git multi-repo Workspace (Login Shell + `opencode` + Dev Container `copilot-cli`) with zero cross-talk; inspect multi-repo Diffs, Markdown docs, and HTML reports natively without Chromium/WebView; verify containers see only `rw` Task Folder, `ro` `/tm/<alias>` mounts, and proxy sockets—never host keys.
4. **Portable server-local aliases, fast server switching & Two-Tier Agent Memory**: Scripts referencing `./.tm/models/...` or `$TM_MODELS/...` work unchanged after switching from `gpu-01` to `gpu-02` despite different physical paths; on-demand **Remote Verify** and **Workspace Handoff** automatically restore member repos + uncommitted patches + scrubbed Layer 1 `HANDOFF.md` context on `gpu-02` and mark `gpu-01`'s old folder Read-Only Archive; background auto-checkpointing remains OFF by default until opted in; when optional Hindsight integration is enabled, agents on any server automatically share the Workspace's `bank_id` via MCP (`recall`/`sync_retain`).
5. **Two-zone Credentials forwarding**: Toggle Dynamic credentials (`SSH Agent`, `gh`) On/Off with zero content exposure; Add/Edit/Delete Custom credentials (`HF_TOKEN`, `JIRA_TOKEN`, `WIKI_TOKEN`) on Machine A and verify remote servers/containers on Machine B use them transparently with zero plaintext persisted on servers; offline providers cleanly pause in `waiting_credential`.
6. **Repo-grouped GitHub PR panel**: Agent PRs across multiple repos appear grouped by Repo with parent Workspace badges, CI/Review/conflict status, single-node ETag deduplicated polling via online `gh` credentials, and one-click session jump or `Fix CI…` dispatch.
7. **Bots, Workflows & deduplication**: Verify a multi-host rule (`pr.ci_failed` → `Precheck` → Dev Container fix → `Remote Verify` on GPU → Needs You approval gate) fires strictly once across 3+ online servers, honors cooldown/retry caps, and emits events consumable via `tmate events --json`.
8. **Zero-loss online `teammated` upgrade**: Upgrade `teammated` while native Login Shells, agents, and Dev Containers stream output with all clients closed; reconnect clients and verify zero process kills, zero lost output, and automatic rollback on a fault-injected bad binary.
9. **In-app Self-Evolve loop**: Trigger **`Improve Teammate…`** from inside the window; verify isolated worktree creation, `AGENTS.md` + `.agents/skills/self-evolve/` loading, clean compile, safe Preview/Sandbox trial with instant rollback on crash, and GitHub PR creation showing up in the PR panel.
10. **Windows & Linux verification**: Full launch, CJK input, local IPC, detached `teammated`, ConPTY/PTY runners, and online upgrade verified on Windows 10/11 and Linux (Wayland & X11).

## 16. Stage 1 Design Review & Implementation Progress

Stage 1 design artifacts have been approved and Stage 2/3 Rust implementation is underway:

- **UI Design Specification**: [docs/design/UI_DESIGN_SPEC.md](docs/design/UI_DESIGN_SPEC.md)
- **Interactive High-Fidelity Prototype**: [docs/design/prototype.html](docs/design/prototype.html)
- **Engineering & Self-Evolve Rules**: [AGENTS.md](AGENTS.md) and [.agents/skills/self-evolve/SKILL.md](.agents/skills/self-evolve/SKILL.md)

## 17. TODO — Logical `NodeId` Addressing, Multi-Transport & Multi-Hop Routing

Currently, Mesh peers communicate by dialing each target node's single advertised `mesh_addr` directly. When two isolated LANs are bridged through two public/reachable gateway nodes, Gossip propagates internal node metadata across both networks (so internal nodes are visible), but live PTY/RPC calls to a peer behind the remote NAT/LAN cannot connect directly.

### Target Architecture

Decouple **logical identity (`NodeId`)** from **physical transport paths** inside `crates/mesh-transport` + `crates/mesh-sync`, with automatic path selection ordered by latency and reachability:

1. **Direct P2P / LAN** (fastest): direct LAN IP or NAT-traversed P2P connection.
2. **Private Overlay / VPN**: Tailscale, ZeroTier, WireGuard, or corporate private mesh IPs advertised as candidate endpoints.
3. **Multi-Hop Node Relay (Bridge Fallback)**: forward encrypted `MeshFrame` traffic through one or more mutually reachable intermediate Mesh nodes when no direct/overlay path exists.

### Phased Implementation Plan

- **Phase A — Multi-Hop Bridge Relay (Immediate Cross-LAN Unblock)**:
  - Add a `MeshFrame::RelayForward { target_node_id, origin_node_id, ttl, payload }` envelope (preserving `N` / `N-1` wire compatibility with `#[serde(default)]`).
  - Maintain a lightweight distance-vector / learned-next-hop routing table per `teammated` (`target_node_id -> (next_hop_node_id, hop_count, rtt_ms)`), updated from Gossip peer announcements and heartbeat probes.
  - Keep end-to-end authentication/identity verification pinned to `NodeId` certificates so intermediate relay nodes cannot spoof peer identity.
- **Phase B — Multi-Candidate Endpoints & Route Optimization**:
  - Allow each `ServerRecord` to advertise multiple typed candidate endpoints (`lan`, `overlay`, `public`, `relay`) rather than a single `mesh_addr`.
  - Race/probe candidate paths asynchronously, cache active best route by RTT + stability (hysteresis to avoid route flapping), and transparently fail over when a link drops.
- **Phase C — Optional NAT Traversal (P2P Hole Punching)**:
  - Evaluate embedding an existing Rust P2P transport (e.g. `iroh`) behind the `crates/mesh-transport` trait for zero-config public NAT traversal without hand-rolling ICE/STUN/TURN.