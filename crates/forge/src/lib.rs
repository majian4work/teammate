//! Forge integration for the Repo-grouped GitHub PR Panel (with future GitLab/Gitea hook).
//!
//! Supports auto-extracting `owner/repo#number` from agent/terminal output (`gh pr create`),
//! single-node ETag deduplicated polling metadata, and Repo-grouped views with parent Workspace badges.

use chrono::Utc;
use regex::Regex;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::LazyLock;
use thiserror::Error;
use tmate_domain::{CiStatus, PrRecord, PrState, ReviewDecision};

#[derive(Debug, Error)]
pub enum ForgeError {
    #[error("no online client currently provides GitHub (gh) credentials")]
    NoCredentialProvider,
    #[error("forge request failed: {0}")]
    RequestFailed(String),
}

/// Extension point reserving future GitLab / Gitea support alongside GitHub.
pub trait ForgeAdapter: Send + Sync {
    fn provider_name(&self) -> &'static str;
    fn extract_pr_refs(&self, text: &str) -> Vec<(String, u64, String)>;
}

pub struct GitHubForgeAdapter;

static GH_PR_URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"https://github\.com/([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)/pull/(\d+)")
        .expect("valid github pr url regex")
});

impl ForgeAdapter for GitHubForgeAdapter {
    fn provider_name(&self) -> &'static str {
        "github"
    }

    fn extract_pr_refs(&self, text: &str) -> Vec<(String, u64, String)> {
        let mut results = Vec::new();
        for cap in GH_PR_URL_RE.captures_iter(text) {
            let full_url = cap[0].to_string();
            let repo = cap[1].to_string();
            if let Ok(number) = cap[2].parse::<u64>() {
                results.push((repo, number, full_url));
            }
        }
        results
    }
}

/// Group PRs cleanly by GitHub repository (`owner/repo`) for the dedicated PRs panel.
pub fn group_prs_by_repo(prs: &[PrRecord]) -> BTreeMap<String, Vec<PrRecord>> {
    let mut grouped: BTreeMap<String, Vec<PrRecord>> = BTreeMap::new();
    for pr in prs {
        grouped.entry(pr.repo.clone()).or_default().push(pr.clone());
    }
    grouped
}

/// Deterministic single-node poller election: among all online Mesh nodes, the lexicographically
/// lowest `node_id` polls GitHub with `ETag` conditional requests to avoid rate-limit multiplication.
pub fn is_elected_pr_poller(local_node_id: &str, online_node_ids: &[String]) -> bool {
    online_node_ids
        .iter()
        .min()
        .map(|leader| leader == local_node_id)
        .unwrap_or(true)
}

#[allow(clippy::too_many_arguments)]
pub fn make_linked_pr(
    repo: String,
    number: u64,
    title: String,
    branch: String,
    workspace_id: Option<String>,
    workspace_name: Option<String>,
    pane_id: Option<String>,
    server_id: Option<String>,
) -> PrRecord {
    PrRecord {
        id: format!("{repo}#{number}"),
        url: format!("https://github.com/{repo}/pull/{number}"),
        repo,
        number,
        title,
        branch,
        state: PrState::Open,
        ci_status: CiStatus::Pending,
        review_decision: ReviewDecision::ReviewRequired,
        has_conflicts: false,
        workspace_id,
        workspace_name,
        pane_id,
        server_id,
        etag: None,
        synced_at: Utc::now(),
        stale: false,
        extra: Default::default(),
    }
}

