//! Bots, declarative rules, low-cost `Precheck` gates, anti-loop guardrails,
//! single-owner Mesh deduplication keys, and pluggable extension traits.

use chrono::{DateTime, Datelike, Timelike, Utc};
use std::path::Path;
use std::process::Command;
use thiserror::Error;
use tmate_domain::{ApprovalItem, ApprovalStatus, BotRule, BotRun, BotRunStatus, new_id};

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

/// Evaluate whether `now` matches a lightweight cron / interval expression, returning a
/// deterministic minute-level trigger slot (e.g. `cron-2026-12-22T09:30`) when due.
///
/// Supported expressions:
/// - `@hourly`, `@daily`
/// - `@every <N>m` (e.g. `@every 5m`, `@every 15m`)
/// - Standard 5-field cron: `<min> <hour> <dom> <month> <dow>` supporting `*`, `*/N`, single
///   integers, and comma-separated lists (e.g. `*/5 * * * *`, `0,30 9 * * *`).
pub fn cron_slot_for_time(expr: &str, now: DateTime<Utc>) -> Option<String> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return None;
    }
    let minute = now.minute();
    let hour = now.hour();
    let dom = now.day();
    let month = now.month();
    let dow = now.weekday().num_days_from_sunday(); // 0 = Sunday .. 6 = Saturday

    let matched = if trimmed.eq_ignore_ascii_case("@hourly") {
        minute == 0
    } else if trimmed.eq_ignore_ascii_case("@daily") {
        minute == 0 && hour == 0
    } else if let Some(rest) = trimmed.strip_prefix("@every ") {
        let mins = rest
            .trim()
            .strip_suffix('m')
            .and_then(|n| n.parse::<u32>().ok())
            .filter(|n| *n > 0)?;
        let total_minutes = (now.timestamp() / 60).rem_euclid(mins as i64);
        total_minutes == 0
    } else {
        let fields: Vec<&str> = trimmed.split_whitespace().collect();
        if fields.len() != 5 {
            return None;
        }
        cron_field_matches(fields[0], minute)
            && cron_field_matches(fields[1], hour)
            && cron_field_matches(fields[2], dom)
            && cron_field_matches(fields[3], month)
            && cron_field_matches(fields[4], dow)
    };

    if matched {
        Some(format!("cron-{}", now.format("%Y-%m-%dT%H:%M")))
    } else {
        None
    }
}

fn cron_field_matches(field: &str, value: u32) -> bool {
    field.split(',').any(|part| {
        let p = part.trim();
        if p == "*" {
            return true;
        }
        if let Some(step_str) = p.strip_prefix("*/") {
            return step_str
                .parse::<u32>()
                .ok()
                .filter(|s| *s > 0)
                .map(|s| value.is_multiple_of(s))
                .unwrap_or(false);
        }
        p.parse::<u32>().map(|v| v == value).unwrap_or(false)
    })
}

/// When a Bot run reaches `NeedsApproval`, construct a pending `ApprovalItem` for the
/// **Needs You** queue (with optimistic concurrency `version = 1`).
pub fn build_approval_for_bot_run(rule: &BotRule, run: &BotRun) -> Option<ApprovalItem> {
    if run.status != BotRunStatus::NeedsApproval {
        return None;
    }
    Some(ApprovalItem {
        id: new_id("apr"),
        pane_id: None,
        bot_run_id: Some(run.id.clone()),
        server_id: rule.target_server_id.clone(),
        kind: "bot_push_gate".to_string(),
        summary: format!(
            "Bot '{}' requires approval before applying/pushing changes (run {})",
            rule.name, run.id
        ),
        status: ApprovalStatus::Pending,
        version: 1,
        created_at: Utc::now(),
        expired: false,
        executor_node_id: None,
        extra: Default::default(),
    })
}

/// Run a deterministic low-cost `Precheck` shell command before spending any Agent/LLM quota.
/// Exit `0` allows the Bot to proceed; non-zero cleanly skips the run.
pub fn run_precheck(command: &str, working_dir: &Path) -> Result<PrecheckOutcome, AutomationError> {
    let output = {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            Command::new("powershell")
                .args(["-NoProfile", "-Command", command])
                .current_dir(working_dir)
                .creation_flags(CREATE_NO_WINDOW)
                .output()
        }
        #[cfg(not(windows))]
        {
            Command::new("sh")
                .args(["-c", command])
                .current_dir(working_dir)
                .output()
        }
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
                summary: format!(
                    "Precheck exited with code {}; agent skipped.",
                    check.exit_code
                ),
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
        let apr = build_approval_for_bot_run(&rule, &forced).expect("approval generated");
        assert_eq!(apr.bot_run_id.as_deref(), Some(forced.id.as_str()));
        assert_eq!(apr.status, ApprovalStatus::Pending);
        assert_eq!(apr.version, 1);
    }

    #[test]
    fn cron_expression_matches_slots_deterministically() {
        let t = DateTime::parse_from_rfc3339("2026-12-22T09:15:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            cron_slot_for_time("*/5 * * * *", t).as_deref(),
            Some("cron-2026-12-22T09:15")
        );
        assert_eq!(cron_slot_for_time("*/10 * * * *", t), None);
        assert_eq!(
            cron_slot_for_time("15,45 9 * * *", t).as_deref(),
            Some("cron-2026-12-22T09:15")
        );
        assert_eq!(
            cron_slot_for_time("@every 15m", t).as_deref(),
            Some("cron-2026-12-22T09:15")
        );

        let top_of_hour = DateTime::parse_from_rfc3339("2026-12-22T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert!(cron_slot_for_time("@hourly", top_of_hour).is_some());
        assert!(cron_slot_for_time("@daily", top_of_hour).is_some());
    }
}
