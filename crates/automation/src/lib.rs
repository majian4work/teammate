//! Bots, declarative rules, low-cost `Precheck` gates, anti-loop guardrails,
//! single-owner Mesh deduplication keys, and pluggable extension traits.

use chrono::Utc;
use std::path::Path;
use std::process::Command;
use teammate_domain::{BotRule, BotRun, BotRunStatus, new_id};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AutomationError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("precheck failed to execute: {0}")]
    PrecheckSpawn(String),
}

/// Extension hooks reserving external triggers, actions, and optional DAG workflow engines.
pub trait TriggerProvider: Send + Sync {
    fn trigger_kind(&self) -> &'static str;
}

pub trait ActionProvider: Send + Sync {
    fn action_kind(&self) -> &'static str;
}

pub trait WorkflowEngine: Send + Sync {
    fn engine_name(&self) -> &'static str;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrecheckOutcome {
    pub passed: bool,
    pub exit_code: i32,
    pub stdout: String,
}

/// Build a deterministic Mesh-wide deduplication key so an event/cron slot fires strictly once.
pub fn build_idempotency_key(rule_id: &str, trigger_slot: &str) -> String {
    format!("{rule_id}:{trigger_slot}")
}

/// Run a deterministic low-cost `Precheck` shell command before spending any Agent/LLM quota.
/// Exit `0` allows the Bot to proceed; non-zero cleanly skips the run.
pub fn run_precheck(command: &str, working_dir: &Path) -> Result<PrecheckOutcome, AutomationError> {
    let output = if cfg!(windows) {
        Command::new("powershell")
            .args(["-NoProfile", "-Command", command])
            .current_dir(working_dir)
            .output()
    } else {
        Command::new("sh")
            .args(["-c", command])
            .current_dir(working_dir)
            .output()
    }
    .map_err(|e| AutomationError::PrecheckSpawn(e.to_string()))?;

    let exit_code = output.status.code().unwrap_or(-1);
    Ok(PrecheckOutcome {
        passed: exit_code == 0,
        exit_code,
        stdout: String::from_utf8_lossy(&output.stdout).trim().to_string(),
    })
}

/// Evaluate a Bot rule (optionally bypassing `Precheck` for manual `Run now` invocations).
pub fn evaluate_bot_rule(
    rule: &BotRule,
    owner_node_id: &str,
    trigger_slot: &str,
    working_dir: &Path,
    bypass_precheck: bool,
) -> Result<BotRun, AutomationError> {
    let idempotency_key = build_idempotency_key(&rule.id, trigger_slot);
    if !bypass_precheck
        && let Some(cmd) = rule.precheck_command.as_deref()
        && !cmd.trim().is_empty()
    {
        let check = run_precheck(cmd, working_dir)?;
        if !check.passed {
            return Ok(BotRun {
                id: new_id("run"),
                rule_id: rule.id.clone(),
                idempotency_key,
                owner_node_id: owner_node_id.to_string(),
                status: BotRunStatus::SkippedPrecheck,
                summary: format!("Precheck exited with code {}; agent skipped.", check.exit_code),
                started_at: Utc::now(),
                finished_at: Some(Utc::now()),
            });
        }
    }

    let status = if rule.require_approval_before_push {
        BotRunStatus::NeedsApproval
    } else {
        BotRunStatus::Succeeded
    };

    Ok(BotRun {
        id: new_id("run"),
        rule_id: rule.id.clone(),
        idempotency_key,
        owner_node_id: owner_node_id.to_string(),
        status,
        summary: format!(
            "Bot '{}' evaluated on {} (approval_gate={})",
            rule.name, rule.target_server_id, rule.require_approval_before_push
        ),
        started_at: Utc::now(),
        finished_at: Some(Utc::now()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env::temp_dir;

    #[test]
    fn precheck_nonzero_skips_agent_and_manual_run_bypasses_precheck() {
        let rule = BotRule {
            id: "bot-ci".into(),
            name: "CI Triage".into(),
            enabled: false,
            precheck_command: Some("exit 1".into()),
            require_approval_before_push: true,
            ..Default::default()
        };

        let skipped = evaluate_bot_rule(&rule, "node-a", "slot-1", &temp_dir(), false).unwrap();
        assert_eq!(skipped.status, BotRunStatus::SkippedPrecheck);

        let forced = evaluate_bot_rule(&rule, "node-a", "manual-1", &temp_dir(), true).unwrap();
        assert_eq!(forced.status, BotRunStatus::NeedsApproval);
    }
}
