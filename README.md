# Teammate

Lightweight, fast, low-memory personal multi-machine coding-agent workbench for Windows and Linux — built in a single native Rust workspace (`GPUI` + `gpui-kit`, persistent `teammated` daemon, detached `teammate-runner` PTY hosts, peer-to-peer Mesh, and shared `teammate-client` crate).

## Workspace Structure

- **`apps/desktop`** — Native dark-first GPUI + `gpui-kit` desktop app (zero Electron/Chromium/WebView).
- **`apps/tmate`** — Standalone CLI sharing `crates/teammate-client` with the desktop app.
- **`apps/teammated`** — Persistent local daemon & peer-to-peer Mesh node (auto-spawned detached by clients).
- **`apps/runner`** — Minimal detached `teammate-runner` PTY/ConPTY session host surviving online `teammated` upgrades.
- **`apps/supervisor`** — Versioned directory switcher, SHA-256 verifier, rollback-protected online upgrade & Self-Evolve trial launcher.
- **`crates/*`** — Core libraries (`domain`, `protocol`, `i18n`, `storage`, `ssh-bootstrap`, `workspace-sync`, `credentials`, `devcontainer`, `mesh-transport`, `mesh-sync`, `forge`, `automation`, `self-evolve`, `runner-core`, `agent-adapters`, `server-core`, `teammate-client`, `ui`).
- **`AGENTS.md` & `.agents/skills/self-evolve/`** — Architecture guardrails and built-in Self-Evolve instructions.
- **`PROJECT_PLAN.md` & `docs/design/`** — Master architecture plan, UI design spec, and interactive HTML prototype.

## Quick Start

Requires **Rust 1.100+** (edition 2024).

### Build & Test Core Daemon + CLI (Linux / Windows, No GUI Headers Needed)

```bash
cargo test --workspace --exclude teammate-ui --exclude teammate-desktop
cargo build -p teammated -p teammate-runner -p teammate-supervisor -p tmate
./target/debug/tmate status
./target/debug/tmate servers ls
./target/debug/tmate servers probe
```

### Build Full Desktop App (`teammate-desktop`)

- **Windows 10/11**: Install Visual Studio Build Tools (*Desktop development with C++*, MSVC toolchain + Windows SDK) and CMake, then run:
  ```powershell
  cargo run -p teammate-desktop
  ```
- **Linux (Ubuntu/Debian Wayland or X11)**: Install GPUI system dev packages (no WebKitGTK needed):
  ```bash
  sudo apt update && sudo apt install -y \
    gcc g++ clang libfontconfig-dev libwayland-dev \
    libxkbcommon-x11-dev libx11-xcb-dev libssl-dev libzstd-dev libvulkan1
  cargo run -p teammate-desktop
  ```
