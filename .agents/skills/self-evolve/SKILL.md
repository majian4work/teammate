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
   - **UI / CLI-only (`crates/ui`, `apps/desktop`, `crates/i18n`, `apps/tmate`)**: Safe to trial as a **Preview Build** connected to the live local `teammated`.
   - **Protocol / Daemon / Storage (`crates/protocol`, `crates/storage`, `crates/server-core`, `crates/mesh-*`, `apps/teammated`, `apps/runner`)**: MUST trial against an **Isolated Sandbox `teammated`** (`teammated --sandbox --data-dir <tmp>`) so live sessions and SQLite state can never be corrupted.

3. **Implement Cleanly**
   - Keep `crates/domain` pure and free of IO/UI dependencies.
   - Add all new user-facing copy to `crates/i18n` (`en` default + `zh-CN`).
   - In `crates/ui`, use only `cx.theme()` semantic tokens and `gpui-kit` components (zero raw hex colors, zero WebView/Chromium).
   - Add unit or integration tests covering the new behavior.

4. **Verify Before Trial**
   - Run `cargo fmt --all -- --check`.
   - Run `cargo test --workspace --exclude teammate-ui --exclude teammate-desktop` (and `cargo test -p teammate-ui` when GUI headers are available).
   - Run `cargo clippy` on touched crates with zero warnings.

5. **Safe Trial & Crash Feedback Loop**
   - Build the candidate binary (`cargo build -p teammate-desktop` or `cargo build -p teammated -p tmate`).
   - Launch via `teammate-supervisor` trial mode. If the candidate panics or fails its health probe, capture stderr/panic backtrace, restore the stable build immediately, diagnose, fix, and re-verify.

6. **Prepare Reviewable PR (Never Auto-Merge)**
   - Summarize the Motivation, Changed Crates, Verification Output, and Trial Mode (`Preview Build` vs `Sandbox`).
   - Wait for explicit user confirmation before pushing `self-evolve/<slug>` and running `gh pr create`.
