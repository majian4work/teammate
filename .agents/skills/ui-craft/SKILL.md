---
name: ui-craft
description: Cross-platform UI/UX design and redline review skill for Teammate (GPUI Desktop and future Web UI). Enforces calm, consistent, clutter-free interfaces via docs/DESIGN.md, action tiering, subtraction passes, and real-screenshot verification.
---

# Teammate UI Craft Skill

Use this skill **before** designing, implementing, or polishing any UI in `apps/desktop` (GPUI) or any future Web UI.

## 1. Ground in `docs/DESIGN.md` First

Before writing UI code, read `docs/DESIGN.md` and answer three questions in 2–3 lines:
1. **Primary user task**: What is the user doing on this screen, and what single element is the hero?
2. **Information hierarchy**: Where does each label live so nothing is repeated across TitleBar, Activity Bar, Sidebar, and Panel Header?
3. **Action tiering**: Which controls are **Tier 1** (inline), **Tier 2** (right-click / `…` menu), and **Tier 3** (destructive, bottom of context menu with two-step confirm)?

If an action is infrequent or destructive (e.g., `Delete Team`, `Add Workspace` to an existing team, `Rename`, `Close`), put it in the item's context/overflow menu — **do not** add another button to a header bar.

## 2. Anti-Slop & Duplication Audit

Before finalizing any layout, check every item below and fix violations immediately:

- **Single Representation Rule (单一呈现)**: Any piece of information or action (member list, member count, type badge when the icon already encodes type, `@mention` targets when `@` autocomplete exists, dismiss action) may appear in **at most ONE place** per screen. Whenever you move a control to a better location or add a smarter affordance, **delete the old/duplicate representation in the same edit** — never keep both.
- **Failure feedback placement**: One-off failures not tied to a specific object (update check, background sync, one-time action failure) go to bottom-right notifications; object/row-bound failures needing user action (upgrade rollback banner, SSH connect/join row failure, node update row failure) stay inline on that row — never show the same failure in both places.
- **Duplicate titles**: Is the same name shown in both the title bar and the sidebar/header right below it? Remove the duplicate.
- **ALL-CAPS labels**: Any `TEAMS`, `SERVERS`, `SETTINGS`? Convert to clean Title Case or Sentence case.
- **Header clutter**: Does a panel header have more than 1–2 high-frequency controls? Move management/destructive actions into the right-click context menu.
- **No plain-text `.ghost()` action buttons**: In desktop views, never use transparent borderless `.ghost()` buttons for text-labeled actions — use `.outline()`, `.primary()`, or `.danger()`. Reserve `.ghost()` strictly for icon-only toolbar buttons, breadcrumbs, tab headers, and disclosure chevrons.
- **Redundant chrome**: Extra footer `Close` buttons when `×` + `Esc` exist; nested card borders inside bordered panels; lone `/` path prefixes or `//` double slashes; explanatory subtitle paragraphs in modal headers.
- **Hardcoded colors**: Any raw hex/RGB in feature views? Replace with `cx.theme()` (GPUI) or `--tm-*` CSS variables (Web UI).
- **Single-line traps**: Any free-form message/prompt composer stuck as a single-line input? Use auto-growing soft-wrap `Textarea` (`1..=6` rows, `Enter` submit, `Shift+Enter` newline, bottom-aligned Send button).
- **Uncoupled state**: Does switching tabs/workspaces or closing a panel leave a stale preview, filter, or context menu open? Clear it on transition.
- **Missing localization**: Are both `en` and `zh-CN` entries added to `crates/i18n`?

## 3. Mandatory Subtraction Pass

After the feature works, run one deliberate **Subtraction Pass** before reporting done:
1. For every visible badge, counter, chip strip, divider, and button, ask: *"If I delete this, does the user lose any capability or essential context?"* If not, delete it immediately.
2. Cut any border, divider, or background tint that does not clarify hierarchy.
3. Cut any text badge or label that repeats what an icon, sidebar, or container already states.
4. Verify spacing alignment (peer buttons same height/width, **always-present elements anchored on the right edge and conditional/optional icons or buttons placed to their left** so columns never jitter across rows, scrollbar right-padding `pr_3`/`p_4`, bottom-aligned composer button).
5. **Report what you cut**: In your final summary to the user, explicitly list every element removed or simplified during the subtraction pass so the user can see the cleanup at a glance.

## 4. Real-Screenshot Redline Review

Never declare a UI change done from code alone:
- **GPUI Desktop**: Build and inspect real screenshots via **Computer Use** — verify initial render, interactive states (modal/context menu open & `Esc` dismiss, multi-line wrapping, tab switching), and dark-theme contrast.
- **Audit the screenshot for subtraction, not just addition**: Do not stop at confirming the new widget rendered. Scan the entire visible screen in the screenshot for duplicated info, redundant pills/counters, and misaligned controls, and strip them **before** handing off to the user.
- **Web UI (future)**: Capture desktop and narrow-viewport screenshots in a real browser and run the same redline audit.

## 5. Keep Documentation in Sync

Update `docs/USER_GUIDE.md` in the same change whenever user-facing labels, menus, shortcuts, or workflows change, and update `docs/DESIGN.md` if a new reusable pattern or token is introduced.
