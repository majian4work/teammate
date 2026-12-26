# Teammate

Lightweight, fast, low-memory personal multi-machine coding-agent workbench for Linux, macOS, and Windows — built in a single native Rust workspace (`GPUI` + `gpui-kit`, persistent `tmated` daemon, detached `tmate-runner` PTY hosts, peer-to-peer Mesh, and shared `tmate-client` crate).

## Core Concepts & Addressing

Teammate organizes all multi-machine work into a single, predictable hierarchy:

```text
Server (server_id)
 └─ Workspace (w1, w2, …)         — a project directory on that server, unique per (server_id, root_path)
     └─ Tab (t1, t2, …)           — an interactive view inside the workspace
         └─ Pane (p1, p2, …)      — a live PTY / Login Shell / Agent process (tmate-runner)

Team                              — links Panes across local/remote Servers for Team Chat, Sync & Handoff
```

### Hierarchical Addressing (`server_id/wx/ty/pz`)

Every level has a short, stable, human- and agent-readable address displayed directly in the UI and accepted by `tmate` and cross-machine agent tools:

| Address | Meaning |
| --- | --- |
| `jf-aifw2` | The entire server `jf-aifw2` |
| `jf-aifw2/w1` | Workspace #1 on `jf-aifw2` |
| `jf-aifw2/w1/t2` | Tab #2 in Workspace #1 (omitting `/pz` addresses the whole Tab) |
| `jf-aifw2/w1/t2/p1` | Pane #1 inside Tab #2 |

- **Smallest-free 1-based numbering**: `w1`, `t1`, `p1` allocate the smallest unused 1-based index among currently active (`Running`/`Starting`) workspaces, tabs, or panes so addresses stay compact (typically single-digit). Closed slots are automatically reclaimed; internal audit and cross-machine references continue to anchor on immutable `ws-*` / `sess-*` IDs.
- **Unambiguous separator**: `server_id` never contains `/`, so `/` is always the hierarchy delimiter.
- **Team for Collaboration & Sync**: Cross-server **Teams** (`Agent Team` / `Shell Team`) unify multi-agent `@mention` chat and cross-machine Sync (`Handoff`, `Remote Verify`, and opt-in `Auto-Checkpoint`). `Switch Server` acts as a fast-path: first switch creates a 2-member Team; subsequent switches append the new server's pane to that Team.

## Install

Each GitHub Release ships two bundle types per platform (plus SHA-256 checksums in `SHA256SUMS.txt`):

