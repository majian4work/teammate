# TODO: Visual & Interactive Craft Roadmap (v0.3.x+)

Status: **Planned**

Aligned with the core product positioning in `AGENTS.md` §3 (**Visual & Interactive Craft First**): prioritize native low-latency visual clarity, restrained state feedback, and daily-driver desktop polish over accumulating feature menus.

## 1. Split Panes & Daily-Driver Terminal Ergonomics

- **Multi-Pane Split UX (`p1` / `p2` / …)**:
  - Horizontal & vertical split within a Tab (`server/w/t/p`) with draggable split dividers and keyboard focus navigation.
  - Subtle contrast dimming on inactive panes and crisp focus border on the active pane (Ghostty / WezTerm bar).
  - Seamless zoom/unzoom of the focused pane without losing split layout.
- **Terminal Daily-Driver Polish (`apps/desktop/src/term/`)**:
  - `Ctrl+Click` hyperlinks: open external `http(s)://` URLs in system browser, and open workspace-relative file paths (`path:line:col`) directly in the right-side Inspector preview.
  - In-terminal search (`Ctrl+Shift+F`) with live match counter, active-match highlight, and `Enter` / `Shift+Enter` navigation.
  - Floating `Scroll to bottom` pill when scrolled back in scrollback buffer while new output arrives.

## 2. Cross-Server Agent Attention Flow

- **Restrained Workspace & Tab Status Indicators**:
  - Distinguish **Running / Thinking**, **Waiting for Approval / Input**, and **Completed (Unread)** with subtle semantic status dots / micro-indicators on Workspace rows and Tab pills — zero visual noise, instant situational awareness across 5+ agents on multiple servers.
  - Clear unread/completed state automatically when the user focuses that Pane.
- **Precision `Needs You` Jump & Focus**:
  - Clicking an item in `Needs You` (or a desktop notification) switches directly to the target `server/w/t/p`, focuses the terminal/approval control, and applies a brief focus pulse so the eye lands immediately on the right pane.

## 3. Global Keyboard Flow (`Ctrl+K` Quick Switcher)

- **Keyboard-First Command Palette & Fuzzy Switcher**:
  - `Ctrl+K` (or `Ctrl+P`) opens a compact, zero-lag modal to fuzzy-jump across Workspaces, Tabs, Panes (`server/w/t/p`), Servers, and workspace files without touching the mouse.
  - Support recent-first MRU ordering, action commands (e.g. `New Tab`, `Split Pane`, `Toggle Inspector`, `Sync Mesh`), and full `Up` / `Down` / `Enter` / `Esc` navigation.
