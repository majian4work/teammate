# Teammate Design System (`docs/DESIGN.md`)

Single source of truth for Teammate's visual language, interaction grammar, and component discipline across **GPUI Desktop (`apps/desktop`)** and any future **Web UI**.

---

## 1. North Star & Design Character

- **Product identity**: A fast, quiet, low-memory, multi-machine coding-agent workbench (benchmarks: **Zed**, **Linear**, **Raycast**, **Ghostty**).
- **Content is the hero**: The terminal, code diff, or active Team Chat stream owns the screen. Chrome (title bar, activity bar, sidebars, headers) must stay calm, low-contrast, and out of the way.
- **Restraint over decoration**: No gradients, no glow effects, no decorative eyebrow pills, no nested card-inside-card wrappers, no emoji labels. Every border, badge, and button must carry functional meaning.

---

## 2. Semantic Token Contract (GPUI ↔ Web UI)

Feature views MUST NEVER hardcode hex/RGB colors. GPUI views read `cx.theme()`; any future Web UI maps the exact same semantic roles to CSS custom properties (`--tm-*`).

| Semantic Role | Teammate Dark Value | GPUI (`cx.theme()`) | Web UI CSS Variable | Usage |
| :--- | :--- | :--- | :--- | :--- |
| **Title / Tab Bar Surface** | `#181b20` | `title_bar` / `tab_bar` | `--tm-surface-chrome` | Window chrome, terminal tab strip |
| **Sidebar / List Surface** | `#1c2026` | `sidebar` / `list` | `--tm-surface-sidebar` | Left sidebars, composer bar, secondary rails |
| **Primary Canvas / Popover** | `#21252b` | `background` / `popover` | `--tm-surface-base` | Main terminal/chat canvas, modals, menus |
| **Elevated / Hover / Active Pill** | `#2c313c` | `secondary` | `--tm-surface-elevated` | Hover state, member chips, other selected rows |
| **Current Workspace Row** | `indigo-500/20` + `indigo-500` | `list_active` / `list_active_border` | `--tm-surface-selected` / `--tm-accent` | Selected Workspaces-sidebar row: selection tint plus a 2px absolute left accent line (no layout shift) |
| **Hairline Border** | `#2d323b` | `border` | `--tm-border-subtle` | Panel dividers, popover outlines |
| **Input Border** | `#363c48` | `input` | `--tm-border-input` | Text fields, auto-growing textareas |
| **Primary Accent** | `indigo-500` | `primary` / `ring` | `--tm-accent` | Primary CTA, focus ring, live session dot, links |
| **Foreground / Muted** | Theme default | `foreground` / `muted_foreground` | `--tm-fg` / `--tm-fg-muted` | Primary copy vs secondary metadata & offline state; `foreground` is also the opaque terminal cursor, swapped for the best-contrasting cell color when it falls below 3:1 against a light/reverse-video cell (a block cursor redraws its glyph in a contrasting color) |
| **Semantic Status** | Theme default | `green` / `yellow` / `red` / `blue` | `--tm-status-*` | Online/running, needs approval/warning, error/destructive, address chip |
| **Identity (Categorical)** | `teal` / `orange` / `pink` / `sky` / `lime` `-400` | `chart_1` … `chart_5` | `--tm-identity-1` … `--tm-identity-5` | Team Chat member avatars only: slot = stable FNV-1a hash of the member alias, drawn as a 20% tint with the full color for initials; never used to convey status |

### Live vs Offline State Grammar
- **Online / Live**: Solid accent/green dot + `opacity: 1.0`.
- **Offline / Inactive**: `muted_foreground` dot + `opacity: 0.55` (dimmed row/chip, non-clickable if no live target).

---

## 3. Typography, Naming & Zero Duplication

- **No duplicate titles**: Never repeat the same section name vertically in adjacent chrome.
  - Title bar shows only the brand mark **`[logo] Teammate`** (plus terminal tabs on the Workspaces view) — never append `· Workspaces` or `· Team Chat` when the Activity Bar and sidebar already establish context.
