---
name: dev-team
description: How a lead agent runs multi-agent development of Teammate inside Teammate itself — role split, model choice per role, spec → dispatch → review → verify → push workflow, Team Chat conventions, and lossless session handoff.
---

# Teammate Dev-Team Skill

Use this skill when you are the **lead** of a multi-agent Teammate development setup, or when you are an implementer /
reviewer receiving work from one. The rules in `AGENTS.md` → *Multi-Agent Roles* are binding; this skill adds the
concrete workflow.

## 1. Roles and Recommended Models

| Role | Recommended model | Responsibilities | Watch out for |
|---|---|---|---|
| **Lead** (architecture, coordination) | GPT-6.3 Astra | Talks to the user, owns the backlog, writes specs, dispatches, runs review rounds, verifies on real machines, pushes `main` | Over-engineering: subtract first; design changes still need user approval + `docs/design/DECISIONS.md` |
| **UX proposals** (subagent of the lead) | Gemini 4 Neon | Interaction / layout proposals and screenshot walkthroughs | Must follow `docs/DESIGN.md` + `ui-craft`; proposals only, never code |
| **Implementer** | Claude Opus 5.5 | Code + tests in its own working tree, local commits, never pushes | — |
| **Reviewer** | Claude Fable 5.2 | Reviews diffs; reports bugs with file:line evidence | Diagnosis only; must not be the implementer's model |
| **Second-round review** (concurrency / protocol / storage / upgrade / security) | GPT-6.3 Astra | Cross-model check for races and edge cases | Adopt the diagnosis, never its code |
| **Milestone audit** (before each tag) | Claude Fable 5.2 | Deep audit with `product-audit` / `stability-audit` | Expensive and slow: milestones only |

Models are a recommendation; the invariant is **reviewer model ≠ implementer model**.

## 2. Lead Workflow (one item at a time)

1. **Spec**: state "continues existing design" or "changes design" (if the latter, stop for user approval). Write the
   goal, constraints, files likely touched, acceptance tests, and which machine must verify.
2. **Dispatch** to the implementer that owns the platform (Windows-only → Windows implementer; Linux-only and
   platform-agnostic → Linux implementer). One item per dispatch; one commit per item.
   - **Context hygiene (`/clear` on task boundary)**: Implementers and reviewers work from self-contained briefs and
     should not accumulate unrelated history across tasks. Send `/clear` to an implementer **before** dispatching a new,
     unrelated item (keep context across review-fix rounds of the **same** item). Send `/clear` to the reviewer before
     starting a fresh independent review. At release/milestone boundaries, also clean up merged worktrees and reset
     worker panes.
3. **Review**: fetch the implementer's commit, run the reviewer on the diff; add the second round when the change touches
   concurrency, protocol, storage, upgrade, or security. Send findings back; repeat until clean.
4. **Cross-platform gate**: the other platform's implementer runs clippy + tests on the same commit before push
   (`AGENTS.md` §4 commands).
5. **Verify** user-facing changes on real machines (Computer Use / E2E per `AGENTS.md` §4).
6. **Push** `main` only after 3–5 pass; watch CI; update the backlog; report to the user in plain language.

## 3. Communication & Commit Conventions

- **Channel split (`dispatch_pane` vs. Team Chat)**:
  - Put detailed task specs, `file:line` checklists, rebase/verification steps, and full review diagnostics in
    `dispatch_pane` (or a shared spec file) — **never paste long task briefs, verbose implementation logs, or full test
    dumps into Team Chat**.
  - **Team Chat is a low-noise status feed** (aim for **3–5 short lines** per message):
    - Lead: brief milestone/merge notice, escalation for human decisions, or short dispatch headline (when needed).
    - Implementer: item id, `commit sha` + branch, 1-line summary of change, pass/fail gate result, and anything not
      verified.
    - Reviewer: `PASS` / `BLOCKED`, count of P0/P1/P2 findings with 1-line summary + `file:line` per blocker.
- **Concise commit messages**: 1-line conventional subject + at most 3–5 short bullets explaining *what* and *why*; skip
  verbose test transcripts and prose walls.

## 3a. Shared Todos

- Keep scheduled work in the shared todo list instead of ad-hoc chat lists. Agents use the MCP tools `tmate_todo_list`
  / `tmate_todo_add` / `tmate_todo_update` / `tmate_todo_delete` (shells: `tmate todo ls|add|update|rm`).
- Lead: add one todo per backlog item with a priority, assign it by Team alias (`assignee: "dev-win"`), and put the
  spec path / base commit in `note`.
- Implementers: call `tmate_todo_list` with `scope: "mine"` when starting; set `in_progress` when you pick an item up,
  `blocked` plus a `note` when waiting, and `done` with the commit sha in `note` when delivered. The Team Chat report is
  still required.
- The todo list complements, never replaces, the lossless handoff below: it carries status, not the full spec.

## 4. Lossless Handoff

When moving work between sessions:

- Export the **full backlog**: every item with id, status, dependencies, and design-doc links. Never summarize away items.
- Include current state: `main` sha, released versions per machine, open branches, known findings not yet scheduled,
  pending user decisions.
- The receiving lead restates the backlog back to the user and waits for confirmation before starting work.

## 5. Continuous Dogfooding Reflection

Because the dev team runs inside Teammate itself, every member should surface real friction and UI/UX improvement
opportunities noticed while using Teammate (pane dispatch, Team Chat, terminal rendering, workspace switching, Mesh sync,
CLI ergonomics, resource use, visual aesthetics, and mainstream interaction patterns):

- Record **observed, real-usage pain points and UI/UX upgrades** (include what you were doing and what felt slow, fragile,
  confusing, visually dated, awkward vs. mainstream interaction conventions, or redundant — grounded in `docs/DESIGN.md`
  and `ui-craft`, no speculative bloat).
- **Strict adoption gate**:
  - Confirmed **stability / reliability** fixes (within existing design) may be scheduled and fixed directly with standard
    review and regression guards.
  - All other self-reflection suggestions (**usability, UI/UX aesthetics/interaction, workflow, subtraction**) MUST be
    **recorded only** in the backlog and held for **explicit human review** (**symptom → impact → proposed fix or cut**)
    before any implementation starts.

