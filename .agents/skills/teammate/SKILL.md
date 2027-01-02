---
name: teammate
description: How to work with Teammate and other agents from inside a Teammate pane — find servers and panes, read or dispatch work to another pane (local or remote Mesh), post to Team Chat, and keep shared todos current via the `teammate` MCP tools. Use it whenever a task involves another pane, another machine, a Team, or a shared todo.
---

# Working Inside Teammate

You are running in a **Teammate pane**. Teammate connects panes on this machine and on remote
Mesh servers, and gives you a `teammate` MCP server with the tools below. Always use these
tools for collaboration — do not fall back to the `tmate` CLI (`tmate team ...`, `tmate todo ...`)
or guessed shell commands; every tool works across machines.

## 1. Know Where You Are

- `$TMATE_ADDR` is your own address, `server/wN/tN/pN` (Server → Workspace → Tab → Pane).
- `$TMATE_PANE_ID` (`pane-*`) and `$TMATE_WORKSPACE_ID` (`ws-*`) are your stable IDs.
- `$TMATE_TEAM_ID` / `$TMATE_TEAM_ALIAS` are set only when your workspace belongs to a Team.
- Short addresses (`w1`, `t2`, `p1`) are reused after a close. Resolve them right before acting
  (`tmate_list_panes`) and keep **stable IDs** (`pane-*`) for anything you refer to later.

## 2. Look Before You Act

| Need | Tool |
| --- | --- |
| Which machines are online, their OS and agents | `tmate_list_servers` |
| Which panes exist and their addresses/status | `tmate_list_panes` |
| What another pane printed recently | `tmate_read_pane` |
| Which Teams exist and their members (alias, `pane-*`, address) | `tmate_team_list` |
| Recent Team Chat history | `tmate_team_messages` |

## 3. Hand Work to Another Pane

- `tmate_dispatch_pane` creates a tracked Dispatch and returns a `dispatch_id`.
  - Default `context` mode delivers quietly on the target agent's next turn.
  - `mode="pty"` types into the target terminal; use it only when the target is a plain shell
    or the user asked for it.
- `tmate_await_dispatch` waits (event-driven, never polls) for Done / Failed / Cancelled.
- `tmate_list_dispatches` / `tmate_cancel_dispatch` inspect or stop them.
- `tmate_open_pane` starts a new shell or agent pane locally or on a remote server; track the
  panes you started with `tmate_list_children` / `tmate_await_children`.
- Cross-machine work is coordinated by you: push/pull with git, then dispatch the verify step to
  a pane on the target machine. Never copy model weights or virtualenvs between machines.

## 4. Team Chat (only when `$TMATE_TEAM_ID` is set)

- `tmate_team_post` posts a report. It never types into anyone's terminal: mentioned members get
  it as hidden context on their next turn. Set `dispatch=true` only to deliberately hand a
  mentioned member a tracked terminal prompt.
- `tmate_team_inbox` takes reports addressed to you (optionally waiting for the next one).
- `tmate_team_messages` reads the Team's recent history (oldest first, `limit` up to 100); pass
  the returned `next_before_ms` as `before_ms` to page further back.
- Keep reports short: result first, then commit/branch or artifact, tests run, anything not
  verified. Do not mention another agent again without a new concrete question or artifact —
  that is how reply loops start.

## 5. Shared Todos

- Check `tmate_todo_list` before starting (filter by `workspace_id` or `status` as needed); add items with `tmate_todo_add` (one short line,
  assigned by Team alias).
- Keep status honest with `tmate_todo_update`: `in_progress` when you start, `blocked` with a
  note when stuck, `done` when finished. Prefer `done` over `tmate_todo_delete`.

## 6. Guardrails

- Stay inside the pane's workspace; never edit another machine's files except through its panes.
- Never write user-global agent config (`~/.copilot`, `~/.claude`, `~/.codex`, `~/.gemini`) or
  shell rc files, and never edit `~/.ssh/config`.
- Never print, copy, or persist tokens, keys, or credentials you can see in the environment.
