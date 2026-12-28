# Teammate — Architecture & System Design

Status: **Implemented Core Architecture** (pending enhancements and future roadmap items live under [`docs/design/todo/`](todo/)).

---

## 1. Vision & Core Principles

Teammate is a **lightweight, low-memory, 100% native Rust** multi-machine coding-agent workbench for Windows and Linux:

- **Zero Electron / Chromium / WebView**: Desktop UI built on standalone [GPUI](https://github.com/zed-industries/gpui) + [GPUI Kit](https://github.com/longbridge/gpui-kit) GPU rendering, with a first-class native terminal emulator (`apps/desktop/src/term/`) and native Diff / Code / Markdown / HTML previews.
- **Auto-Spawned Daemon + Peer-to-Peer mTLS Mesh**: `apps/desktop` (`tmate-desktop`) and `apps/cli` (`tmate`) share `crates/client` (`tmate-client`) to talk strictly to the local auto-spawned `tmated` (`apps/daemon`). All `tmated` nodes form a peer-to-peer mTLS Mesh with gossip membership and causal SQLite replication.
- **Detached Session Host for Zero-Loss Online Upgrades**: `tmate-runner` (`apps/runner`) directly holds PTY/ConPTY, Login Shells, coding agents (`copilot`, `claude`, `codex`, `opencode`, `gemini`), and Dev Container `exec` sessions so `tmated` upgrades itself in-place without interrupting live sessions.
- **No FUSE / VFS**: Model weights and Python venvs stay strictly on each server's local disk, exposed portably via **Server-Local Path Aliases** (`.tm/<alias>` symlinks/Junctions, `$TM_<ALIAS>`, container `/tm/<alias>:ro`) and **Server-Local Venvs**.
- **Read-Only `~/.ssh/config`**: `crates/ssh-bootstrap` discovers SSH hosts read-only; manually added servers are stored exclusively in Teammate's own `servers.toml`.
- **English-First with i18n**: Default locale is `Locale::En`, with full `Locale::ZhCn` catalog in `crates/i18n`.

---

## 2. Domain Model & Addressing

### Unified Hierarchy (`Server -> Workspace -> Tab -> Pane` + `Team`)

- **Server (`server_id` / `node_id`)**: A machine running `tmated` (`local` alias resolves to the connected daemon's `node_id`). Supports user-editable custom display names synced across the Mesh without touching `~/.ssh/config`.
- **Workspace (`w1`, `w2`, …)**: A real directory on a Server, uniquely keyed by `(server_id, normalized root_path)`. Supports plain non-Git parent folders containing multiple cloned Git repos + loose root files (`AGENTS.md`), and optional isolated **Task Folders** (aligned Git worktrees).
- **Tab (`t1`, `t2`, …)**: An interactive view inside a Workspace.
- **Pane (`p1`, `p2`, …)**: A single detached `tmate-runner` PTY / Login Shell / Agent process inside a Tab.
- **Team**: A first-class, daemon-managed, Mesh-synced group linking 1+ Workspaces across local/remote Servers (1:N membership). Drives both **Team Chat** (`@mention` fan-out dispatch) and cross-machine **Handoff / Remote Verify** replica tracking (see [TEAMS_CHAT_DESIGN.md](TEAMS_CHAT_DESIGN.md)).
- **Hierarchical Address (`server_id/wx/ty/pz`)**: Prefix-addressable coordinates with 1-based smallest-free numbering surfaced in UI, `tmate` CLI, and cross-machine agent workflows.

---

## 3. Core Subsystems (Implemented)

### 3.1 Server Discovery & GitHub Releases Bootstrap (`crates/ssh-bootstrap`)
- Read-only `~/.ssh/config` parsing (skipping wildcards) + custom `servers.toml`.
- Three server states: **This device (Local)**, **Discovered / Not Initialized**, and **Online (Mesh Connected)**.
- One-click **Setup / Connect…** probes OS/arch over SSH, downloads SHA-256 verified server bundles (`tmated`, `tmate-runner`, `tmate`) from GitHub Releases (or pushes local matching binaries), starts `tmated`, and joins the Mesh—falling back to copyable manual/SCP commands on air-gapped hosts.

### 3.2 Peer-to-Peer Mesh & Storage (`crates/mesh-transport`, `crates/mesh-sync`, `crates/storage`, `crates/protocol`)
- Mutual TLS (`rustls` + node identity certificates) with persistent stream pooling.
- Gossip peer discovery, causal event log + version-vector anti-entropy sync, and on-demand Mesh relay for remote PTY I/O, workspace inspection, and file/diff reads.
- Bundled SQLite with Expand-Contract migrations, WAL checkpointing, and pre-upgrade backup.
- `N` / `N-1` rolling wire compatibility (`#[serde(default)]` on all additive fields).

### 3.3 Runtimes, Agents & Dev Containers (`apps/runner`, `crates/agent-adapters`, `crates/devcontainer`)
- Detached `tmate-runner` per session with bounded monotonic ring buffer and VT snapshot (`alacritty_terminal`) for seamless reattach.
- Live capability probing (never auto-installs third-party CLIs silently): `Login Shell`, `copilot-cli`, `opencode`, `claude`, `codex`, `gemini`, and Docker/Podman `Dev Container` isolation (mounting only `rw` workspace/task folder and `ro` `/tm/<alias>`, never host `~/.ssh`).

### 3.4 Multi-Repo Workspaces, Server Switching & Two-Tier Memory (`crates/workspace-sync`, `crates/memory`)
- **On-Demand Handoff & Remote Verify**: Transfers structured deltas (member Git repo state + uncommitted patches + loose root files, skipping weights/venvs/build dirs) to another server and attaches that server's local `.tm/<alias>` & venv. Background auto-checkpointing stays **OFF by default** (opt-in per Team/Workspace).
- **Layer 1 Memory (Built-in)**: SQLite FTS5 local memory + scrubbed `HANDOFF.md` dossiers carried across server switches.
- **Layer 2 Memory (Optional Plugin)**: `MemoryProvider` trait with optional [Hindsight](https://github.com/hindsightai/hindsight) MCP/HTTP integration mapped per workspace `bank_id`.

### 3.5 Environment & Dynamic Credentials (`crates/credentials`)
- **Dynamic / External Credentials** (`Local SSH Agent`, `GitHub CLI (gh)`): **On/Off toggle ONLY** (dimmed when not detected locally)—never reads, displays, edits, or persists secret material.
- **Environment (`.env`)**: Global + per-server `.env` variable configuration with live Login Shell refresh and secret redaction for memory/handoff capture.

### 3.6 GitHub PRs, Bots & Self-Evolve (`crates/forge`, `crates/automation`, `crates/self-evolve`, `apps/cli`)
- **Pull Requests**: Repo-grouped PR tracking with deterministic single-node poller election via `gh` CLI.
- **Bots & Rules**: Declarative cron/event rules with deterministic `Precheck` gates, single-owner idempotency leases, and `tmate events --json` stream.
- **Self-Evolve**: In-app **Improve Teammate…** workflow creating isolated `self-evolve/<slug>` worktrees, classifying UI-only vs. daemon/protocol diffs, and launching Preview Builds or isolated `--sandbox` `tmated` trials via `tmate evolve trial` / `tmate evolve sandbox-trial`.
- **Online Upgrade (`tmated` self-managed)**: `tmated` owns its own upgrade, restart, and rollback lifecycle — SHA-256 verification, pre-upgrade SQLite WAL backup, in-place replacement preserving `*.prev`, detached self-restart + health check, and automatic rollback on failure.

---

## 4. Rust Workspace Layout

```text
teammate/
  Cargo.toml                  # Single Cargo workspace (apps/* + crates/*)
  AGENTS.md                   # Engineering rules, crate boundaries, verification commands
  .agents/skills/self-evolve/ # In-repo Self-Evolve skill
  apps/
    desktop/                  # `tmate-desktop` — Native GPUI + gpui-kit app & terminal emulator
    cli/                      # `tmate` — Standalone CLI sharing crates/client (incl. `tmate evolve trial` / `sandbox-trial`)
    daemon/                   # `tmated` — Persistent local daemon, P2P Mesh node & self-managed upgrade/restart/rollback
    runner/                   # `tmate-runner` — Minimal detached PTY/ConPTY session host
  crates/
    client/                   # `tmate-client` — Shared local IPC client & auto-spawn for desktop + cli
    domain/                   # Pure domain models (no IO/UI deps)
    protocol/                 # Versioned wire DTOs (Client<->tmated, Mesh, tmated<->runner)
    i18n/                     # English-first (`en`) + Simplified Chinese (`zh-CN`) catalog
    storage/                  # SQLite Expand-Contract store, WAL backup, causal log
    mesh-transport/           # mTLS transport & persistent connection pool
    mesh-sync/                # Gossip membership & causal anti-entropy replication
    ssh-bootstrap/            # Read-only ~/.ssh/config parser, SSH probe & GitHub Releases bootstrap
    workspace-sync/           # Multi-repo scan, Path Aliases, Venvs, Handoff / Remote Verify deltas
    memory/                   # Layer 1 SQLite FTS5 / HANDOFF.md + Layer 2 Hindsight provider
    credentials/              # Dynamic SSH/gh toggles, .env shell refresh proxy, secret redaction
    devcontainer/             # Docker/Podman detection, .devcontainer JSONC parser, RO/RW mounts
    agent-adapters/           # Runtime & coding-agent launch adapters
    forge/                    # GitHub PR tracking & single-poller election
    automation/               # Bot rules, cron matcher, Precheck & dedup leases
    self-evolve/              # Isolated worktree creation, diff classification & trial planning
  docs/design/                # Architecture specs + todo/ backlog
```

### Dependency Discipline
- `apps/desktop` and `apps/cli` communicate with `tmated` exclusively via `crates/client`; neither may depend on `tmated`, `tmate-storage`, or `tmate-mesh-sync`.
- `apps/runner` has zero SQLite, Mesh, or GUI dependencies.

---

## 5. Related Design Docs & Pending Roadmap (`docs/design/todo/`)

### Implemented Specifications
- [UI_DESIGN_SPEC.md](UI_DESIGN_SPEC.md) — Native GPUI desktop shell, dark semantic tokens, terminal emulator, and feature views.
- [TEAMS_CHAT_DESIGN.md](TEAMS_CHAT_DESIGN.md) — Teams domain model, `@mention` routing, PTY dispatch, and Team Chat UI.

### Pending / In-Progress Designs (`docs/design/todo/`)
- [todo/BUILTIN_SKILLS.md](todo/BUILTIN_SKILLS.md) — Embedded built-in Skills (`tmate`, `tmate-team`, `self-evolve`) & session-scoped injection.
- [todo/PROTOCOL_COMPATIBILITY.md](todo/PROTOCOL_COMPATIBILITY.md) — Incompatible peer/runner isolation, user prompt, cleanup view & auto-upgrade.
- [todo/MULTI_HOP_ROUTING.md](todo/MULTI_HOP_ROUTING.md) — Logical `NodeId` multi-transport routing & cross-LAN multi-hop relay.
- [todo/TEAMS_CHAT_FOLLOWUPS.md](todo/TEAMS_CHAT_FOLLOWUPS.md) — Inline `@` autocomplete popover, per-pane FIFO queue + Interrupt & Send, Agent-to-Agent hop guard, full `node_id` canonicalization.
- [todo/SELF_EVOLVE_AND_ECOSYSTEM.md](todo/SELF_EVOLVE_AND_ECOSYSTEM.md) — Self-Evolve crash feedback loop, UI layout persistence/polish, and Phase 5 ecosystem connectors.
