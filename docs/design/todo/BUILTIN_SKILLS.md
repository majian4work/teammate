# Built-in Skills Distribution & Session-Scoped Injection Design

> **Superseded** by [`../SKILLS_DISTRIBUTION.md`](../SKILLS_DISTRIBUTION.md) (user-approved three-tier
> design, 2027-01-01). This earlier draft was never approved; kept for history only.

## 1. Vision & Core Principles

Teammate orchestrates coding agents across multiple servers (Windows / Linux / macOS) over a Peer-to-Peer Mesh. For those agents to effectively use `tmate` CLI, collaborate inside a **Team**, or safely run **Self-Evolve**, they need accurate, up-to-date operational skills—without polluting user Git repositories or silently modifying global user configs.

### Design Principles

1. **Zero Packaging Overhead & Strict Version Lockstep**:
   - Built-in skills are **embedded into binaries at compile time** (`include_str!`), never shipped as loose files in `.tar.gz`, `.zip`, `.deb`, or `.msi` bundles.
   - Any server bootstrapped via SSH (`crates/ssh-bootstrap`) or upgraded online (`tmated` self-managed in-place upgrade) automatically carries the exact skills matching its `tmate` CLI version.
2. **Session-Scoped Injection (Minimal Interference)**:
   - Skills are materialized per session into an ephemeral runtime directory (`<data_dir>/runtime/sessions/<session_id>/skills/`), containing **only** the skills relevant to that session's role.
   - Teammate **never** writes untracked `.agents/skills/` files into a user's Git workspace and **never** silently mutates `~/.copilot/skills/` or `~/.claude/skills/`.
3. **Orthogonal Granularity**:
   - Split skills by **injection lifecycle and responsibility**, not by fine-grained CLI subcommands, keeping default context overhead tiny while preventing cross-domain interference (e.g., ordinary coding sessions never see `self-evolve`).
4. **No Command Hijacking in Login Shells**:
   - Interactive Login Shells receive clean `TMATE_*` environment variables and `PATH` setup only. Users who manually invoke `copilot` / `claude` inside a Login Shell and want automatic discovery can opt in via an explicit `tmate skills link` command.

---

## 2. Built-in Skill Catalog (3 Orthogonal Skills + 1 Reserved Slot)

| Skill ID | Injection Scope | Default? | Responsibility |
| --- | --- | --- | --- |
| **`tmate`** | All Teammate-managed Agent sessions (and exposed via `$TMATE_SKILLS_DIR` in Login Shells) | **Yes** | Daily workbench & Mesh control: `tmate` CLI usage, hierarchical addressing (`server_id/wx/ty/pz`), inspecting servers/workspaces/sessions, sending commands & reading output from remote panes, `.tm/<alias>` server-local path aliases, and environment rules. |
| **`tmate-team`** | **Only** sessions belonging to a `Team` (`team_id.is_some()`) | No | Multi-agent Team collaboration: identity (`TMATE_TEAM_ID`, `TMATE_TEAM_ALIAS`), `@alias` / `@all` routing semantics, concise reporting etiquette, avoiding `@mention` ping-pong loops, and handing artifacts across cross-machine Team members. |
| **`self-evolve`** | **Only** dedicated Self-Evolve sessions launched in an isolated `self-evolve/<slug>` worktree | No | Teammate self-improvement workflow (migrated from `.agents/skills/self-evolve/SKILL.md` as single source of truth): strict crate dependency boundaries, `N`/`N-1` protocol compatibility, Preview vs. Sandbox trial with crash rollback, and PR preparation. |
| **`tmate-bot`** *(Reserved)* | **Only** automated scheduled/event-triggered Bot sessions | No | Non-interactive automation rules: idempotency, structured concise output, precheck exit codes, and avoiding interactive prompts. |

### Why 3 Orthogonal Skills?

- **Why keep cross-machine workflows inside `tmate`?** Everyday debugging frequently escalates from local editing to remote GPU/Linux verification via `tmate`. Keeping all core `tmate` CLI workflows in one concise `tmate` skill prevents agents from hesitating between overlapping skills.
- **Why isolate `tmate-team`?** Non-Team sessions should not waste context on `@alias` routing or Team Chat etiquette. Conversely, Team members need explicit guardrails against reply storms.
- **Why strictly isolate `self-evolve`?** Ordinary user project sessions must never confuse Teammate's internal architecture rules with the user's own repository.

