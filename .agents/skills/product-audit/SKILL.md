---
name: product-audit
description: "Independent user-perspective audit of Teammate with three selectable lenses — Consistency (visual/terminology coherence), Subtraction (feature value: keep/merge/Labs/delete), and Usability (core task journeys). Produces a prioritized backlog, hands approved items to a separate coding session, and verifies results. The auditor never edits product code."
---

# Teammate Product Audit Skill

Run this skill in a **separate session from the one that wrote the code**. At the start, state which lenses you will run
(default: all three) and why. For stability, performance, and resource regressions, use the `stability-audit` skill instead.

| Lens | Question | When |
|---|---|---|
| **C. Consistency** | Does it look and speak like one product? | After each batch of user-facing changes |
| **S. Subtraction** | Should this feature/entry point exist, and where? | Before adding a major feature; when a surface grows; quarterly |
| **U. Usability** | Can a user finish real tasks smoothly and recover from errors? | Before each release |

## 0. Roles and boundaries

- **Auditor (this skill)**: observes, judges, writes the backlog and task specs, verifies. It does **not** modify repository
  files. Artifacts (backlog, specs) live outside the repo (session folder).
- **Implementer**: a separate coding session; one commit per item; never pushes.
- Only the user decides priorities, what to hand off and when, and whether to push or merge.

## 1. Ground truth

Read `docs/DESIGN.md`, `docs/USER_GUIDE.md`, the `ui-craft` skill, and `AGENTS.md` §3 product positioning (visual craft,
restraint, low latency, lightweight). Judge against these, not personal taste. Bind the running `tmate-desktop` with
Computer Use; if screenshots fail (e.g. background DirectComposition capture), fall back to the AX tree and say so in the report.

## 2. Lens C — Consistency

Visit **every** surface: each Activity Bar destination and sub-tab, Inspector (Files/Changes), Needs You, Quick Switcher
(`Ctrl+K`), Command Palette, every modal and context menu. For each, check:
- **Hierarchy**: one title per surface; header height/dividers match peers; layout is one of the sanctioned DESIGN.md layouts.
- **Single representation**: nothing shown twice (title + subtitle, icon + badge, button + status text).
- **Action tiering**: destructive/infrequent actions in context menus with confirm, not inline.
- **Terminology**: matches the DESIGN.md glossary (Server / Workspace / Tab / Pane / Team / Member) in en and zh-CN.
- **States**: empty, loading, error, offline, long text, many items; switching tabs/workspaces/panels clears stale state.
- **Signals**: dots mean status only; selected/focused states visible; nothing reads as something it is not.
- **Locale**: repeat a quick pass in zh-CN; flag hardcoded/untranslated strings.

## 3. Lens S — Subtraction (feature value)

1. Inventory every feature and entry point (Activity Bar items, sidebar/header buttons, menus, Settings/Labs toggles, CLI
   commands). Note duplicates: the same capability reachable from several places.
2. For each, answer:
   - **Who and how often?** Use evidence where available (local SQLite rows, logs, the user's own habits); otherwise ask.
   - **Do agents already do this naturally?** (e.g. cross-machine coordination via git / MCP Mesh tools rather than a bespoke UI.)
   - **Cost**: idle CPU/memory, startup work, background polling, UI surface area, maintenance/test burden.
   - **Placement**: does its prominence match its frequency (Tier 1 inline / Tier 2 menu / Labs off-by-default)?
3. Verdict per item: **Keep / Merge / Demote (menu or Settings) / Move to Labs (off by default) / Delete**, with the
   capability the user would lose. If nothing is lost, recommend deletion.
4. Hard rule: never recommend adding a feature in this lens. New ideas go to a separate "Product" list for the user.

## 4. Lens U — Usability (task journeys)

Walk these journeys end to end on the live app (use a sandbox or clean up test records afterward):
1. First run: launch → understand what to do → first useful Workspace.
2. Add a remote Server → open a Workspace on it → run a command.
3. Start an agent in a Pane → find it again later (sidebar, Quick Switcher, Needs You).
4. Create a Team → add Members → `@mention` dispatch → read results.
5. Review a PR from the Pull Requests page.
6. Recover: a Server goes offline / credential missing or expired / daemon restarted.
7. Keyboard-only: repeat one journey without the mouse.

For each journey record: step count, points where the user must guess, dead ends, whether error messages state the cause
**and** the next action, and whether the result is visible where the user expects it.

## 5. Code cross-check

Confirm every live finding with a `path:line` and find the root cause (rule violation, missing abstraction, missing test).
Delegate parallel read-only exploration only for genuinely independent areas.

## 6. Report

Tag each finding with its lens (C/S/U) and priority:
- **P0**: broken or misleading behavior hit daily. **P1**: cross-page incoherence or journey friction.
- **P2**: polish. **Product**: structural/positioning decisions for the user.

Each item: what the user sees → why it is wrong (cite rule or journey) → concrete fix → files. Ask the user about anything
that may be intentional (e.g. a user-locked name) before calling it a bug. Persist the backlog (session SQL todos + a
markdown copy in the session folder) so items can be resolved one by one.

## 7. Delivery and verification

- Hand off only approved items as a written spec file plus a short message. Spec requirements: one commit per item, no
  push, en + zh-CN i18n, `USER_GUIDE.md` / `DESIGN.md` updates, regression test, Computer Use verification, ui-craft
  subtraction-pass report. Protocol/storage changes follow AGENTS.md §2 and trial in `tmated --sandbox`.
- Never queue unapproved work; retract explicitly if a message went out prematurely.
- On completion: check `git log origin/main..HEAD` and a clean tree, read diffs for scope creep, re-walk the affected
  surfaces live, and report anything added beyond the spec for the user to accept or reject.

## 8. Close the loop

For every finding that violates an existing rule, propose a static/unit test that would have caught it (like
`ui_thread_never_calls_blocking_runtime_block_on_or_refresh_sync`). Propose DESIGN.md additions for new patterns
(glossary, layout rules, signal semantics). The audit finds new problems; tests keep old ones from returning.
