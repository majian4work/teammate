# TODO: Local Privacy-Preserving Telemetry, Hook Observability & RSI Self-Evolve Loop

Status: **In Progress (Layer 1 Done; Layer 2–4 Planned)**

## Goal

Close the two missing halves of Teammate's self-evolving workbench:

1. **Immediate Visibility**: Make invisible background mechanisms (Agent Hooks, context injection, embedded MCP server, lazy Mesh freshness) directly observable in the UI so users immediately know whether hooks are alive or silently broken.
2. **Engineering RSI (Recursive Self-Improvement)**: Feed strictly local, privacy-safe, structured behavioral telemetry into Teammate's existing `Self-Evolve` workflow (`isolated worktree → Preview / --sandbox trial → human-reviewed PR`) so the Self-Improve agent can automatically detect silent bugs, surface UX friction, and extract recurring user workflows into new Skills, shortcuts, or features.

## Privacy, Performance & Stability Hard Rules (Non-Negotiable)

- **Default OFF (Opt-In via `Settings → Labs`)**: This is an advanced capability and MUST be **OFF by default**. Zero background polling, zero disk writes, and zero extra UI clutter unless the user explicitly enables it in `Settings → Labs`.
- **Lightweight, Fast & Rock-Solid**:
  - Zero background threads or polling timers; strictly on-demand fetch when viewing `Debug` or invoking `tmate diagnostics` / MCP.
  - Panic-free hot path (recover poisoned locks with `unwrap_or_else(|e| e.into_inner())`, never block or fail Hook/MCP requests due to diagnostics).
- **100% Local-Only**: Telemetry is stored exclusively in the local `tmated` SQLite database and in-memory ring buffer. **Never uploaded, never synced over Mesh, never sent to any external service.**
- **Allowlisted Metadata Only (Type-Level Enforcement)**:
  - **ALLOWED**: timestamps, `server_id`, `session_id`, `agent_kind` (`copilot` / `claude` / `codex` / `gemini` / `opencode`), `event_kind` (`TurnStarted`, `ToolStarted`, ...), `tool_name` (tool identifier only, e.g. `tmate_list_panes`), `mcp_method`, `injected_context: bool`, `scenario_tag` (e.g. `bootstrap`, `self_evolve`, `lazy_mesh`), `duration_ms`, `ok: bool`, `error_code`, coarse `ui_action` enum (e.g. `modal_quick_dismiss`, `tab_switch`), and sanitized command/workflow skeletons.
  - **FORBIDDEN (NEVER RECORDED)**: prompt text, assistant output, file contents, tool arguments/outputs, environment variables, credentials/tokens, absolute user file paths outside normalized workspace IDs, or arbitrary raw JSON payloads.
- **Bounded Retention & User Control**:
  - Automatic ring-buffer pruning (max 7 days / 5,000 rows in SQLite; max 200 recent events in memory).
  - Explicit **Enable/Disable toggle** and **Clear Local Telemetry** button in `Self-Improve & Debug → Debug`.
- **Human-in-the-Loop RSI**:
  - Self-Improve agents may inspect aggregated local diagnostics and propose/implement fixes inside an isolated `self-evolve/<slug>` worktree, verified in `--sandbox` / Preview Build. They **never** silently mutate `main`, auto-push, or auto-merge.

---

## Phased Architecture

### Layer 1: Live Hook & MCP Observability (Visibility First)

Make Hook and MCP execution immediately transparent with zero storage migration risk.

- **Daemon (`apps/daemon/src/agent_control.rs`)**:
  - Add a bounded in-memory ring buffer (`VecDeque<AgentDiagnosticEvent>`, capacity 200) and per-session hook health counters (`last_hook_at`, `hook_count`, `injected_count`, `mcp_call_count`, `error_count`) inside `AgentControlRuntime`.
  - Record every `/agent-hook` event (including parse failures / unknown events as `ok: false, error_code`) and every `/mcp` JSON-RPC call (`method`, `tool_name`, `duration_ms`, `ok`, `error_code`).
  - Detect **Silent Hook Warnings**: any running local session whose `runtime` or `detected_agent` is a hook-capable agent (`copilot` / `claude` / `codex` / `gemini` / `opencode`) that has been running for `> 30s` with `hook_count == 0`.
- **Protocol (`crates/protocol` + `crates/tmate-client`)**:
  - Add `ClientRequest::GetAgentDiagnostics` and `ClientResponse::AgentDiagnostics(AgentDiagnosticsSnapshot)` (all new struct fields `#[serde(default)]` for `N`/`N-1` rolling compatibility).
- **Desktop UI (`apps/desktop/src/views.rs` → `Self-Improve & Debug → Debug`)**:
  - Add an **Agent Hooks & MCP Health** card showing:
    - Summary metrics: Hook endpoint status, total hooks received, context injections, MCP calls, errors.
    - Per-session Hook Health rows (`Connected` green / `Silent >30s` amber warning / `No Hooks` muted) with last event timestamp and counts.
    - Recent sanitized Hook & MCP event stream (newest first, strictly metadata-only).