---

## 3. Packaging & Materialization (`crates/skills`)

### 3.1 Single Source of Truth in Repository

Create a lightweight, zero-IO-dependency shared crate `crates/skills` (`tmate-skills`):

```text
crates/skills/
├── Cargo.toml
├── src/
│   └── lib.rs                # BuiltinSkill registry, SelectionContext, materialize helpers
└── builtin/
    ├── tmate/
    │   └── SKILL.md
    ├── tmate-team/
    │   └── SKILL.md
    └── self-evolve/
        └── SKILL.md          # Single source of truth (replaces duplicate prose)
```

> **Note for contributors developing Teammate itself**: Keep `.agents/skills/self-evolve/SKILL.md` either symlinked or verified in CI (`cargo test -p tmate-skills`) to stay in sync with `crates/skills/builtin/self-evolve/SKILL.md` so external agents working directly in this repo still discover it.

### 3.2 Embedded Registry API

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuiltinSkillId {
    Tmate,
    TmateTeam,
    SelfEvolve,
}

#[derive(Debug, Clone, Copy)]
pub struct BuiltinSkill {
    pub id: BuiltinSkillId,
    pub dir_name: &'static str,     // "tmate", "tmate-team", "self-evolve"
    pub content: &'static str,      // include_str!("../builtin/.../SKILL.md")
}

#[derive(Debug, Clone, Default)]
pub struct SessionSkillContext {
    pub is_team_member: bool,
    pub is_self_evolve: bool,
    /// Optional explicit overrides (add/disable specific skills).
    pub extra_skills: Vec<BuiltinSkillId>,
    pub disabled_skills: Vec<BuiltinSkillId>,
}

pub fn select_skills(ctx: &SessionSkillContext) -> Vec<BuiltinSkill>;
```

Selection rules:
- Always include `BuiltinSkillId::Tmate` (unless explicitly in `disabled_skills`).
- Include `BuiltinSkillId::TmateTeam` iff `ctx.is_team_member`.
- Include `BuiltinSkillId::SelfEvolve` iff `ctx.is_self_evolve`.

### 3.3 On-Disk Versioned Store

On `tmated` startup (and immediately after an online upgrade):
1. Compute a deterministic content hash (or use `FULL_VERSION` + short SHA-256 of embedded contents) as `<rev>`.
2. Materialize embedded skills idempotently to:
   - Linux/macOS: `~/.local/share/tmate/skills/<rev>/<dir_name>/SKILL.md`
   - Windows: `%LOCALAPPDATA%\tmate\skills\<rev>\<dir_name>\SKILL.md`
3. Update a `current` pointer/metadata file (`<data_dir>/skills/current.json`) and prune revisions older than `N-1` once no active session references them.
4. Files are written read-only (`0444` on Unix) to prevent accidental edits by agents.

---

## 4. Session-Scoped Skill Directory & Lifecycle

When `tmated` launches a session (`SessionRecord` with `session_id`):

1. **Resolve active skills** via `tmate_skills::select_skills(&ctx)`.
2. **Materialize session directory**:
   ```text
   <data_dir>/runtime/sessions/<session_id>/skills/
   ├── tmate/SKILL.md          -> link/copy from <data_dir>/skills/<rev>/tmate/SKILL.md
   └── tmate-team/SKILL.md     -> (present only if session belongs to a Team)
   ```
   - **Linking strategy**: Prefer hardlink (works on Windows without Developer Mode / admin symlink privileges and on Unix across same filesystem); fall back to file copy if across mount points.
3. **Pass directory path to `tmate-runner`** inside `RunnerSpawnRequest` (using `#[serde(default)]` for `N`/`N-1` compatibility) and environment variables.
4. **Cleanup**:
   - When a session terminates normally or is removed, `tmated` removes `<data_dir>/runtime/sessions/<session_id>/`.
   - On `tmated` startup, sweep any orphaned `runtime/sessions/*` directories whose `session_id` is no longer live.

