//! Committed daemon records → Epoch 2 L1 entities (§9.3). Pure reads only: unlike the
//! Epoch 1 list handlers this never probes runners, syncs `~/.ssh/config` or prunes teams,
//! so projecting can never itself commit a change.
//!
//! Every cross-machine reference is a stable ID: server slugs and `"local"` are resolved to
//! node IDs through the current server table.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use tmate_domain as dom;
use tmate_protocol::epoch2::l1;

use crate::TmatedEngine;

/// Server slug / alias → node ID, built from the stored server table.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct NodeIds {
    local: String,
    by_ref: HashMap<String, String>,
}

impl NodeIds {
    pub(crate) fn new(local_node_id: &str, servers: &[dom::ServerRecord]) -> Self {
        let mut by_ref = HashMap::new();
        for s in servers {
            let node = if s.source == dom::ServerSource::Local {
                Some(local_node_id.to_string())
            } else {
                s.node_id.clone().filter(|n| !n.is_empty())
            };
            let Some(node) = node else { continue };
            by_ref.insert(s.id.clone(), node.clone());
            if let Some(slug) = s.server_slug.as_deref() {
                by_ref
                    .entry(slug.to_string())
                    .or_insert_with(|| node.clone());
            }
            by_ref.insert(node.clone(), node);
        }
        Self {
            local: local_node_id.to_string(),
            by_ref,
        }
    }

    /// Node ID behind a stored server reference. A reference naming no known server is
    /// returned unchanged: it is already a node ID (e.g. a peer not yet in the table).
    pub(crate) fn resolve(&self, server_ref: &str) -> String {
        let trimmed = server_ref.trim();
        if trimmed.is_empty() || trimmed == "local" {
            return self.local.clone();
        }
        self.by_ref
            .get(trimmed)
            .cloned()
            .unwrap_or_else(|| trimmed.to_string())
    }

    /// Node ID only when the reference names a known server.
    pub(crate) fn lookup(&self, server_ref: &str) -> Option<String> {
        let trimmed = server_ref.trim();
        if trimmed.is_empty() || trimmed == "local" {
            return Some(self.local.clone());
        }
        self.by_ref.get(trimmed).cloned()
    }
}

/// The server table as Epoch 2 clients see it, plus what the other projections derive from it.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ServerView {
    pub servers: Vec<l1::Server>,
    pub node_ids: NodeIds,
    pub isolated: HashSet<String>,
    /// `(online, total, ssh_candidates)` as in Epoch 1 `GetStatus`.
    pub counts: (u32, u32, u32),
    /// `(server_id, node_id)` of the peers Mesh holds incompatible in memory, sorted: they
    /// hide their workspaces and panes like a stored Foreign status does.
    pub incompatible_peers: Vec<(String, String)>,
}

impl ServerView {
    /// Whether every workspace, pane, team and approval projects the same under both views.
    pub(crate) fn projects_like(&self, other: &Self) -> bool {
        self.node_ids == other.node_ids
            && self.isolated == other.isolated
            && self.incompatible_peers == other.incompatible_peers
    }
}

