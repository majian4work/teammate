# Teammate

A lightweight native desktop workbench for running terminals and coding agents across all your machines — Linux, macOS,
and Windows — from one window.

- **One window, every machine**: open Workspaces on local and remote Servers side by side; sessions keep running when the
  app closes or Teammate upgrades.
- **Built for coding agents**: run agents in Panes, get a single **Needs You** inbox for approvals, and let agents hand off
  or verify work on other Servers.
- **Teams**: group Panes across Servers and `@mention` them from one chat.
- **Native and light**: no Electron or web view; low memory, fast startup.
- **No cloud in the middle**: your machines connect directly to each other; models and virtual environments stay on each
  machine's own disk.

## Install

Each [GitHub Release](https://github.com/majian4work/teammate/releases/latest) ships a **Desktop** bundle (app + local
service) and a **Server** bundle (headless, for remote machines).

**Linux & macOS** (Linux `x86_64`/`aarch64`, macOS Apple Silicon):

```bash
# Desktop
curl -fsSL https://raw.githubusercontent.com/majian4work/teammate/main/scripts/install.sh | bash
# Server only (remote machines)
curl -fsSL https://raw.githubusercontent.com/majian4work/teammate/main/scripts/install.sh | bash -s -- --server
```

Debian/Ubuntu `.deb` packages are also on the Releases page.

**Windows** (`x86_64`, PowerShell) — or use the `.msi` installer from Releases:

```powershell
# Desktop
irm https://raw.githubusercontent.com/majian4work/teammate/main/scripts/install.ps1 | iex
# Server only
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/majian4work/teammate/main/scripts/install.ps1))) -Server
```

## Getting Started

1. Launch **Teammate**. Your local machine appears as a Server automatically.
2. Add a remote machine: **Servers → Add server**. Hosts from `~/.ssh/config` are listed for you, and Teammate can install
   the Server bundle remotely.
3. Open a Workspace on any Server, then start a shell or a coding agent in it.

See the **[User Guide](docs/USER_GUIDE.md)** for everything else.

## Concepts

```text
Server               a machine running Teammate
 └─ Workspace (w1)   a project folder on that Server
     └─ Tab (t1)     a view inside the Workspace
         └─ Pane (p1) a terminal or agent process
Team                 a group of Panes across Servers you can @mention together
```

Every item has a short address, shown in the app and usable from the `tmate` CLI and by agents:

| Address | Refers to |
| --- | --- |
| `devbox` | the Server `devbox` |
| `devbox/w1` | Workspace 1 on `devbox` |
| `devbox/w1/t2` | Tab 2 in that Workspace |
| `devbox/w1/t2/p1` | Pane 1 in that Tab |

## Build from Source

Requires Rust 1.100+ (edition 2024).

```bash
# Service + CLI (no GUI dependencies)
cargo build -p tmated -p tmate-runner -p tmate-supervisor -p tmate

# Desktop app
cargo run --release -p tmate-desktop
```

- **Windows**: install Visual Studio Build Tools (*Desktop development with C++*) and CMake.
- **Linux**: `sudo apt install -y gcc g++ clang libfontconfig-dev libwayland-dev libxkbcommon-x11-dev libx11-xcb-dev libssl-dev libzstd-dev libvulkan1`

Contributing? Start with [AGENTS.md](AGENTS.md) for architecture, conventions, and test commands.
