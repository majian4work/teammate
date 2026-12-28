# TODO: Self-Evolve Crash Loop, UI Polish & Ecosystem Extensions

Status: **Not Implemented / Partially Implemented**

Items consolidated from `PROJECT_PLAN.md` and `UI_DESIGN_SPEC.md` that are not yet built:

---

## 1. Self-Evolve Automated Crash-Feedback Loop (`crates/self-evolve`, `apps/cli`)

- **Current**: Isolated `self-evolve/<slug>` worktree creation, UI-only vs. daemon/protocol diff classification, Preview Build and `--sandbox` trial planning/launching (`tmate evolve trial` / `tmate evolve sandbox-trial`), and `tmated` self-managed in-place upgrade + `*.prev` rollback exist.
- **Pending**:
  - Automatically capture candidate binary startup panic / non-zero exit stderr during trial launch.
  - Restore the stable binary immediately and feed the captured crash diagnostic back into the active Self-Evolve agent session for automated diagnosis and fix.
  - One-click **`Revert to Stable`**, **`Adopt Locally`**, and **`Open PR…`** banner actions inside the Preview Build window.

## 2. Desktop UI Polish (`apps/desktop`)

- **`DockArea` layout serialization**: Persist and restore split ratios, open preview tabs, and panel widths across desktop restarts and upgrades.
- **Narrow-window responsive polish (`< 1000px`)**: Overlay/swap Preview Split cleanly with the primary terminal pane when the window is narrow.
- **Native HTML preview parity**: Complete `Rendered | Source` toggle and external browser `Link` handoff for `.html` benchmark/report previews in the side-by-side Preview Split.
- **Multi-repo inline Diff comments**: Complete the end-to-end `+` line-comment → active agent prompt injection loop.

## 3. Ecosystem Extensions (Future Phase)

- **External Event Connectors**: Reference scripts / webhooks consuming `tmate events --json` for Slack, Feishu, Telegram, and Jira notifications.
- **Pluggable DAG Workflow Engine**: Extend `crates/automation` `WorkflowEngine` trait beyond sequential multi-host pipelines + optional HMAC-verified local Webhook trigger.
- **Additional Forges**: GitLab and Gitea adapters behind `crates/forge`.
- **Optional E2EE Client-to-Client `.env` / Secret Sync**: Encrypted peer sync for sensitive environment overrides without plaintext storage on intermediate servers.
