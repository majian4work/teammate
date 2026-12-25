# Teammate UI Design Specification

Stack: [GPUI](https://github.com/zed-industries/gpui) + [GPUI Kit](https://github.com/longbridge/gpui-kit) · Implementation crate: `apps/desktop` (`tmate-desktop`) · Default Locale: **English (`en`)** with runtime `zh-CN` switching (`crates/i18n`).

> Thesis: **Native, quiet, precise, and ruthlessly lightweight.** Built like Zed and Ghostty for running parallel multi-machine coding agents in real GPU terminals without Electron memory overhead.

---

## 1. Visual Tokens & Ergonomics (`gpui-kit-design-guides`)

- **Dark-first semantic tokens**: Feature views must never embed raw hex or `rgb(...)` literals. All surfaces, borders, text, and status colors resolve through `cx.theme()` (`ActiveTheme`), registered via `init_tmate_theme` in `apps/desktop/src/theme.rs`.
- **Single-owner `1px` hairlines**: Flat layered surfaces separated by contrast and crisp `1px` borders; no nested cards inside cards; shadows reserved for floating modals/popovers.
- **Scarce accent & accessible status**: `primary` reserved for default commit actions and focus rings; semantic status (`success`, `warning`, `info`, `danger`) always paired with icon + text.
- **Typography**: Compact `13px` base scale; monospace (`JetBrains Mono` / `Cascadia Mono` / `Fira Code` + OS CJK fallback) with `tabular-nums` for terminals, diffs, paths, addresses (`server_id/wx/ty/pz`), and metrics.
- **Desktop pointer & modal rules**:
  - Default arrow cursor on native controls; hand + underline strictly on external HTTP(S) links.
  - No hover-only essential actions.
  - Every modal has a concise header (title + close button), equal-sized peer action buttons, `Esc` dismissal regardless of focus, and right padding (`pr_3` / `p_4`) on scroll containers so overlay scrollbars never obscure controls.

---

## 2. Desktop Shell Layout

```text
┌────────────────────────────────────────────────────────────────────────────────────────┐
│ Title Bar: Teammate · [Search / Ctrl+K] · [Improve Teammate…] · [EN|中文]              │
├──┬──────────────────┬──────────────────────────────────────────────┬───────────────────┤
│A │ Left Sidebar     │ Center Workbench (flex_1, min_w_0)           │ Right Inspector   │
│c │                  │                                              │ (collapsible)     │
│t │ Teams            │ Primary Canvas:                              │ [Files][Changes]  │
│i │ ▾ payments-v2    │  - Native GPU Terminal Emulator              │ [Env]             │
│v │   ● backend (g1) │    (`apps/desktop/src/term/`)                │                   │
│i │   ● gpu-run (g2) │    running Shell / Copilot / Claude / Codex  │ Clicking a file   │
│t │                  │  - OR Team Chat (`team_chat.rs`)             │ or diff opens the │
│y │ Servers / WS     │    when a Team is selected                   │ side-by-side      │
│  │ ▾ This device    │                                              │ Native Preview    │
│B │   w1/t1/p1       │                                              │ Split             │
│a │ ▾ dvt02          │                                              │                   │
│r │   w1/t1/p1       │                                              │                   │
├──┴──────────────────┴──────────────────────────────────────────────┴───────────────────┤
│ Status Bar: tmated version | Mesh peers | Active server/runtime | Locale               │
└────────────────────────────────────────────────────────────────────────────────────────┘
```

### Core Layout Decisions
1. **Single Session List Ownership**: The Left Sidebar exclusively owns Teams, Workspaces, Tabs, and Panes—never duplicated in a redundant top session tab strip.
2. **Native GPU Terminal as Primary Session Canvas (`apps/desktop/src/term/`)**:
   - Treated as a standalone daily-driver terminal emulator (Ghostty / Alacritty / WezTerm bar).
   - Pixel-exact geometric rendering (`glyphs.rs`) for Powerline, Block/Shade, and Box Drawing glyphs at any font size, full 256/truecolor ANSI palette (`palette.rs`), keyboard/mouse/clipboard/search ergonomics (`keys.rs`, `grid.rs`, `element.rs`).
   - Both Login Shells and interactive CLI agents (`copilot`, `claude`, `codex`, `opencode`, `gemini`) run directly in live `tmate-runner` PTYs.
3. **Team Chat as Multi-Agent Command Center (`apps/desktop/src/team_chat.rs`)**:
   - Selecting a **Team** opens Team Chat: header with clickable member pills + `+ Add Member`, message stream with live **Dispatch Cards** (`Running` / `Done` / `Failed`, ANSI-stripped collapsible output excerpt, and **`Jump to Pane`** button), and multiline composer with `@all` / `@member` quick-mention chips.
4. **Right Inspector & Side-by-Side Native Preview Split**:
   - **`Files`**: Workspace file tree with native code/Markdown preview.
   - **`Changes`**: Multi-repo Git diff viewer grouped by member repository.
   - **`Env`**: Host capabilities, `.tm/<alias>` server-local path aliases, local venvs, and **Remote Verify / Handoff** triggers.

---

## 3. Feature Views (`apps/desktop/src/views.rs` & `modals.rs`)

| Navigation View | Purpose & Key Controls |
| --- | --- |
| **Sessions** *(default)* | Left Sidebar (Teams + Servers/Workspaces/Tabs/Panes), primary GPU Terminal or Team Chat canvas, Right Inspector (`Files` / `Changes` / `Env`), causal **New Session** modal (`Server -> Directory -> Live-Probed Runtime -> Local Aliases/Venv`). |
| **Needs You** | Unified blocking queue across the Mesh: approvals, Bot gates, and attention items with one-click resolve. |
| **Pull Requests** | Repo-grouped GitHub PR list with Workspace badge, CI/Review status, manual sync, and external `GitHub ↗` link. |
| **Bots & Rules** | Declarative scheduled/event Bot rules, `Precheck` gate, On/Off switch, `Run now`, and run history. |
| **Sync** | Cross-machine Team sync overview, on-demand **Handoff** and **Remote Verify** controls, and opt-in `Auto-Checkpoint` toggle (OFF by default). |
| **Servers & Updates** | Local (`This device`) pinned at top + custom-named Mesh peers + read-only `~/.ssh/config` discovered hosts; live probed CLIs/GPUs, `+ Add server…`, `Rename`, `Setup / Connect…` (GitHub Releases or local push + manual fallback), **Path Aliases & Venvs**, and rolling **Server Updates**. |
| **Environment & Credentials** | 1) **Dynamic / External Credentials** (`Local SSH Agent`, `GitHub CLI (gh)` — On/Off toggle only, dimmed when undetected). 2) **Environment (`.env`)** global + per-server variable editor with live Login Shell refresh. |
| **Settings** | Local `tmated` status, Language (`English` / `简体中文`), Memory/Hindsight configuration, and **Self-Evolve** (`Improve Teammate…`) launcher & debug view. |

---

## 4. Pending UI Enhancements

Unimplemented layout polish items (serialized `DockArea` persistence, narrow-window `< 1000px` preview overlay, inline `@` autocomplete popover, HTML preview toggle parity, and multi-repo inline diff comment loop) are tracked in:
- [docs/design/todo/TEAMS_CHAT_FOLLOWUPS.md](todo/TEAMS_CHAT_FOLLOWUPS.md)
- [docs/design/todo/SELF_EVOLVE_AND_ECOSYSTEM.md](todo/SELF_EVOLVE_AND_ECOSYSTEM.md)
- [docs/design/todo/PROTOCOL_COMPATIBILITY.md](todo/PROTOCOL_COMPATIBILITY.md)
