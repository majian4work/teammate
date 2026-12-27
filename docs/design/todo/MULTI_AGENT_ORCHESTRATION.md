# TODO: Multi-Agent Hooks, Status, Context Injection & Remote Orchestration

Status: **Layer 1 (Hooks & Context Injection) + Layer 2 (Loopback MCP Server) + Layer 3 Labs Toggle Implemented & Verified**

Goal: Enable Teammate (`tmated` + `tmate-desktop`) to observe live status, intercept approvals, inject dynamic context, and orchestrate multi-machine collaboration across mainstream coding CLI agents **without breaking each agent's native TUI** — while placing optional structured **ACP** views behind **Settings → Labs** for safe evaluation.

---

## 1. Verified Capability Matrix (5 Mainstream Coding Agents)

| Agent | Native Lifecycle Hooks & Live Status | Dynamic Context Injection | Remote / Programmatic Control | Non-Invasive Host Wiring & Gotchas |
|---|---|---|---|---|
| **GitHub Copilot CLI** | Command & **HTTP hooks** (`sessionStart`, `userPromptSubmitted`, `preToolUse`, `postToolUse`, `agentStop`, `sessionEnd`) + full Claude Code event-name compatibility (`SessionStart`, `UserPromptSubmit`, `PreToolUse`, `PostToolUse`, `Stop`, `PermissionRequest`). | Hook response `additionalContext` on `userPromptSubmitted` / `postToolUse`. | Native **ACP** (JSON-RPC: prompts, cancel, `session/set_config_option`, permission callbacks) + **MCP**. | Set `COPILOT_HOOK_ALLOW_LOCALHOST=1` (and `COPILOT_HOOK_ALLOW_HTTP_AUTH_HOOKS=1` for loopback `http://` pre-tool/approval hooks). Hook files live in `$COPILOT_HOME/hooks/*.json` or `settings.json`. |
| **Claude Code** | Command & **HTTP hooks**: `SessionStart`, `UserPromptSubmit`, `PreToolUse`, `PermissionRequest`, `PostToolUse`, `Notification`, `Stop`. ([docs](https://code.claude.com/docs/en/hooks)) | Hook `additionalContext`; CLI `--append-system-prompt` / `--append-system-prompt-file`. ([cli](https://code.claude.com/docs/en/cli-reference)) | `claude -p --output-format stream-json`; Agent SDK (`interrupt()`, `canUseTool`); **MCP**. ([headless](https://code.claude.com/docs/en/headless)) | Pass `--settings <file-or-json>` and `--mcp-config <file-or-json>` per launch — zero repo edits! **Gotcha**: never pass `--bare` when hooks are needed (it disables hooks even via `--settings`). |
| **OpenAI Codex CLI** | **Full lifecycle hooks**: `SessionStart`, `UserPromptSubmit`, `PreToolUse`, `PermissionRequest`, `PostToolUse`, `Stop` (command & MCP-tool handlers). ([hooks](https://developers.openai.com/codex/hooks/)) | `hookSpecificOutput.additionalContext` (developer context); `app-server` also supports `thread/inject_items` without starting a user turn. ([app-server](https://developers.openai.com/codex/app-server/)) | `codex app-server` bidirectional JSON-RPC over stdio (`thread/start`, `turn/start`, `turn/steer`, `turn/interrupt`, approval callbacks); `codex exec --json`; **MCP**. | `-c` supplies per-run config overrides. **Gotcha**: overriding `CODEX_HOME` also moves auth/state; non-managed hooks require trusted workspace. |
| **Gemini CLI** | Command hooks: `SessionStart`, `BeforeAgent`, `AfterAgent`, `BeforeModel`, `AfterModel`, `BeforeTool`, `AfterTool`, `Notification` (advisory only). ([hooks](https://geminicli.com/docs/hooks/)) | `BeforeAgent` / `AfterTool` `hookSpecificOutput.additionalContext`. **Gotcha**: `SessionStart` context is inserted as a visible first history turn, not hidden developer context. | Native **ACP** (`--acp`; deprecated `--experimental-acp` — version-detect); `--output-format stream-json`; **MCP**. ([acp](https://agentclientprotocol.com/protocol/prompt-turn)) | Hooks configured via settings or extension; project hooks may require folder trust. |
| **OpenCode** | Server plugins (lifecycle hooks & events) + **ACP** streaming (thought/message chunks, tool state). ([plugins](https://opencode.ai/docs/build/plugins/server/)) | ACP text blocks with `audience: ["assistant"]` inject hidden model context outside user prompt; server plugin transforms. ([acp](https://opencode.ai/docs/cli/acp/)) | `opencode acp` (JSON-RPC over child-process stdio: `session/prompt`, `session/cancel`, allow-once/always/reject); experimental HTTP API; **MCP**. | `opencode acp` starts a private child server (no exposed port). Plugins load from `.opencode/plugins/` or config. |

### Protocol Positioning Summary (`ACP` vs `A2A` vs `MCP` vs `Hooks`)

- **Hooks**: Keep the agent's native TUI intact while giving Teammate deterministic status, approval interception, and invisible `additionalContext` injection. **Best primary path for TUI-first Teammate.**
- **MCP**: Universal across all 5 agents for giving agents Teammate-native cross-machine tools (`tmate_team_post`, `tmate_read_pane`, etc.).
- **ACP**: Closest thing to a full programmatic control protocol for local coding agents, **but replaces the agent's TUI** (host must render the UI). Ideal as an **optional structured GPUI view** in Phase 3.
- **A2A**: Remote service-to-service agent delegation (`AgentCard` + HTTP/SSE tasks). Not suited for local CLI workbench control; only relevant later if Teams bridges to external cloud/enterprise agents.

---

## 2. Teammate Unified 3-Layer Agent Control Plane

### Layer 1: Unified Loopback Hook Ingress (`tmated`)

Reuse `tmated`'s existing loopback HTTP server (`127.0.0.1:<ephemeral>`, already proven by `__tmate_env_sync` with `--noproxy '*'`), authenticated per-pane via `TMATE_SESSION_ID` + `TMATE_HOOK_TOKEN` env vars injected by `tmate-runner`.

- **HTTP-native agents** (Copilot CLI, Claude Code): point hooks directly at `http://127.0.0.1:<port>/agent-hook?session=<id>` (zero process fork!).
- **Command-only hook agents** (Codex CLI, Gemini CLI): invoke ultra-fast `tmate hook-emit --agent <kind>` (or `curl --noproxy '*'`) that forwards stdin JSON to the same loopback endpoint.
- **Canonical Internal Event Model** (`crates/protocol` / `crates/domain`):
  1. `SessionStarted { session_id, agent_kind, agent_session_id, model }`
  2. `TurnStarted { session_id, prompt_preview }` → UI marks Pane/Workspace as **Thinking / Running**
  3. `ToolStarted { session_id, tool_name, summary }` → UI shows subtle active tool status
  4. `ApprovalRequested { session_id, tool_name, args_summary }` → blocks hook briefly (or routes to **Needs You** queue) and returns `allow` / `deny` / `ask`
  5. `TurnCompleted { session_id, stop_reason, last_output_excerpt }` →
     - UI marks Pane as **Completed (Unread)** if unfocused (directly powers `VISUAL_CRAFT_ROADMAP.md` §2 Attention Flow!)
     - **Replaces the fragile 2-second PTY quiet-timeout heuristic in `apps/daemon/src/team.rs`** so Team Chat FIFO queue dequeues immediately and accurately on turn completion!
  6. `SessionEnded { session_id }`
- **Dynamic Context Injection (`additionalContext`)**:
  - `tmated` maintains a per-session `pending_context_queue` (e.g., unread Team Chat `@mentions`, cross-machine file/handoff notifications, user-pinned notes).
  - On `TurnStarted` (`UserPromptSubmit` / `BeforeAgent`) or `PostToolUse`, the hook endpoint drains the queue and returns it in the agent's native `additionalContext` JSON shape — zero pollution of the user's terminal prompt.

### Layer 2: Embedded Loopback MCP Server (`tmated`)

Expose a lightweight loopback MCP server inside `tmated` (auto-wired via `--mcp-config` / per-agent MCP config) offering 4 cross-server primitives:
- `tmate_list_panes()` — discover live `server/w/t/p` addresses and their status across the Mesh.
- `tmate_read_pane(addr, lines)` — read clean terminal tail of a peer pane on any machine.
- `tmate_team_post(team_id, body)` — post to Team Chat / trigger `@mention` chains with built-in hop guard.
- `tmate_dispatch_pane(addr, prompt)` — enqueue a prompt to another pane (subject to Team approval policy).

### Layer 3: Hybrid Execution Modes — Labs Experimental (`Settings → Labs`)

- **Track A (Default — Native TUI + Hook + MCP)**: Every agent runs in `tmate-runner` PTY so users keep 100% of native TUI fidelity, shortcuts, and rendering, while `tmated` gets deterministic status, `Needs You` approvals, context injection, and reliable multi-agent turn handoffs.
- **Track B (Labs Opt-In — ACP / `codex app-server` Structured Panes)**: Gated behind **Settings → Labs → Structured Agent View (ACP)** (`labs_acp_view_enabled`, OFF by default) so users can evaluate native GPUI structured transcript/card views alongside classic PTY terminal tabs without risking native TUI ergonomics.
- **A2A (Out of Scope for Local Workbench)**: Google's Agent2Agent (`A2A`) protocol targets remote service-to-service delegation (`AgentCard` + HTTP/SSE tasks) rather than local CLI workbench control; deferred unless Teams later bridges to external cloud/enterprise agent services.

---

## 3. Phased Implementation Plan

1. **Phase 1 (Layer 1 — P0): Loopback Hook Ingress + Exact Turn/Status Events**
   - Add `/agent-hook` on `tmated`'s loopback control HTTP server + `tmate hook-emit` zero-proxy CLI subcommand.
   - Wire non-invasive launch configs in `crates/agent-adapters` for **Copilot CLI** (`COPILOT_HOOK_ALLOW_LOCALHOST=1`), **Claude Code** (`--settings <temp.json>`), **Codex CLI** (`-c` / command hooks), **Gemini CLI** (`BeforeAgent` / `AfterAgent` command hooks), and **OpenCode**.
   - Feed `TurnStarted` / `ToolStarted` / `ApprovalRequested` / `TurnCompleted` into `SessionStatus`, Sidebar/Tab attention dots, and `team.rs` dispatch completion (eliminating the 2s quiet-timeout guess).
2. **Phase 2 (Layer 1 — P1): Native Adapters & Dynamic `additionalContext` Queue**
   - Add `RuntimeKind::ClaudeCode`, `RuntimeKind::CodexCli`, `RuntimeKind::GeminiCli` to `crates/domain`, `crates/ssh-bootstrap` live probing, and `crates/agent-adapters`.
   - Implement per-session `pending_context_queue` drained via hook `additionalContext` on every turn (`EnqueueSessionContext` IPC + `tmate sessions inject-context`).
3. **Phase 3 (Layer 2 — P2): Embedded Loopback MCP Server (`POST /mcp`)**
   - Expose JSON-RPC 2.0 MCP tools (`tmate_list_panes`, `tmate_read_pane`, `tmate_team_post`, `tmate_dispatch_pane`) directly from `tmated` so any agent can natively coordinate across Mesh peers.
4. **Phase 4 (Layer 3 — Labs Experimental): Optional ACP / `codex app-server` Structured View**
   - Add `Settings → Labs → Structured Agent View (ACP)` toggle (`labs_acp_view_enabled`) and prototype native GPUI structured agent card view behind Labs.
5. **Phase 5 (Scenario-Aware Dynamic Injection, Zero-Noise Lazy Mesh & UI Live Status)**
   - **Dynamic Scenario Injection (first-turn bootstrap)**:
     - Daily sessions receive a concise 1-line interop hint (`server/w/t/p` + pull-on-demand `tmate_list_servers` / `tmate_list_panes`).
     - Self-Evolve sessions dynamically receive crate-boundary & sandbox-trial rules only when in Self-Evolve mode.
     - Handoff workspaces with `HANDOFF.md` automatically inject handoff context on the first turn.
   - **Zero-Noise Pull-First Mesh Awareness**:
     - Never broadcast Mesh topology changes to idle/single-machine coding agents.
     - Add `tmate_list_servers` MCP tool for pull-on-demand live Mesh inspection.
     - Lazily inject a 1-line live peer status snapshot on `TurnStarted` **only** when the user prompt explicitly mentions a remote Mesh server.
   - **UI Live Agent Status & "Needs You" Attention Flow**:
     - Sidebar workspace/session rows display restrained live micro-status (`Needs You` / active tool name / unread dot).
     - Terminal tabs show live status tooltips (`Running <tool>`, `Waiting for approval`, `Completed (unread)`).
     - Add a restrained **"Needs You"** quick-jump pill (only visible when attention items > 0) prioritizing `NeedsApproval` over `unread_completed`.
   - **Future Backlog (Tracked)**:
     - Cross-machine `PreToolUse` approval forwarding (`ask` → local Desktop approval card).
     - Hook-driven multi-agent pipeline handoffs (`TurnCompleted` on peer → `additionalContext` on reviewer).
     - Automatic turn-completion memory distillation into SQLite FTS5 / Hindsight MCP.