fn ms(t: DateTime<Utc>) -> i64 {
    t.timestamp_millis()
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

impl TmatedEngine {
    /// Projects the server table. Servers without a node ID (SSH-config candidates never
    /// initialised) have no stable key and are left out; they still count as candidates.
    pub(crate) fn epoch2_server_view_from(&self, all: Vec<dom::ServerRecord>) -> ServerView {
        let isolated = Self::isolated_server_ids_from(&all);
        let node_ids = NodeIds::new(&self.node_id, &all);
        let status_servers: Vec<dom::ServerRecord> = all
            .iter()
            .filter(|s| !self.is_server_isolated_in(&isolated, &s.id, s.node_id.as_deref()))
            .cloned()
            .collect();
        let (online, total, ssh) =
            crate::handlers::servers::compute_server_status_counts(&status_servers);
        let servers = self
            .dedupe_local_servers(all)
            .into_iter()
            .filter_map(|mut s| {
                let foreign =
                    self.mesh
                        .is_peer_foreign(&s.id, s.node_id.as_deref(), s.mesh_addr.as_deref());
                if !(s.status == dom::ServerStatus::Foreign
                    || foreign
                    || !self.is_server_isolated_in(&isolated, &s.id, s.node_id.as_deref()))
                {
                    return None;
                }
                if foreign {
                    s.status = dom::ServerStatus::Foreign;
                }
                let node_id = if s.source == dom::ServerSource::Local {
                    self.node_id.clone()
                } else {
                    s.node_id.clone().filter(|n| !n.is_empty())?
                };
                Some(server_to_proto(node_id, &s))
            })
            .collect();
        let mut incompatible_peers: Vec<_> = self
            .mesh
            .list_incompatible_peers()
            .into_iter()
            .map(|p| (p.server_id, p.node_id))
            .collect();
        incompatible_peers.sort();
        incompatible_peers.dedup();
        ServerView {
            servers,
            node_ids,
            isolated,
            counts: (count(online), count(total), count(ssh)),
            incompatible_peers,
        }
    }

    pub(crate) fn epoch2_visible_workspace(
        &self,
        ws: &dom::WorkspaceRecord,
        view: &ServerView,
    ) -> Option<l1::Workspace> {
        (!self.is_server_isolated_in(&view.isolated, &ws.primary_server_id, None))
            .then(|| workspace_to_proto(ws, &view.node_ids))
    }

    /// The pane and whether it is live (counts as active in the daemon status).
    pub(crate) fn epoch2_visible_pane(
        &self,
        pane: &dom::PaneRecord,
        view: &ServerView,
    ) -> Option<(l1::Pane, bool)> {
        (!self.is_pane_isolated_in(&view.isolated, pane))
            .then(|| (pane_to_proto(pane, &view.node_ids), pane.status.is_live()))
    }

    pub(crate) fn epoch2_incompatible_peers(&self) -> (l1::IncompatiblePeerSummary, u32, bool) {
        let report = self.incompatible_report();
        let summary = l1::IncompatiblePeerSummary {
            peers: report
                .peers
                .iter()
                .map(|p| l1::IncompatiblePeer {
                    node_id: p.node_id.clone(),
                    display_name: p.display_name.clone(),
                    app_version: p.app_version.clone(),
                    kind: if p.foreign {
                        l1::IncompatibleKind::INCOMPATIBLE_KIND_FOREIGN
                    } else {
                        l1::IncompatibleKind::INCOMPATIBLE_KIND_PROTOCOL
                    }
                    .into(),
                    ..Default::default()
                })
                .collect(),
            incompatible_runner_count: count(report.runners.len()),
            ..Default::default()
        };
        (
            summary,
            count(report.total_count()),
            report.ignore_incompatible,
        )
    }

    pub(crate) fn epoch2_daemon_status(
        &self,
        view: &ServerView,
        active_panes: usize,
        pending_approvals: usize,
        incompatible_count: u32,
        ignore_incompatible: bool,
    ) -> l1::DaemonStatus {
        let (online, total, ssh) = view.counts;
        l1::DaemonStatus {
            node_id: self.node_id.clone(),
            slug: self.local_server_slug(),
            daemon_version: crate::DAEMON_VERSION.to_string(),
            sandbox_mode: self.config.sandbox_mode,
            online_servers: online,
            total_servers: total,
            ssh_candidates: ssh,
            active_panes: count(active_panes),
            pending_approvals: count(pending_approvals),
            started_at_ms: ms(self.started_at),
            incompatible_count,
            ignore_incompatible,
            terminal_scrollback_lines: Some(self.terminal_scrollback_lines()),
            ..Default::default()
        }
    }
}

pub(crate) fn server_to_proto(node_id: String, s: &dom::ServerRecord) -> l1::Server {
    use dom::{ServerSource as Src, ServerStatus as St};
    use l1::{ServerSource as PSrc, ServerStatus as PSt};
    l1::Server {
        node_id,
        slug: s.server_slug.clone().unwrap_or_else(|| s.id.clone()),
        display_name: s.display_name.clone(),
        source: match s.source {
            Src::Local => PSrc::SERVER_SOURCE_LOCAL,
            Src::SshConfig => PSrc::SERVER_SOURCE_SSH_CONFIG,
            Src::Custom => PSrc::SERVER_SOURCE_CUSTOM,
            Src::MeshPeer => PSrc::SERVER_SOURCE_MESH_PEER,
        }
        .into(),
        status: match s.status {
            St::Online => PSt::SERVER_STATUS_ONLINE,
            St::NotInitialized => PSt::SERVER_STATUS_NOT_INITIALIZED,
            St::Offline => PSt::SERVER_STATUS_OFFLINE,
            St::Upgrading => PSt::SERVER_STATUS_UPGRADING,
            St::Foreign => PSt::SERVER_STATUS_FOREIGN,
        }
        .into(),
        daemon_version: s.daemon_version.clone(),
        last_seen_at_ms: s.last_seen_at.map(ms),
        superseded: s.superseded,
        ..Default::default()
    }
}

pub(crate) fn workspace_to_proto(ws: &dom::WorkspaceRecord, ids: &NodeIds) -> l1::Workspace {
    l1::Workspace {
        workspace_id: ws.id.clone(),
        owner_node_id: ids.resolve(&ws.primary_server_id),
        name: ws.name.clone(),
        name_pinned: ws.name_pinned,
        root_path: ws.root_path.clone(),
        lead_pane_id: ws.lead_pane_id.clone(),
        number: ws.workspace_num,
        tabs: ws
            .tab_layouts
            .iter()
            .map(|(num, tab)| l1::TabLayout {
                number: *num,
                root: layout_to_proto(&tab.root).into(),
                layout_revision: tab.revision,
                ..Default::default()
            })
            .collect(),
        auto_checkpoint_enabled: ws.auto_checkpoint_enabled,
        updated_at_ms: ms(ws.updated_at),
        ..Default::default()
    }
}

fn layout_to_proto(node: &dom::LayoutNode) -> l1::LayoutNode {
    use l1::layout_node::Node;
    let node = match node {
        dom::LayoutNode::Leaf { pane_id } => Node::Leaf(Box::new(l1::LayoutLeaf {
            pane_id: pane_id.clone(),
            ..Default::default()
        })),
        dom::LayoutNode::Split {
            direction,
            ratio_milli,
            first,
            second,
        } => Node::Split(Box::new(l1::LayoutSplit {
            direction: match direction {
                dom::SplitDirection::Row => l1::SplitDirection::SPLIT_DIRECTION_ROW,
                dom::SplitDirection::Column => l1::SplitDirection::SPLIT_DIRECTION_COLUMN,
            }
            .into(),
            ratio_milli: u32::from(*ratio_milli),
            first: layout_to_proto(first).into(),
            second: layout_to_proto(second).into(),
            ..Default::default()
        })),
    };
    l1::LayoutNode {
        node: Some(node),
        ..Default::default()
    }
}

pub(crate) fn pane_to_proto(p: &dom::PaneRecord, ids: &NodeIds) -> l1::Pane {
    use dom::PaneStatus as St;
    use dom::RuntimeKind as Rt;
    use l1::{PaneStatus as PSt, Runtime as PRt};
    l1::Pane {
        pane_id: p.id.clone(),
        workspace_id: p.workspace_id.clone(),
        owner_node_id: ids.resolve(&p.server_id),
        title: p.title.clone(),
        tab_number: p.tab_num,
        pane_number: p.pane_num,
        working_dir: p.working_dir.clone(),
        runtime: match p.runtime {
            Rt::LoginShell => PRt::RUNTIME_LOGIN_SHELL,
            Rt::CopilotCli => PRt::RUNTIME_COPILOT_CLI,
            Rt::OpenCode => PRt::RUNTIME_OPEN_CODE,
            Rt::ClaudeCode => PRt::RUNTIME_CLAUDE_CODE,
            Rt::CodexCli => PRt::RUNTIME_CODEX_CLI,
            Rt::GeminiCli => PRt::RUNTIME_GEMINI_CLI,
            Rt::DevContainer => PRt::RUNTIME_DEV_CONTAINER,
        }
        .into(),
        status: match p.status {
            St::Starting => PSt::PANE_STATUS_STARTING,
            St::Running => PSt::PANE_STATUS_RUNNING,
            St::Idle => PSt::PANE_STATUS_IDLE,
            St::NeedsApproval => PSt::PANE_STATUS_NEEDS_APPROVAL,
            St::WaitingCredential => PSt::PANE_STATUS_WAITING_CREDENTIAL,
            St::Completed => PSt::PANE_STATUS_COMPLETED,
            St::Failed => PSt::PANE_STATUS_FAILED,
            St::UnknownOffline => PSt::PANE_STATUS_UNKNOWN_OFFLINE,
        }
        .into(),
        detected_agent: p.detected_agent.clone(),
        agent_turn_active: p.agent_turn_active,
        active_tool: p.active_tool.clone(),
        unread_completed: p.unread_completed,
        version: p.version,
        updated_at_ms: ms(p.updated_at),
        spawn: p
            .spawn
            .as_deref()
            .map(|s| l1::PaneSpawn {
                parent_pane_id: s.parent_pane_id.clone(),
                parent_node_id: ids.resolve(&s.parent_node_id),
                launch_dispatch_id: s.launch_dispatch_id.clone(),
                launch_dispatch_title: s.task_title.clone(),
                close_when_done: s.close_when_done,
                depth: u32::from(s.depth),
                ..Default::default()
            })
            .into(),
        ..Default::default()
    }
}

pub(crate) fn team_to_proto(t: &dom::Team, ids: &NodeIds) -> l1::Team {
    l1::Team {
        team_id: t.id.clone(),
        name: t.name.clone(),
        description: t.description.clone(),
        kind: match t.kind {
            None => l1::TeamKind::TEAM_KIND_UNSPECIFIED,
            Some(dom::TeamKind::Agent) => l1::TeamKind::TEAM_KIND_AGENT,
            Some(dom::TeamKind::Shell) => l1::TeamKind::TEAM_KIND_SHELL,
        }
        .into(),
        members: t
            .members
            .iter()
            .map(|m| l1::TeamMember {
                id: m.id.clone(),
                node_id: ids.resolve(&m.server_id),
                workspace_id: m.workspace_id.clone(),
                pane_id: m.pane_id.clone().filter(|p| !p.is_empty()),
                alias: m.alias.clone(),
                role: m.role_label.clone(),
                ..Default::default()
            })
            .collect(),
        require_chain_approval: t.require_chain_approval,
        updated_at_ms: t.updated_at_ms,
        ..Default::default()
    }
}

pub(crate) fn approval_status(s: dom::ApprovalStatus) -> l1::ApprovalStatus {
    match s {
        dom::ApprovalStatus::Pending => l1::ApprovalStatus::APPROVAL_STATUS_PENDING,
        dom::ApprovalStatus::Approved => l1::ApprovalStatus::APPROVAL_STATUS_APPROVED,
        dom::ApprovalStatus::Rejected => l1::ApprovalStatus::APPROVAL_STATUS_REJECTED,
    }
}

pub(crate) fn approval_to_proto(a: &dom::ApprovalItem, ids: &NodeIds) -> l1::Approval {
    l1::Approval {
        approval_id: a.id.clone(),
        pane_id: a.pane_id.clone(),
        node_id: ids.resolve(&a.server_id),
        kind: a.kind.clone(),
        summary: a.summary.clone(),
        status: approval_status(a.status).into(),
        version: a.version,
        created_at_ms: ms(a.created_at),
        expired: a.expired,
        executor_node_id: a.executor_node_id.clone(),
        ..Default::default()
    }
}

fn author_to_proto(a: &dom::TeamMessageAuthor, ids: &NodeIds) -> l1::TeamMessageAuthor {
    use l1::TeamMessageAuthorKind as K;
    match a {
        dom::TeamMessageAuthor::User => l1::TeamMessageAuthor {
            kind: K::TEAM_MESSAGE_AUTHOR_KIND_USER.into(),
            ..Default::default()
        },
        dom::TeamMessageAuthor::System => l1::TeamMessageAuthor {
            kind: K::TEAM_MESSAGE_AUTHOR_KIND_SYSTEM.into(),
            ..Default::default()
        },
        dom::TeamMessageAuthor::Member {
            server_id,
            pane_id,
            label,
        } => l1::TeamMessageAuthor {
            kind: K::TEAM_MESSAGE_AUTHOR_KIND_MEMBER.into(),
            node_id: Some(ids.resolve(server_id)),
            pane_id: Some(pane_id.clone()),
            label: label.clone(),
            ..Default::default()
        },
    }
}

pub(crate) fn team_message_to_proto(m: &dom::TeamMessage, ids: &NodeIds) -> l1::TeamMessage {
    use l1::TeamPostIntent as I;
    l1::TeamMessage {
        message_id: m.id.clone(),
        team_id: m.team_id.clone(),
        author: author_to_proto(&m.author, ids).into(),
        body: m.body.clone(),
        reply_to_message_id: m.reply_to_message_id.clone(),
        hop_depth: m.hop_depth,
        intent: match m.intent {
            None | Some(dom::TeamPostIntent::Unknown) => I::TEAM_POST_INTENT_UNSPECIFIED,
            Some(dom::TeamPostIntent::Dispatch) => I::TEAM_POST_INTENT_DISPATCH,
            Some(dom::TeamPostIntent::Report) => I::TEAM_POST_INTENT_REPORT,
            Some(dom::TeamPostIntent::Decision) => I::TEAM_POST_INTENT_DECISION,
        }
        .into(),
        created_at_ms: m.created_at_ms,
        ..Default::default()
    }
}

pub(crate) fn team_report_to_proto(r: &dom::TeamReportDelivery, ids: &NodeIds) -> l1::TeamReport {
    l1::TeamReport {
        message_id: r.message_id.clone(),
        recipient_pane_id: r.recipient_pane_id.clone(),
        team_id: r.team_id.clone(),
        recipient_node_id: ids.resolve(&r.recipient_server_id),
        author: author_to_proto(&r.author, ids).into(),
        body: r.body.clone(),
        reply_to_message_id: r.reply_to_message_id.clone(),
        reply_to_dispatch_id: r.reply_to_dispatch_id.clone(),
        created_at_ms: r.created_at_ms,
        delivered_at_ms: r.delivered_at_ms,
        delivered_via: r.delivered_via.clone(),
        ..Default::default()
    }
}

fn mention_to_proto(t: &dom::MentionTarget, ids: &NodeIds) -> l1::MentionTarget {
    use l1::MentionTargetKind as K;
    match t {
        dom::MentionTarget::All => l1::MentionTarget {
            kind: K::MENTION_TARGET_KIND_ALL.into(),
            ..Default::default()
        },
        dom::MentionTarget::Workspace {
            server_id,
            workspace_id,
            label,
        } => l1::MentionTarget {
            kind: K::MENTION_TARGET_KIND_WORKSPACE.into(),
            node_id: Some(ids.resolve(server_id)),
            workspace_id: Some(workspace_id.clone()),
            label: label.clone(),
            ..Default::default()
        },
        dom::MentionTarget::Tab {
            server_id,
            workspace_id,
            tab_id,
            label,
        } => l1::MentionTarget {
            kind: K::MENTION_TARGET_KIND_TAB.into(),
            node_id: Some(ids.resolve(server_id)),
            workspace_id: Some(workspace_id.clone()),
            tab_number: tab_id.trim_start_matches('t').parse().ok(),
            label: label.clone(),
            ..Default::default()
        },
        dom::MentionTarget::Pane {
            server_id,
            pane_id,
            label,
        } => l1::MentionTarget {
            kind: K::MENTION_TARGET_KIND_PANE.into(),
            node_id: Some(ids.resolve(server_id)),
            pane_id: Some(pane_id.clone()),
            label: label.clone(),
            ..Default::default()
        },
    }
}

pub(crate) fn dispatch_to_proto(d: &dom::Dispatch, ids: &NodeIds) -> l1::Dispatch {
    use dom::DispatchStatus as St;
    use l1::{DispatchOriginKind as OK, DispatchStatus as PSt};
    let origin = match &d.origin {
        dom::DispatchOrigin::Cli => l1::DispatchOrigin {
            kind: OK::DISPATCH_ORIGIN_KIND_CLI.into(),
            ..Default::default()
        },
        dom::DispatchOrigin::TeamMessage { team_id, .. } => l1::DispatchOrigin {
            kind: OK::DISPATCH_ORIGIN_KIND_TEAM_MESSAGE.into(),
            team_id: Some(team_id.clone()),
            ..Default::default()
        },
        dom::DispatchOrigin::Mcp { caller_pane_id } => l1::DispatchOrigin {
            kind: OK::DISPATCH_ORIGIN_KIND_MCP.into(),
            caller_pane_id: Some(caller_pane_id.clone()),
            ..Default::default()
        },
    };
    l1::Dispatch {
        dispatch_id: d.id.clone(),
        message_id: d.message_id.clone(),
        origin: origin.into(),
        mode: match d.mode {
            dom::DispatchMode::Pty => l1::DispatchMode::DISPATCH_MODE_PTY,
            dom::DispatchMode::Context => l1::DispatchMode::DISPATCH_MODE_CONTEXT,
        }
        .into(),
        target: mention_to_proto(&d.target, ids).into(),
        resolved_pane_id: d.resolved_pane_id.clone(),
        resolved_node_id: ids.resolve(&d.resolved_server_id),
        payload_preview: d.payload.clone(),
        status: match d.status {
            St::Queued => PSt::DISPATCH_STATUS_QUEUED,
            St::Sent => PSt::DISPATCH_STATUS_SENT,
            St::Running => PSt::DISPATCH_STATUS_RUNNING,
            St::Undelivered => PSt::DISPATCH_STATUS_UNDELIVERED,
            St::Done => PSt::DISPATCH_STATUS_DONE,
            St::Failed => PSt::DISPATCH_STATUS_FAILED,
            St::Cancelled => PSt::DISPATCH_STATUS_CANCELLED,
        }
        .into(),
        output_excerpt: d.output_excerpt.clone(),
        started_at_ms: d.started_at_ms,
        sent_at_ms: d.sent_at_ms,
        acked_at_ms: d.acked_at_ms,
        last_activity_at_ms: d.last_activity_ms,
        finished_at_ms: d.finished_at_ms,
        deadline_s: d.deadline_s,
        parent_dispatch_id: d.parent_dispatch_id.clone(),
        error_code: d.error_code.clone(),
        error_message: d.error_message.clone(),
        exit_code: d.exit_code,
        no_completion_signal: d.no_completion_signal,
        blocked_reason: d.blocked_reason.clone(),
        ..Default::default()
    }
}

pub(crate) fn todo_to_proto(t: &dom::TodoItem) -> l1::Todo {
    use dom::{TodoPriority as P, TodoStatus as S};
    use l1::{TodoPriority as PP, TodoStatus as PS};
    l1::Todo {
        todo_id: t.id.clone(),
        title: t.title.clone(),
        status: match t.status {
            S::Pending => PS::TODO_STATUS_PENDING,
            S::InProgress => PS::TODO_STATUS_IN_PROGRESS,
            S::Blocked => PS::TODO_STATUS_BLOCKED,
            S::Done => PS::TODO_STATUS_DONE,
        }
        .into(),
        priority: match t.priority {
            P::P0 => PP::TODO_PRIORITY_P0,
            P::P1 => PP::TODO_PRIORITY_P1,
            P::P2 => PP::TODO_PRIORITY_P2,
        }
        .into(),
        note: t.note.clone(),
        assignee_pane_id: t.assignee_pane_id.clone(),
        assignee_pane_label: t.assignee_label.clone(),
        workspace_id: t.workspace_id.clone(),
        team_id: t.team_id.clone(),
        created_by_pane_id: t.created_by_pane_id.clone(),
        created_at_ms: t.created_at_ms,
        updated_at_ms: t.updated_at_ms,
        ..Default::default()
    }
}