/// Parse an HTTPS or SSH GitHub remote URL into canonical `owner/repo` form.
pub fn parse_github_remote_url(remote: &str) -> Option<String> {
    let trimmed = remote.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("https://github.com/")
        .or_else(|| trimmed.strip_prefix("http://github.com/"))
        .or_else(|| trimmed.strip_prefix("git@github.com:"))
        .or_else(|| trimmed.strip_prefix("ssh://git@github.com/"))?;
    let clean = rest.strip_suffix(".git").unwrap_or(rest);
    let mut parts = clean.split('/');
    let owner = parts.next()?.trim();
    let repo = parts.next()?.trim();
    if owner.is_empty() || repo.is_empty() || parts.next().is_some() {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

fn hidden_command<S: AsRef<std::ffi::OsStr>>(program: S) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Inspect a local Git repository's `origin` remote and infer `owner/repo` if hosted on GitHub.
pub fn infer_github_repo_from_git_remote(repo_dir: &Path) -> Option<String> {
    let out = hidden_command("git")
        .arg("-C")
        .arg(repo_dir)
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&out.stdout);
    parse_github_remote_url(&url)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhPrJson {
    number: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    head_ref_name: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    is_draft: bool,
    #[serde(default)]
    url: String,
    #[serde(default)]
    mergeable: Option<String>,
    #[serde(default)]
    review_decision: Option<String>,
    #[serde(default)]
    status_check_rollup: Vec<serde_json::Value>,
}

fn convert_gh_pr(repo: &str, raw: GhPrJson) -> PrRecord {
    let state = match raw.state.to_ascii_uppercase().as_str() {
        "MERGED" => PrState::Merged,
        "CLOSED" => PrState::Closed,
        _ if raw.is_draft => PrState::Draft,
        _ => PrState::Open,
    };
    let review_decision = match raw
        .review_decision
        .as_deref()
        .unwrap_or("")
        .to_ascii_uppercase()
        .as_str()
    {
        "APPROVED" => ReviewDecision::Approved,
        "CHANGES_REQUESTED" => ReviewDecision::ChangesRequested,
        "REVIEW_REQUIRED" => ReviewDecision::ReviewRequired,
        _ => ReviewDecision::None,
    };
    let has_conflicts = raw
        .mergeable
        .as_deref()
        .map(|m| m.eq_ignore_ascii_case("CONFLICTING"))
        .unwrap_or(false);
    let ci_status = summarize_status_checks(&raw.status_check_rollup);

    PrRecord {
        id: format!("{repo}#{}", raw.number),
        repo: repo.to_string(),
        number: raw.number,
        title: if raw.title.is_empty() {
            format!("PR #{}", raw.number)
        } else {
            raw.title
        },
        branch: raw.head_ref_name,
        url: if raw.url.is_empty() {
            format!("https://github.com/{repo}/pull/{}", raw.number)
        } else {
            raw.url
        },
        state,
        ci_status,
        review_decision,
        has_conflicts,
        workspace_id: None,
        workspace_name: None,
        pane_id: None,
        server_id: None,
        etag: None,
        synced_at: Utc::now(),
        stale: false,
        extra: Default::default(),
    }
}

fn summarize_status_checks(checks: &[serde_json::Value]) -> CiStatus {
    if checks.is_empty() {
        return CiStatus::Unknown;
    }
    let mut saw_pending = false;
    let mut saw_success = false;
    for item in checks {
        let conclusion = item
            .get("conclusion")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_uppercase();
        let status = item
            .get("status")
            .and_then(|v| v.as_str())
            .or_else(|| item.get("state").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_ascii_uppercase();
        if matches!(
            conclusion.as_str(),
            "FAILURE" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED" | "STARTUP_FAILURE"
        ) || matches!(status.as_str(), "FAILURE" | "ERROR")
        {
            return CiStatus::Failing;
        }
        if matches!(
            status.as_str(),
            "IN_PROGRESS" | "QUEUED" | "PENDING" | "WAITING" | "EXPECTED"
        ) || (conclusion.is_empty() && !matches!(status.as_str(), "SUCCESS" | "COMPLETED"))
        {
            saw_pending = true;
        } else if matches!(conclusion.as_str(), "SUCCESS" | "NEUTRAL" | "SKIPPED")
            || status == "SUCCESS"
        {
            saw_success = true;
        }
    }
    if saw_pending {
        CiStatus::Pending
    } else if saw_success {
        CiStatus::Passing
    } else {
        CiStatus::Unknown
    }
}

/// Parse the JSON array returned by `gh pr list --json ...`.
pub fn parse_gh_pr_list_json(repo: &str, json_text: &str) -> Result<Vec<PrRecord>, ForgeError> {
    let items: Vec<GhPrJson> = serde_json::from_str(json_text)
        .map_err(|e| ForgeError::RequestFailed(format!("failed to parse gh pr list JSON: {e}")))?;
    Ok(items
        .into_iter()
        .map(|raw| convert_gh_pr(repo, raw))
        .collect())
}

/// Sync Pull Requests for `owner/repo` strictly by invoking the local `gh` CLI (NEVER reads or
/// persists any GitHub token material).
pub fn sync_repo_prs_via_gh(repo: &str) -> Result<Vec<PrRecord>, ForgeError> {
    let out = hidden_command("gh")
        .args([
            "pr",
            "list",
            "--repo",
            repo,
            "--state",
            "all",
            "--limit",
            "30",
            "--json",
            "number,title,headRefName,state,isDraft,url,mergeable,reviewDecision,statusCheckRollup",
        ])
        .output()
        .map_err(|e| ForgeError::RequestFailed(format!("failed to execute `gh`: {e}")))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(ForgeError::RequestFailed(if stderr.is_empty() {
            format!("gh exited with {}", out.status)
        } else {
            stderr
        }));
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_gh_pr_list_json(repo, &stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_github_pr_urls_and_groups_by_repo() {
        let adapter = GitHubForgeAdapter;
        let out = "Created PR: https://github.com/majian4work/teammate/pull/42\nDone.";
        let refs = adapter.extract_pr_refs(out);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].0, "majian4work/teammate");
        assert_eq!(refs[0].1, 42);

        let pr = make_linked_pr(
            refs[0].0.clone(),
            refs[0].1,
            "Add filter".into(),
            "feat/filter".into(),
            Some("ws-1".into()),
            Some("teammate-dev".into()),
            None,
            Some("local".into()),
        );
        let grouped = group_prs_by_repo(&[pr]);
        assert_eq!(grouped.get("majian4work/teammate").unwrap().len(), 1);
    }

    #[test]
    fn elects_single_deterministic_poller() {
        let nodes = vec!["node-c".into(), "node-a".into(), "node-b".into()];
        assert!(is_elected_pr_poller("node-a", &nodes));
        assert!(!is_elected_pr_poller("node-b", &nodes));
    }

    #[test]
    fn parses_github_remote_urls_and_gh_pr_list_json() {
        assert_eq!(
            parse_github_remote_url("git@github.com:majian4work/teammate.git").as_deref(),
            Some("majian4work/teammate")
        );
        assert_eq!(
            parse_github_remote_url("https://github.com/majian4work/teammate/").as_deref(),
            Some("majian4work/teammate")
        );
        assert_eq!(
            parse_github_remote_url("https://gitlab.com/foo/bar.git"),
            None
        );

        let sample = r#"[
            {
                "number": 12,
                "title": "Add draft filter",
                "headRefName": "feat/draft-filter",
                "state": "OPEN",
                "isDraft": true,
                "url": "https://github.com/majian4work/teammate/pull/12",
                "mergeable": "CONFLICTING",
                "reviewDecision": "CHANGES_REQUESTED",
                "statusCheckRollup": [{"status": "COMPLETED", "conclusion": "FAILURE"}]
            },
            {
                "number": 13,
                "title": "Add workspace diff preview",
                "headRefName": "feat/diff-preview",
                "state": "OPEN",
                "isDraft": false,
                "url": "https://github.com/majian4work/teammate/pull/13",
                "mergeable": "MERGEABLE",
                "reviewDecision": "APPROVED",
                "statusCheckRollup": [{"status": "COMPLETED", "conclusion": "SUCCESS"}]
            }
        ]"#;
        let prs = parse_gh_pr_list_json("majian4work/teammate", sample).unwrap();
        assert_eq!(prs.len(), 2);
        assert_eq!(prs[0].state, PrState::Draft);
        assert!(prs[0].has_conflicts);
        assert_eq!(prs[0].ci_status, CiStatus::Failing);
        assert_eq!(prs[0].review_decision, ReviewDecision::ChangesRequested);

        assert_eq!(prs[1].state, PrState::Open);
        assert!(!prs[1].has_conflicts);
        assert_eq!(prs[1].ci_status, CiStatus::Passing);
        assert_eq!(prs[1].review_decision, ReviewDecision::Approved);
    }
}