- **Full Desktop Bundle (`tmate-desktop-*`, `.deb`, `.msi`)**: `tmate-desktop` + `tmated` + `tmate-runner` + `tmate-supervisor` + `tmate`.
- **Headless Server Bundle (`tmate-server-*`)**: `tmated` + `tmate-runner` + `tmate-supervisor` + `tmate` (no GUI — also used by Desktop's built-in **Setup Server** auto-installer).

### Linux & macOS (One-Line Install)

**Full Desktop + Local Daemon** (Linux `x86_64`/`aarch64`, macOS Apple Silicon):

```bash
curl -fsSL https://raw.githubusercontent.com/majian4work/teammate/main/scripts/install.sh | bash
```

**Headless Server only** (for remote Linux/macOS machines):

```bash
curl -fsSL https://raw.githubusercontent.com/majian4work/teammate/main/scripts/install.sh | bash -s -- --server
```

**Debian / Ubuntu `.deb` package** (from [GitHub Releases](https://github.com/majian4work/teammate/releases/latest)):

```bash
# x86_64 (replace x86_64 with aarch64 on ARM64)
curl -fLO https://github.com/majian4work/teammate/releases/latest/download/tmate-desktop-latest-linux-x86_64.deb
sudo apt install ./tmate-desktop-latest-linux-x86_64.deb
```

### Windows (x86_64)

**Full Desktop + Local Daemon** (PowerShell):

```powershell
irm https://raw.githubusercontent.com/majian4work/teammate/main/scripts/install.ps1 | iex
```

**Headless Server only** (PowerShell):

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/majian4work/teammate/main/scripts/install.ps1))) -Server
```

Or download and run the per-user **`.msi` installer** (`tmate-desktop-latest-windows-x86_64.msi`) directly from [GitHub Releases](https://github.com/majian4work/teammate/releases/latest).

## Workspace Structure

- **`apps/desktop`** (`tmate-desktop`) — Native dark-first GPUI + `gpui-kit` desktop app (zero Electron/Chromium/WebView).
- **`apps/cli`** (`tmate`) — Standalone CLI sharing `crates/client` with the desktop app.
- **`apps/daemon`** (`tmated`) — Persistent local daemon & peer-to-peer Mesh node (auto-spawned detached by clients).
- **`apps/runner`** (`tmate-runner`) — Minimal detached PTY/ConPTY session host surviving online `tmated` upgrades.
- **`apps/supervisor`** (`tmate-supervisor`) — Versioned directory switcher, SHA-256 verifier, rollback-protected online upgrade & Self-Evolve trial launcher.
- **`crates/*`** — Shared libraries (`domain`, `protocol`, `i18n`, `storage`, `memory`, `ssh-bootstrap`, `workspace-sync`, `credentials`, `devcontainer`, `mesh-transport`, `mesh-sync`, `forge`, `automation`, `self-evolve`, `agent-adapters`, `client`).
- **`AGENTS.md` & `.agents/skills/self-evolve/`** — Architecture guardrails and built-in Self-Evolve instructions.
- **`docs/design/`** — Master architecture plan (`PROJECT_PLAN.md`), Teams & Team Chat design (`TEAMS_CHAT_DESIGN.md`), UI design spec (`UI_DESIGN_SPEC.md`), and interactive HTML prototype.

## Quick Start (Build from Source)

Requires **Rust 1.100+** (edition 2024).

### Build & Test Core Daemon + CLI (Linux / macOS / Windows, No GUI Headers Needed)

```bash
cargo test --workspace --exclude tmate-desktop
cargo build -p tmated -p tmate-runner -p tmate-supervisor -p tmate
./target/debug/tmate status
./target/debug/tmate servers ls
./target/debug/tmate servers probe
```

### Build Full Desktop App (`tmate-desktop`)

- **Windows 10/11 (native GPU rendering, zero X11 forwarding)**: Install Visual Studio Build Tools (*Desktop development with C++*, MSVC toolchain + Windows SDK) and CMake, then run:
  ```powershell
  cargo run --release -p tmate-desktop
  ```
  Then pair with any Linux server over the Peer-to-Peer Mesh (`tmate token` on Linux, `tmate join <addr> --token <token>` on Windows).
- **Linux (Ubuntu/Debian Wayland or X11)**: Install GPUI system dev packages (no WebKitGTK needed):
  ```bash
  sudo apt update && sudo apt install -y \
    gcc g++ clang libfontconfig-dev libwayland-dev \
    libxkbcommon-x11-dev libx11-xcb-dev libssl-dev libzstd-dev libvulkan1
  cargo run --release -p tmate-desktop
  ```
- **macOS (Apple Silicon)**:
  ```bash
  cargo run --release -p tmate-desktop
  ```

### CI & Cross-Platform GitHub Releases

- `.github/workflows/ci.yml` runs formatting, Clippy (`-D warnings`), full workspace tests (Linux headless, Linux desktop, Windows MSVC), and verifies zero WebView/Chromium dependencies.
- `.github/workflows/release.yml` builds signed-checksum (`SHA256SUMS.txt`) Server & Desktop bundles (`.tar.gz`, `.zip`, `.deb`, `.msi`, plus `install.sh` / `install.ps1`) for Linux (`x86_64`, `aarch64`), macOS (`aarch64`), and Windows (`x86_64`) on every `v*` tag, directly powering the in-app **Setup Server** auto-installer.
