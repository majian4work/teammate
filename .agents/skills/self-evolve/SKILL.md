---
name: self-evolve
description: Built-in Teammate self-improvement workflow. Guides agents through cloning/fetching into an isolated worktree, implementing changes within crate boundaries, running tests, launching a safe Preview or Sandbox trial with crash rollback, and preparing a GitHub PR.
---

# Teammate Self-Evolve Skill

When invoked from **Improve Teammate…** (or `tmate evolve "<idea>"`), follow this workflow strictly:

1. **Read Repository Rules First**
   - Read root `AGENTS.md` and `docs/design/PROJECT_PLAN.md` to confirm crate boundaries, protocol `N`/`N-1` compatibility, and UI guidelines.
   - Confirm you are operating inside an isolated worktree on branch `self-evolve/<slug>` — never edit an installed binary or the primary `main` checkout directly.

2. **Classify the Change Scope**
   - **UI / CLI-only (`apps/desktop`, `crates/i18n`, `apps/cli`)**: Safe to trial as a **Preview Build** connected to the live local `tmated`.
   - **Protocol / Daemon / Storage (`crates/protocol`, `crates/storage`, `crates/mesh-*`, `apps/daemon`, `apps/runner`)**: MUST trial against an **Isolated Sandbox `tmated`** (`tmated --sandbox --data-dir <tmp>`) so live panes and SQLite state can never be corrupted.

3. **Implement Cleanly**
   - Keep `crates/domain` pure and free of IO/UI dependencies.
   - Add all new user-facing copy to `crates/i18n` (`en` default + `zh-CN`).
   - In `apps/desktop`, use only `cx.theme()` semantic tokens and `gpui-kit` components (zero raw hex colors, zero WebView/Chromium).
   - Add unit or integration tests covering the new behavior.

4. **Verify Before Trial**
   - Run `cargo fmt --all -- --check`.
   - Run `cargo test --workspace --exclude tmate-desktop` (and `cargo test -p tmate-desktop` when GUI headers are available).
   - Run `cargo clippy` on touched crates with zero warnings.

5. **Safe Trial & Crash Feedback Loop**
   - Build the candidate binary (`cargo build -p tmate-desktop` or `cargo build -p tmated -p tmate`).
   - Launch via `tmate evolve trial` (UI-only Preview Build) or `tmate evolve sandbox-trial` (isolated `--sandbox` daemon trial with WAL DB snapshot). If the candidate panics or fails its health probe, capture stderr/panic backtrace, restore the stable build immediately, diagnose, fix, and re-verify.

6. **Prepare Reviewable PR (Never Auto-Merge)**
   - **Design Change Gate**: Check whether the PR changes component ownership/responsibility or introduces a long-lived wire concept. If yes, confirm explicit user approval was obtained beforehand and link the `docs/design/DECISIONS.md` entry.
   - Before proposing a PR that touches `crates/protocol`, `crates/mesh-sync`, `crates/client`, `apps/daemon`, `apps/runner`, or `apps/cli`, run the **协议分层检查（L0 / L1 / L2）**:
     - L0 (`crates/protocol/src/l0.rs` & Mesh/Runner L0 frames) does NOT reference L1/L2 types (`l0_module_never_references_l1_or_l2_business_types` passes).
     - L0 changes only add optional `#[serde(default)]` fields (never rename/remove/retype); new capabilities use `control_capabilities`.
     - `L0_VERSION` / `l0_supported: [min, max]` range negotiation is intact and shims carry `COMPAT(sunset: ..., scope: l0, ...)` (`>= 12 months / >= 2 minor releases`).
     - Golden snapshots (`crates/protocol/snapshots/l0/`) and cross-version tests (`l0_golden_snapshots`, `l0_cross_version`, `runner_hello_reattaches_across_future_business_protocol_within_l0_window`) are updated and green.
   - Summarize the Motivation, Changed Crates, Verification Output, and Trial Mode (`Preview Build` vs `Sandbox`), and complete the PR template's Design & L0 checklists.
   - **PR Title Prefix (Required)**: Every self-evolve PR title MUST start with `[Self-Improve] ` (e.g., `[Self-Improve] Fix sidebar scroll padding`). Pass it explicitly via `gh pr create --title "[Self-Improve] ..."` (enforced by CI for `self-evolve/*` branches).
   - Wait for explicit user confirmation before pushing `self-evolve/<slug>` and running `gh pr create`.
