---
name: stability-audit
description: Measurement-driven stability, performance, and resource audit of Teammate. Captures baselines (idle CPU, memory, startup, input latency), compares against the previous release, injects faults (daemon kill, network loss, runner crash, upgrade, sleep/resume) in an isolated sandbox, and turns regressions into automated guards. The auditor never edits product code.
---

# Teammate Stability Audit Skill

Teammate must stay lightweight, fast, and stable. This audit replaces impressions with **numbers** and **reproducible
fault scenarios**. Run it in a separate session from the one that wrote the code: before each release, and after any change
to `apps/daemon`, `apps/runner`, `crates/protocol`, `crates/storage`, Mesh transport, or terminal rendering.

## 0. Roles and safety

- The auditor measures, reports, writes specs, and verifies. It does not modify repository files.
- **Never fault-inject the user's live instance.** Use isolated sandbox daemons (`tmated --sandbox`, `tmate --sandbox`,
  or `tmate evolve sandbox-trial` with a WAL copy of the DB). Only stop Teammate-owned processes, and only by PID.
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

For each scenario record: what the user sees, whether data or panes are lost, time to recover, and whether recovery is
automatic or needs user action (and whether the UI tells the user what to do).

1. Kill `tmated` while terminals are running; restart it. Runners and PTYs must survive (zero-disruption upgrade).
2. Upgrade or replace `tmated` in-place while panes are running (`tmated` self-managed upgrade path): verify both **kill + auto-spawn after upgrade runs the NEW version** and **first-ever upgrade failure automatically rolls back** (`*.prev` + SQLite WAL backup).
3. Kill a `tmate-runner` / its shell; check Pane state and Lead Tab re-election.
4. Drop the network to a remote Server; restore after 10 s and after 10 min (Mesh reconnect, Team routing).
5. Mixed versions: `N` and `N-1` peers (forward/backward compatibility per AGENTS.md §2).
6. Sleep/resume and screen lock with active remote panes.
7. Corrupted or locked SQLite, read-only data dir, full disk (graceful errors, no panic loops).
8. Expired/rotated credentials (gh token, SSH agent removed) while panes are running.
9. Soak: 8+ hours with agents running; watch for memory growth, handle leaks, and log growth.

## 3. Log and crash review

Scan daemon/runner/desktop logs and `tmate evolve` trial crash-stderr captures for panics, `unwrap` failures, repeated errors, retry
storms, and noisy logs that grow without bound. Every panic is at least P1.

## 4. Static risk scan

Cross-check code for known anti-patterns (AGENTS.md §6): blocking calls on the GPUI thread, busy-polling streams, fetching
data for hidden panels, unbounded channels/caches, missing timeouts on network/subprocess calls, and `unwrap()` on I/O or
IPC paths. Cite `path:line`.

### 4.1 协议分层检查（Three-Layer Protocol Audit: L0 / L1 / L2）

Whenever a release or change touches `crates/protocol`, `crates/mesh-sync`, `crates/client`, `apps/daemon`, `apps/runner`, or `apps/cli`, verify every item below (any violation is at least **P1**, breaking L0 compat is **P0**):

- [ ] **L0 零越层引用**：`crates/protocol/src/l0.rs` 及 Mesh/Runner L0 握手帧不得引用任何 L1/L2 业务类型（`ServerCapabilities`、`ServerRecord`、`DaemonStatus`、`VersionVector`、`ClientRequest` 等）；静态测试 `l0_module_never_references_l1_or_l2_business_types` 通过。
- [ ] **只增可选字段**：L0 消息仅允许新增带 `#[serde(default)]` 的可选字段，不得重命名、删除或更改已有字段类型；未知字段忽略、未知变体反序列化为 `Unknown` 并返回 `Unsupported`。
- [ ] **L0_VERSION 与范围协商**：双方广播 `l0_supported: [min, max]` 并通过 `negotiate_l0_version` 取最高共同版本；新能力优先走 `control_capabilities`；无交集时 UI/CLI 明确提示手动或 SSH 重装（永不静默失败）。
- [ ] **兼容窗口与 sunset 标记**：L0 兼容窗口 ≥ 12 个月或 ≥ 2 个 minor 版本（取更长者）；所有兼容 shim 均带 `COMPAT(sunset: ..., scope: l0, ...)` 标记。
- [ ] **Golden 快照与跨版本测试**：`crates/protocol/snapshots/l0/` 快照已同步更新，`l0_golden_snapshots` 与 `apps/daemon/tests/l0_cross_version.rs`（以及 CI `l0-cross-version`）全部通过。
- [ ] **Runner 重连兼容**：`tmate-runner` 的 `RunnerRequest::Hello` / 重连握手走 L0 长兼容协商（`runner_hello_reattaches_across_future_business_protocol_within_l0_window` 通过），`tmated` 跨 L1/L2 升级不丢终端。

### 4.2 发版前门禁（Pre-Tag Release Gate: L0 & Design Decisions）

Before cutting the first release of, or any release modifying, L0:

- [ ] **L0 快照归属审计**：逐一检查 `crates/protocol/snapshots/l0/*.json` 的每个字段名与常量名，确认反映真实长期架构归属（无临时概念或已退役组件名）。
- [ ] **升级验收两项必测**：(1) 升级后杀掉 `tmated` 再由客户端 auto-spawn 仍运行**新版本**；(2) **首次升级**失败时自动回滚到 `*.prev` 与 SQLite WAL 备份。
- [ ] **设计决策审计**：`git diff <last-tag>..HEAD -- docs/design/DECISIONS.md` 确认每条设计变更均有用户明确批准。

## 5. Report

Per finding: scenario → measured result vs. baseline/expectation → user impact → root cause (`path:line`) → concrete fix.
Priorities: **P0** data loss, crash, hang, or pane loss; **P1** regression > 10%, leak, or failed auto-recovery;
**P2** noisy logs, slow but correct recovery. Persist the backlog in session SQL todos plus a markdown copy.

## 6. Delivery, verification, and guards

- Hand off only approved items (spec file + short message; one commit per item; no push; trial in `--sandbox`).
- Verify by re-running the exact scenario and measurement that found the issue, and report before/after numbers.
- Every fixed regression gets an automated guard where feasible: a unit/static test, a CI timing/resource check, or an e2e
  test in `apps/daemon/tests/` (which already run with `sandbox_mode: true`). Propose new guards even when no fix is needed.
