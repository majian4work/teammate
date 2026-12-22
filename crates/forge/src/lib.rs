//! Forge integration for the Repo-grouped GitHub PR Panel (with future GitLab/Gitea hook).
//!
//! Supports auto-extracting `owner/repo#number` from agent/terminal output (`gh pr create`),
//! single-node ETag deduplicated polling metadata, and Repo-grouped views with parent Workspace badges.

use chrono::Utc;
use regex::Regex;
use std::collections::BTreeMap;
use std::sync::LazyLock;
use teammate_domain::{CiStatus, PrRecord, PrState, ReviewDecision};
use thiserror::Error;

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
    session_id: Option<String>,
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
        session_id,
        server_id,
        etag: None,
        synced_at: Utc::now(),
        stale: false,
    }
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
}
