---
name: stability-audit
description: Measurement-driven stability, performance, and resource audit of Teammate. Captures baselines (idle CPU, memory, startup, input latency), compares against the previous release, injects faults (daemon kill, network loss, runner crash, upgrade, sleep/resume) in an isolated sandbox, and turns regressions into automated guards. The auditor never edits product code.
---

# Teammate Stability Audit Skill

Teammate must stay lightweight, fast, and stable. This audit replaces impressions with **numbers** and **reproducible
fault scenarios**. Run it in a separate session from the one that wrote the code: before each release, and after any change
to `apps/daemon`, `apps/runner`, `apps/supervisor`, `crates/protocol`, `crates/storage`, Mesh transport, or terminal rendering.

## 0. Roles and safety

- The auditor measures, reports, writes specs, and verifies. It does not modify repository files.
- **Never fault-inject the user's live instance.** Use isolated sandbox daemons (`tmated --sandbox`, `tmate --sandbox`,
  or the supervisor's sandbox trial with a WAL copy of the DB). Only stop Teammate-owned processes, and only by PID.
- Remote peers: fault-inject only on servers the user names for testing; restore them afterward.

## 1. Baseline measurements

Use release builds (`cargo build --release`). Record the machine, OS, build commit, and conditions with every number.
Measure each value 3 times and report the median.

| Metric | Scenario |
|---|---|
| Idle CPU | desktop, tmated, each tmate-runner — 0, 1, 10 idle terminals, 5-minute average |
| Memory (RSS / private) | same scenarios; plus after 1 hour of normal use |
| Cold start | launch → first populated paint (not an empty window) |
| Input latency | keypress → glyph visible in a terminal under load (e.g. a fast-scrolling build log) |
| Throughput | `cat` a large file / fast log output; the UI stays responsive |
| Scale | 20 Tabs, 5 Workspaces, 3 Servers: sidebar, Quick Switcher, and Inspector stay responsive |
| Background work | count periodic timers, polling intervals, and subprocess spawns per minute while idle |

Store results as a dated baseline (outside the repo unless the user asks to commit one) and compare with the previous
release baseline. Flag any regression of more than ~10%, any new periodic subprocess spawn, or any idle busy loop.

## 2. Fault injection (sandbox)

For each scenario record: what the user sees, whether data or sessions are lost, time to recover, and whether recovery is
automatic or needs user action (and whether the UI tells the user what to do).

1. Kill `tmated` while terminals are running; restart it. Runners and PTYs must survive (zero-disruption upgrade).
2. Upgrade or replace `tmated` mid-session (supervisor path), including crash-rollback.
3. Kill a `tmate-runner` / its shell; check Pane state and Lead Tab re-election.
4. Drop the network to a remote Server; restore after 10 s and after 10 min (Mesh reconnect, Team routing).
5. Mixed versions: `N` and `N-1` peers (forward/backward compatibility per AGENTS.md §2).
6. Sleep/resume and screen lock with active remote sessions.
7. Corrupted or locked SQLite, read-only data dir, full disk (graceful errors, no panic loops).
8. Expired/rotated credentials (gh token, SSH agent removed) while sessions are running.
9. Soak: 8+ hours with agents running; watch for memory growth, handle leaks, and log growth.

## 3. Log and crash review

Scan daemon/runner/desktop logs and supervisor crash-stderr captures for panics, `unwrap` failures, repeated errors, retry
storms, and noisy logs that grow without bound. Every panic is at least P1.

## 4. Static risk scan

Cross-check code for known anti-patterns (AGENTS.md §6): blocking calls on the GPUI thread, busy-polling streams, fetching
data for hidden panels, unbounded channels/caches, missing timeouts on network/subprocess calls, and `unwrap()` on I/O or
IPC paths. Cite `path:line`.

## 5. Report

Per finding: scenario → measured result vs. baseline/expectation → user impact → root cause (`path:line`) → concrete fix.
Priorities: **P0** data loss, crash, hang, or session loss; **P1** regression > 10%, leak, or failed auto-recovery;
**P2** noisy logs, slow but correct recovery. Persist the backlog in session SQL todos plus a markdown copy.

## 6. Handoff, verification, and guards

- Hand off only approved items (spec file + short message; one commit per item; no push; trial in `--sandbox`).
- Verify by re-running the exact scenario and measurement that found the issue, and report before/after numbers.
- Every fixed regression gets an automated guard where feasible: a unit/static test, a CI timing/resource check, or an e2e
  test in `apps/daemon/tests/` (which already run with `sandbox_mode: true`). Propose new guards even when no fix is needed.