- **CLI (`apps/cli`)**:
  - Add `tmate diagnostics` (prints live Hook/MCP health & recent events).

### Layer 2: Persistent Local Telemetry Ring-Buffer (SQLite)

Persist sanitized behavioral signals across daemon restarts so RSI analysis can look back over days of real usage.

- **Storage (`crates/storage`)**:
  - Expand-Contract migration adding `local_telemetry_events` (`id`, `ts`, `category`, `kind`, `agent_kind`, `session_id`, `tool_name`, `duration_ms`, `ok`, `error_code`, `meta_tag`).
  - Auto-prune on write/startup to enforce retention ceiling (7 days / 5,000 rows).
- **Signal Categories**:
  - `hook`: lifecycle events, parse failures, silent-hook alerts, injection triggers.
  - `mcp`: tool invocations, latency buckets, error codes.
  - `mesh`: peer disconnects, reconnect bursts, RPC timeouts.
  - `perf`: **zero-overhead threshold-only performance regression signals** — only recorded when a threshold is breached:
    - `perf_slow_startup` (`initial_snapshot_ms > 500ms`),
    - `perf_slow_rpc` (any IPC/runner call `duration_ms > 150ms`),
    - `perf_idle_cpu_high` (coarse 60s daemon CPU sample > 5% during idle, tagged with top RPC frequency to immediately catch busy-poll loops like `ReadTerminal`),
    - `perf_ui_stall` (main UI thread stall > 200ms).
  - `ui_friction`: high-signal UX friction markers (modal opened and dismissed via `Esc` within 1.5s, repeated back-and-forth tab switches, failed client actions).
- **Privacy Controls**:
  - `local_telemetry_enabled` setting + `ClearLocalTelemetry` RPC and button in `Debug`.

### Layer 3: Self-Improve Diagnostics MCP Tool & Pattern Miner

Turn raw local telemetry into structured, actionable intelligence for the Self-Improve agent.

- **Aggregator (`apps/daemon/src/diagnostics.rs`)**:
  - Compute a compact JSON diagnostic report over a configurable window (default 7 days):
    1. **Silent / Broken Hooks**: agents running without hooks, top hook parse errors (catches upstream CLI schema changes immediately).
    2. **Top Errors & Latency Outliers**: top `error_code` frequencies and slow MCP/daemon/Mesh operations.
    3. **UX Friction Hotspots**: most frequently quick-cancelled modals, error-prone actions, reconnect churn.
    4. **Repeated Workflow Patterns**: frequent N-gram action sequences (e.g., switch to peer X → run verify → open diff) that are candidates for new built-in Skills, quick buttons, or Bot rules.
- **MCP Tool (`apps/daemon/src/agent_control.rs`)**:
  - Expose read-only `tmate_inspect_diagnostics(window_hours?)` so any authorized Self-Improve session can pull the aggregated report directly via MCP.
- **Scenario Bootstrap Integration**:
  - In `claim_first_turn_bootstrap`, when launching a **Self-Evolve** session, include a 1-line hint that `tmate_inspect_diagnostics` is available for evidence-based bug hunting and UX improvement.

### Layer 4: Closed-Loop RSI Proposals (Human-in-the-Loop)

Make self-improvement one click away inside Teammate itself.

- **UI (`Self-Improve & Debug → Self-Improve`)**:
  - Add **"Analyze Local Diagnostics"** button that launches a Self-Improve agent session in an isolated `self-evolve/rsi-<date>` worktree pre-prompted to call `tmate_inspect_diagnostics` and categorize findings into:
    1. **Silent Bugs / Regressions** (e.g. broken agent hook schema, failing MCP tool)
    2. **UX Polish** (latency spikes, friction hotspots)
    3. **New Skills / Automation** (extracted from repeated user workflows)
  - User picks which proposal(s) to implement → agent edits in worktree → trials via Preview Build / `--sandbox` → opens GitHub PR for review.

---

## Verification Plan

- **Layer 1**: E2E daemon test verifying `/agent-hook` + `/mcp` populate `GetAgentDiagnostics`, silent-hook warning triggers for unhooked running agent sessions, and zero prompt/arg text appears in any diagnostic field; UI renders the health card cleanly in `Debug`.
- **Layer 2**: Storage migration + ring-buffer pruning unit tests + `ClearLocalTelemetry` + disable-toggle tests.
- **Layer 3**: Aggregator unit tests (silent hooks, top errors, N-gram pattern extraction) + E2E MCP `tmate_inspect_diagnostics` test.
- **Layer 4**: End-to-end Self-Improve dogfooding run generating a real diagnostic proposal inside an isolated worktree.