---

## 5. Standard Session Environment Contract

Every PTY/Agent spawned by `tmated` via `tmate-runner` receives a consistent, non-intrusive set of environment variables:

| Environment Variable | Example Value | Purpose |
| --- | --- | --- |
| `TMATE_IPC` | `~/.local/share/tmate/tmated.sock` or `\\.\pipe\tmated` | Ensures `tmate` CLI talks to the exact daemon managing this session (including `--sandbox` trials). |
| `TMATE_SERVER_ID` | `dvt02` / `local` | Current server identifier. |
| `TMATE_WORKSPACE_ID` | `ws_01...` | Current workspace ID. |
| `TMATE_SESSION_ADDR` | `dvt02/w1/t2/p1` | Hierarchical address of this pane (`server_id/wx/ty/pz`). |
| `TMATE_TEAM_ID` | `team_01...` *(if in Team)* | Active Team ID (omitted when not in a Team). |
| `TMATE_TEAM_ALIAS` | `gpu-runner` *(if in Team)* | This member's `@alias` in the Team (omitted when not in a Team). |
| `TMATE_SKILLS_DIR` | `<data_dir>/runtime/sessions/<id>/skills` | Session-scoped skills directory containing only active skills. |
| `PATH` *(prepended)* | `<dir containing tmate>:$PATH` | Guarantees `tmate` is directly runnable without full path lookup. |

---

## 6. Per-Agent CLI Injection Matrix (`crates/agent-adapters`)

`crates/agent-adapters` owns translating `TMATE_SKILLS_DIR` into each agent CLI's native discovery mechanism without touching the user's repository or global home config:

