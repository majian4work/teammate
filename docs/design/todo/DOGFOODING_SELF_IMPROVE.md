# TODO: Dogfooding Teammate via Release `Self-Improve`

Status: **Planned**

## Goal

Use a **release** build of Teammate's own built-in **Self-Improve** workflow (`Self-Improve & Debug` → isolated git worktree → coding agent implementation → Preview / `--sandbox` trial → GitHub PR) to build real upcoming Teammate features end-to-end, uncover real-world rough edges across every step, and continuously fix & polish them.

## Why Dogfood with Release Builds

- Catches UX friction, slow paths, crashes, and state-sync glitches that unit tests and developer-only debug flows miss.
- Exercises the full daily-driver loop:
  1. Selecting an idea / backlog item from `docs/design/todo/` inside `Self-Improve`.
  2. Materializing an isolated `self-evolve/<slug>` worktree and launching a coding agent (`copilot` / `claude` / `codex` / `opencode`) inside Teammate's own terminal.
  3. Inspecting live diffs, files, and environment in the right-hand Inspector panel.
  4. Collaborating across Windows + Linux Mesh machines via **Team Chat** (`@all`, `@server/ws`, `tmate_dispatch_pane`).
  5. Running a **Preview Build** (UI-only) or **`--sandbox` `tmated`** (daemon/protocol) trial with automatic crash rollback.
  6. Reviewing the generated diff and opening a GitHub PR directly from Teammate.

## Non-Intrusive & Isolated Automated Testing

During dogfooding, the user continues using their live **release** Teammate window while automated tests (CLI E2E + Computer Use UI verification) run in parallel. Automated testing MUST NOT be interrupted or aborted by normal user activity, nor disrupt the user's live sessions:

- **Dedicated Preview / `--sandbox` test instance**: Launch automated UI tests against an isolated `tmate-desktop` window connected to a `--sandbox` `tmated` (dedicated IPC pipe/socket, temporary SQLite copy, distinct window title/PID) instead of attaching to or killing the user's daily-driver `tmated` / `tmate-desktop`.
- **Zero focus-stealing & background-safe automation**: Drive the isolated test window strictly via background-safe UI automation so the user can keep typing/clicking in their primary Teammate window or other apps without colliding with test inputs.
- **Resilient interruption recovery**: If the user accidentally clicks or interacts with the test window (triggering an `interrupted` state), the test harness should automatically re-observe the UI state and resume/retry the step rather than terminating the automated test run.
- **Process isolation**: Automated rebuild/restart scripts must target only the test instance's PID/sandbox, never `Stop-Process -Name tmate-desktop,tmated` across the user's production release processes.

## Suggested Dogfooding Loop

1. Install / run the latest **release** `tmated` + `tmate-desktop` on Windows and Linux Mesh peers.
2. Pick a concrete item from `docs/design/todo/` (e.g., `DEVCONTAINER_ENHANCEMENTS.md`, `BOTS_AND_AUTOMATION.md`, `FORGE_PR_ENHANCEMENTS.md`, or `SELF_IMPROVE_FOLLOWUPS.md`).
3. Execute the entire feature development strictly inside Teammate's `Self-Improve` flow.
4. Log every paper cut, crash, latency spike, or confusing UI state encountered during the run.
5. Prioritize fixing those discovered issues before starting the next dogfooding cycle.