- **No ALL-CAPS section headers**: Always use clean Title Case or Sentence case (`Workspaces`, `Teams`, `Add workspace`), never `TEAMS` or `SERVERS`.
- **Minimal metadata**: Avoid chaining decorative middle-dot strings (`A · B · C`) when a single clear label or badge suffices.
- **Concise modal headers**: Title + close (`×`) button only — no explanatory subtitle paragraphs.
- **Active, user-facing verbs**: Name controls by what the user does (`Add workspace`, `Connect`, `Send`), not internal architecture. Use sentence case for labels and buttons (`Add server`, `New terminal tab`).
- **Dots mean status only; roles use icons**: Small circular dots are reserved strictly for live status (online, offline, running, or needs-attention). Structural or role indicators (such as a Workspace's Lead Tab or a locked custom name) MUST use recognizable `12px` `muted_foreground` icons (e.g. `House`, `Lock`) with a tooltip — never muted/grey dots that can be misread as an offline status.
- **Bilingual parity**: Every user-facing string MUST live in `crates/i18n` with both `en` (default) and `zh-CN` entries.
- **Canonical glossary** (enforced by static regression test in `crates/i18n`):

| Concept | EN | zh-CN | Banned in user-facing text |
| :--- | :--- | :--- | :--- |
| Machine running `tmated` | Server | 服务器 | Node, Machine, Peer, Host, 节点, 机器, 对端 |
| This machine | Local (display) + readable `server_id` slug in addresses | 本机 | raw `node-xxxx` in UI/CLI/address |
| Working directory | Workspace | 工作区 | — |
| View | Tab | 标签页 | English "Tab" inside zh strings |
| PTY / agent process | Pane | 窗格 | Session/会话 (user-facing), English "Pane" in zh strings |
| Cross-machine group | Team / Member (member = one Pane) | 团队 / 成员 | calling members "workspaces" |
| Network | "Mesh" only in pairing/compat advanced contexts; otherwise "all servers / 所有服务器" | — | — |

---

## 4. Action Tiering & Progressive Disclosure

Never dump every possible action into a panel header or toolbar. Classify every control into one of three tiers:

| Tier | Criteria | Placement | Examples |
| :--- | :--- | :--- | :--- |
| **Tier 1: Frequent / Primary** | Used repeatedly in the core loop | Visible inline, minimal footprint | Sidebar `+` (New / Add), `Send`, `Chain Approval` toggle, `@mention` chips |
| **Tier 2: Secondary / Management** | Used occasionally to configure or organize an item | **Right-click context menu** (desktop) or `…` overflow menu (touch/web) | `Add member` (to a Team), `Rename`, `Switch server`, `Use current tab folder` |
| **Tier 3: Destructive / Rare** | Irreversible or high-impact | **Bottom of context/overflow menu**, separated by a hairline divider, colored `red`, with **in-place two-step confirmation** (`Delete team` → `Confirm delete`) | `Delete team`, `Close workspace`, `Forget server`, `Remove`, `Stop` |

---

## 5. Layout, Density & Interaction Ergonomics

- **Two canonical page layouts (38px header alignment)**:
  - **Layout A — Sidebar + Main (`Workspaces`, `Teams`)**: Both the left sidebar header and the main canvas header are strictly `38px` high (`h(px(38.0))`) with matching bottom hairline dividers (`border_b_1`) aligned to the title bar.
  - **Layout B — Full Page (`Bots & Rules`, `Servers`, `Self-Improve & Debug`, `Settings`)**:
    - Single `38px` top bar via `render_page_header(PageHeaderLeft::Title | Tabs, actions)` using `tab_bar` surface + `border_b_1`.
    - Left side renders the page title, OR sub-tabs when the page has ≥2 sections (tabs replace the title — never duplicate a big `.text_base()` heading in the body).
    - Right side holds at most 2 Tier A actions via `header_action_button`.
    - Content area uses `p_4().pr_3()` and single-level grouped cards via `section_group(rows)` (no nested card-inside-card wrappers).
- **Button size tiers (enforced via shared helpers in `apps/desktop/src/views.rs`)**:
  - **Tier A — Page header, card, list row & inline toolbar text actions** (`header_action_button` / `row_action_button`): `.xsmall().h(px(24.0)).px_2p5()` (12px label, 24px height). Applies to all `render_page_header` actions, bottom/section actions (`Add server`, `Sync All`, `Refresh`), and card/row actions (`Update`, `Sync Build`, `Reconnect`/`Connect`, `Run now`, `Show output`, `Open pane`, `Restart`, `Stop`, `Save`, `Approve`/`Reject`).
  - **Tier B — Modal footer actions & composer `Send`** (`.small()`): keep standard `.small()` sizing; sibling buttons in the same modal footer share equal width.
  - **Tier C — Centered empty-state primary CTA** (`empty_state_cta_button`): `.primary().small()`.
  - Never hand-write `.small().h(px(24.0))` or `.xsmall().h(px(24.0))` in feature views — always use the shared helpers.
- **Right Tool Rail (drawer switcher)**: Right-side tools (`Files`, `Changes`, `Todo`) are switched only by a vertical icon rail on the window's right edge that mirrors the left Activity Bar (same `w_12` width, `tab_bar` surface, `border_l_1`, icon-only `ghost` buttons with tooltips). Clicking the active icon collapses the drawer; clicking another switches and clears the previous tool's transient state. The drawer header (`38px`) shows the tool title on the left (the rail is icon-only, so the title is not duplicated) and at most two Tier-1 controls on the right — no titlebar toggle, no in-drawer tab strip, no drawer close button. Counts appear only as a compact rail badge when non-zero.
- **Single list ownership**: Each entity collection has one authoritative list in its sidebar (never duplicate a sidebar list as a top strip).
- **Predictable state coupling**: Switching tabs (`Files` ↔ `Changes`), switching workspaces, or collapsing an inspector MUST clear stale previews, filters, and context menus.
- **Chat & text composers**: Start compact at **1 line**, soft-wrap long text, and auto-grow up to **6 lines** before scrolling internally. `Enter` submits (or confirms autocomplete); `Shift+Enter` inserts a newline; primary `Send` button aligns to the bottom (`items_end`).
- **Universal `Esc` dismissal**: `Esc` MUST dismiss any open context menu, popover, autocomplete list, search bar, or modal regardless of focus.
- **Scrollbar safety**: Always reserve right padding (`pr_3` / `p_4`) on scrollable containers so overlay scrollbars never clip buttons or right-aligned badges.
- **Uniform peer button sizing**: Sibling action buttons inside the same modal or bar share the same size variant and minimum width.
- **Stable controls grouped and anchored; conditional controls on the outer side**: In any toolbar, header action group, or list row, always-present controls MUST stay contiguous and anchored to their edge (e.g., right edge: `[zoom?][split-row][split-col]`, `[release-summary?][update-all?][check-updates]`, `[update?][restart-daemon][…]`, `[attention?][wN]`, `[badge?][×]`), while conditional/transient controls sit on the outer (left) side so appearing or disappearing controls never shift the coordinates of stable buttons under the user's cursor. The "primary button on the far right" convention does **not** apply to toolbars, headers, or list rows — it applies exclusively to modal footer confirmation buttons.
- **No `Plus` icons on text buttons**: Text-labeled buttons and menu items (e.g., `Add server`, `Link PR`, `Add rule`, `New Team`, `New worktree`) MUST NOT include `.icon(IconName::Plus)` or a leading `"+ "` prefix — reserve `IconName::Plus` strictly for icon-only buttons (with a tooltip).
- **Single empty-state CTA**: When a list is empty and renders a centered empty-state primary CTA, hide the duplicate header/sidebar creation button; show the header/sidebar button only when the list is non-empty.
- **Failure feedback placement**:
  - **Unbound one-off failures** (not tied to a specific row/object, e.g., update check, background sync, or a one-time global action failing) go to **bottom-right notifications** and follow the standard notification lifecycle.
  - **Object-bound actionable failures** (tied to a specific row or object and requiring user action, e.g., upgrade rollback banner, SSH connect/join row failure, or node update row failure) stay **inline on that row/object**.
  - **Never duplicate** the same failure in both a bottom-right notification and an inline row/banner (Single Representation Rule).
- **Cursor discipline**: Arrow cursor on native controls; pointer + underline only on external HTTP(S) links.

---

## 6. Platform Mapping

### GPUI Desktop (`apps/desktop`)
- Built natively on `gpui-kit` (`ThemeRegistry` initialized in `apps/desktop/src/theme.rs`). Zero Electron, CEF, or WebView.
- Context menus use full-window transparent backdrop + `popover` container (`w: 184px`, `p_1`, `rounded`, `shadow_md`, dismissed on outside click or `Esc`).
- Verified visually via **Computer Use** screenshots against live `tmated`.

### Future Web UI (`apps/web`, planned)
- Connects to `tmated` via the same `tmate-protocol` domain model (HTTP/WebSocket gateway), never bypassing `tmate-client` semantics.
- Mirrors the exact `--tm-*` CSS custom properties, Activity Bar + Sidebar + Canvas geometry, and Tier 1/2/3 action placement (adding a subtle `…` trigger alongside right-click for touch/trackpad ergonomics).
- Verified visually via automated browser screenshots (desktop + narrow viewport) using the same `ui-craft` redline checklist.
