# Tiered Agent Skills Distribution

Status: **Phase 1 implemented** (user-approved 2027-01-01, see `DECISIONS.md`). Supersedes the
unapproved draft `docs/design/todo/BUILTIN_SKILLS.md`.

Continues the existing design in `AGENTS.md` §1 **Per-Launch Agent Wiring Only** and the
`DECISIONS.md` entry *Agent Hooks Are Always Per-Launch*: skills are just one more artifact
materialized under `<data_dir>/agent-hooks/<pane_id>/` and passed per launch. No new wire
concept, no protocol or storage change, and no write to any user-global agent directory.

## 1. Three Tiers

| Tier | Audience | Skills (Phase 1) | Distributed | Injected into |
| --- | --- | --- | --- | --- |
| **1 — Collaboration** | Every Teammate user's agents | `teammate` | Yes (embedded) | Every managed agent pane |
| **2 — Self-Improve** | Agents improving Teammate itself | `self-evolve`, `ui-craft` | Yes (embedded) | Only panes of a Self-Evolve workspace |
| **3 — Repo-only** | Teammate contributors | `dev-team`, `product-audit`, `stability-audit` | **Never** | Nothing (read from the checkout's `.agents/skills/` by the developer's own agent) |

- Single source of truth: `.agents/skills/<name>/SKILL.md`. Tier 1/2 are embedded with
  `include_str!` in `crates/agent-adapters/src/skills.rs` (`BUNDLED_SKILLS`), so every install,
  SSH bootstrap, and online upgrade carries exactly the skills of its own version; there is no
  loose skills folder in any package.
- Tier 3 is listed by name only (`REPO_ONLY_SKILLS`) and never referenced by `include_str!`.
- Adding a skill directory without classifying it fails the test
  `every_repo_skill_is_classified_exactly_once`; a Tier 3 name or content leaking into the
  bundle fails `repo_only_skills_never_enter_the_bundle`.

## 2. Scope Selection

`SkillScope` is decided by the owner `tmated` at pane launch (`spawn_runner_for_pane` →
`skill_scope_for_workspace`):

- `SelfImprove` when the pane's workspace carries the Self-Evolve id marker
  (`SELF_EVOLVE_WS_PREFIX + ws-*`, the same marker that keeps Self-Evolve workspaces from
  auto-retiring). Local Self-Evolve launches set the marker before the first pane is created.
- `Standard` otherwise (Tier 1 only).

Every launch replaces the skills directories wholesale, so a relaunch with a narrower scope never
keeps stale Tier 2 skills.

## 3. Per-Agent Wiring

All files live under `<data_dir>/agent-hooks/<pane_id>/` (`state_dir`).

| Runtime | Mechanism | Layout |
| --- | --- | --- |
| Copilot CLI (direct + shell wrapper) | Existing `--plugin-dir <state_dir>/copilot-plugin`; Copilot loads `skills/<name>/SKILL.md` from plugins (verified with `copilot --plugin-dir … skill list`) | `copilot-plugin/skills/<name>/SKILL.md` |
| Claude Code (direct + shell wrapper) | Additional `--plugin-dir <state_dir>/skills-plugin` (skills-only plugin, no hooks, so Copilot command hooks never load into Claude) | `skills-plugin/.claude-plugin/plugin.json` + `skills-plugin/skills/<name>/SKILL.md` |
| Codex CLI, Gemini CLI, OpenCode | No verified per-launch skills flag yet; expose `TMATE_SKILLS_DIR` only | `skills-plugin/skills/` |
| Dev Container | Nothing on the host (unchanged) | — |

Every non-container runtime also gets `TMATE_SKILLS_DIR=<state_dir>/skills-plugin/skills`.
Plugin skills are namespaced by plugin name, e.g. `/teammate:teammate`.

## 4. Phases

- **Phase 1 (done)**: catalog + tiers, compile-time embedding, scope selection, Copilot/Claude
  per-launch wiring (direct and bash/zsh/PowerShell wrappers), `TMATE_SKILLS_DIR`, guards above.
- **Phase 2**:
  - Native per-launch skills for Codex / Gemini / OpenCode once each CLI exposes a verified
    non-global mechanism (never by writing `CODEX_HOME`, `~/.gemini`, or `~/.config/opencode`).
  - Remote-target Self-Evolve: the owner of a remote target does not yet see the launcher's marker
    at first launch, so those panes get Tier 1 only; carry the Self-Evolve intent to the owner.
  - Live scope changes for already-running panes (today scope is fixed at launch).
  - Optional Team-only split of the collaboration skill if Tier 1 grows too large.

## 5. Non-Goals

- No `tmate skills link` or any command that copies skills into user or repository directories.
- No packaging step that copies `.agents/` into installers.
