# AGENTS.md — Teammate Engineering & Self-Evolve Guide

This repository contains **Teammate**, a lightweight, low-memory, native Rust multi-machine coding-agent workbench for Windows and Linux.

## 1. Architecture & Strict Dependency Boundaries

- **Single Cargo Workspace**: all daemons, binaries, shared libraries, and UI live under `apps/*` and `crates/*`.
- **Shared Client Control Crate (`crates/teammate-client`)**:
  - `apps/desktop` and `apps/tmate` MUST communicate with the local `teammated` exclusively through `crates/teammate-client`.
  - Neither `apps/desktop`, `crates/ui`, nor `apps/tmate` may depend on `teammate-server-core`, `teammate-storage`, or `teammate-mesh-sync`.
- **Minimal Session Host (`apps/runner` / `crates/runner-core`)**:
  - `teammate-runner` directly holds PTY/ConPTY, Login Shells, agent subprocesses, and Dev Container `exec` sessions so `teammated` can upgrade online with zero disruption.
  - `apps/runner` MUST NOT depend on SQLite, Mesh networking, or GUI crates.
- **No Electron / Chromium / WebView**:
  - All previews (Diff, Code, Markdown, static HTML reports) render natively via `gpui-kit`. Never add Electron, CEF, or WebView dependencies.
- **No FUSE / VFS (`tm://`)**:
  - Model weights and Python venvs live strictly on each server's own local disk and are never synced. Use **Server-Local Path Aliases** (`.tm/<alias>` symlinks / Windows NTFS Junctions, `$TM_<ALIAS>`, container `/tm/<alias>:ro`) and **Server-Local Venvs**.
- **Read-Only `~/.ssh/config`**:
  - `crates/ssh-bootstrap` MUST NEVER modify `~/.ssh/config`. Manually added servers are saved exclusively in Teammate's own `servers.toml`.
- **Two-Zone Credentials**:
  - Dynamic/External credentials (`Local SSH Agent`, `GitHub CLI (gh)`) expose **On/Off toggle & confirmation policy ONLY** — never read, display, edit, or persist key/token material.
  - Custom credentials (`HF_TOKEN`, `JIRA_TOKEN`, etc.) support full Add/Edit/Delete on trusted clients and never write plaintext secrets to remote servers or Dev Containers.
- **Background Auto-Checkpointing OFF by Default**:
  - Server switching (`Handoff` and `Remote Verify`) is on-demand by default. Any periodic background checkpointing must stay opt-in and OFF by default.

## 2. Protocol & Migration Discipline

- Wire protocols in `crates/protocol` MUST preserve `N` / `N-1` rolling compatibility:
  - Always use `#[serde(default)]` on newly added fields.
  - Never rename or remove an existing wire variant without a deprecation window.
- SQLite schema changes in `crates/storage` MUST use Expand-Contract migrations and never destructively drop columns needed by `N-1`.

## 3. UI & Localization Rules (`gpui-kit-design-guides`)

- **Dark-first semantic tokens**: Always read colors, borders, and radii from `cx.theme()` (`ActiveTheme`). Do not hardcode raw hex/RGB literals in feature views.
- **English-first with i18n**: Default language is English (`Locale::En`). Every user-facing string MUST be added to `crates/i18n` with both `en` and `zh-CN` entries.
- **Desktop ergonomics**: Arrow cursor on native controls; hand + underline only on external HTTP(S) links; no hover-only essential actions; single session list ownership in the left sidebar (no duplicate top session tab strip).

## 4. Verification Commands

Headless server / CI (no GUI dev headers required):

```bash
cargo fmt --all -- --check
cargo test --workspace --exclude teammate-ui --exclude teammate-desktop
cargo clippy --workspace --exclude teammate-ui --exclude teammate-desktop --all-targets
```

Full desktop build (Windows MSVC or Linux with `libfontconfig-dev libwayland-dev libxkbcommon-x11-dev libx11-xcb-dev libssl-dev libzstd-dev libvulkan1`):

```bash
cargo check --workspace --all-targets
cargo test --workspace
```

## 5. Self-Evolve Safety Rules

- Always work in an isolated worktree on branch `self-evolve/<slug>`.
- UI-only changes (`crates/ui`, `apps/desktop`, `crates/i18n`, `apps/tmate`) trial via a Preview Build binary connecting to the live local `teammated` when protocol-compatible.
- Protocol / `teammated` / `storage` changes MUST trial inside an isolated `--sandbox` `teammated` instance (dedicated IPC socket & temporary SQLite copy) before promotion.
- Never auto-push or auto-merge PRs without explicit user confirmation.