| Agent / Runtime | Native Session-Scoped Injection | Fallback / Notes |
| --- | --- | --- |
| **Copilot CLI (`copilot`)** | Set `COPILOT_CUSTOM_INSTRUCTIONS_DIRS` / pass `--add-dir <TMATE_SKILLS_DIR>` (or Copilot CLI's native skills directory flag/env as supported by the probed version). | Also pass pointer in `-i` bootstrap prompt for Self-Evolve sessions. |
| **Claude Code (`claude`)** | Pass `--add-dir <TMATE_SKILLS_DIR>` so Claude can read `<TMATE_SKILLS_DIR>/*/SKILL.md` on demand without modifying `CLAUDE.md`. | Positional bootstrap prompt references the exact skill path for Self-Evolve / Team tasks. |
| **Codex (`codex`)** | Pass `--add-dir <TMATE_SKILLS_DIR>` (or Codex's native additional skills/context path flag) + `TMATE_SKILLS_DIR` env. | Positional prompt pointer if needed. |
| **OpenCode (`opencode`)** | Pass OpenCode's config/skills env var pointing at `<TMATE_SKILLS_DIR>` (scoped to the child process env only). | Zero edits to `~/.config/opencode/` or workspace config. |
| **Gemini CLI (`gemini`)** | Pass `--include-directories <TMATE_SKILLS_DIR>` + `TMATE_SKILLS_DIR` env. | `-i` bootstrap prompt pointer for Self-Evolve sessions. |
| **Dev Container (`devcontainer`)** | Bind-mount `<TMATE_SKILLS_DIR>` read-only into the container at `/tm/skills:ro` and set `TMATE_SKILLS_DIR=/tm/skills` inside the container. | Mirrors existing `/tm/<alias>:ro` security rule; never mounts host `~/.ssh` or full `<data_dir>`. |
| **Login Shell (`shell`)** | **Env-only**: inject `TMATE_*` env vars and prepend `tmate` binary dir to `PATH`. No shell aliases or command wrappers. | For CLIs that read an env var natively, skills work immediately when typed manually; otherwise user can run `tmate skills link`. |

### Opt-In CLI Commands (`apps/cli` — `tmate skills`)

For users who prefer manually running `copilot` / `claude` / `codex` / `opencode` inside a regular Login Shell (or outside Teammate):

```bash
tmate skills list                     # List embedded built-in skills, version, and local paths
tmate skills show <name>              # Print the exact SKILL.md content (useful for inspection/piping)
tmate skills link [--agent copilot|claude|codex|opencode|all]
                                      # Explicitly link ONLY the daily `tmate` skill into user-level
                                      # agent skill dir (e.g. ~/.copilot/skills/tmate)
tmate skills unlink [--agent ...]     # Cleanly remove links created by `tmate skills link`
```

> **Safety invariant**: `tmate skills link` **never** links `self-evolve` or `tmate-team` globally—only the daily `tmate` skill—so global sessions are never polluted with Self-Evolve or Team-specific rules.

---

## 7. Skill Content Guidelines

To keep token usage low and behavior reliable across all models:

1. **Concise YAML Frontmatter**:
   - Every `SKILL.md` starts with standard `name` + `description` frontmatter clearly stating *when* to invoke it.
2. **Dynamic Context via Env Vars, Not Hardcoded State**:
   - Skills instruct the agent to inspect `$TMATE_SESSION_ADDR`, `$TMATE_TEAM_ID`, and run `tmate status --json` / `tmate servers ls --json` / `tmate sessions ls --json` rather than baking mutable topology into the skill file.
3. **Structured Output Preference**:
   - Teach agents to pass `--json` to `tmate` read commands (`tmate servers ls --json`, `tmate sessions ls --json`) for reliable parsing.
4. **Clear Guardrails**:
   - `tmate`: never sync large model weights or Python venvs; use `.tm/<alias>` and server-local venvs; never edit `~/.ssh/config`.
   - `tmate-team`: never loop-mention another agent without a new concrete question or artifact; keep Team Chat replies concise and actionable.
   - `self-evolve`: enforce crate boundaries, `N`/`N-1` protocol compatibility, isolated worktree, Preview/Sandbox trial, and no auto-push/auto-merge.

---

## 8. Protocol & Compatibility

- `crates/protocol`:
  - Add optional `#[serde(default)] pub skill_policy: Option<SessionSkillPolicy>` to session spawn requests if clients need to override skill selection (e.g., disable built-in skills for a benchmarking session).
  - Older `N-1` clients omitting `skill_policy` automatically get default daemon selection (`tmate` + conditional `tmate-team` / `self-evolve`).
  - Older `N-1` `tmate-runner` processes simply inherit the standard `env` map already present in `RunnerSpawnRequest`—no breaking wire change required.

---

## 9. Phased Implementation Plan

### Phase 1: `crates/skills` Crate & Embedded Catalog
- Create `crates/skills` with `tmate`, `tmate-team`, and `self-evolve` `SKILL.md` files embedded via `include_str!`.
- Implement `select_skills`, versioned store materialization (`<data_dir>/skills/<rev>/`), session directory materialization (`<data_dir>/runtime/sessions/<id>/skills/`), and orphan cleanup.
- Add unit tests verifying selection rules, idempotent materialization, read-only permissions, and `.agents/skills/self-evolve/SKILL.md` parity.

### Phase 2: `tmated` & `crates/agent-adapters` Integration
- Call `materialize_builtin_skills` on `tmated` startup and post-upgrade.
- Materialize per-session skill directory before spawning `tmate-runner` and inject `TMATE_*` env vars + `PATH`.
- Wire per-agent CLI flags/env in `crates/agent-adapters` and `/tm/skills:ro` mount in `crates/devcontainer`.
- Clean up session skill directory on session stop/remove and sweep orphans on daemon startup.

### Phase 3: `tmate skills` CLI Commands
- Add `tmate skills list | show | link | unlink` to `apps/cli`.
- Enforce that `link` only exposes the daily `tmate` skill (never `self-evolve` or `tmate-team`).

### Phase 4: Verification & End-to-End Testing
- E2E test in `apps/daemon/tests/`:
  1. Regular session receives only `tmate` in `TMATE_SKILLS_DIR`.
  2. Team session receives `tmate` + `tmate-team` plus `TMATE_TEAM_ID` / `TMATE_TEAM_ALIAS`.
  3. Self-Evolve session receives `tmate` + `self-evolve`.
  4. Stopping the session removes its runtime skill directory.
- Verify `cargo fmt --check`, `cargo clippy -D warnings`, and full workspace tests on Windows and Linux.
