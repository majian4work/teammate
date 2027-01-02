//! Owner-side handling of synced Todos (`docs/design/todo/TODO_PANEL.md`): L1 requests, the
//! pane-scoped `tmate_todo_*` MCP tools, and Team-alias assignee resolution.
//!
//! Every `tmated` persists and replicates its own writes (`entity_type = "todo"`, HLC LWW with a
//! sticky `deleted` tombstone, see `tmate_storage::todos`); Desktop/CLI only present.

use std::collections::BTreeSet;

use serde_json::{Value, json};
use tmate_domain::{
    Team, TodoItem, TodoPriority, TodoStatus, normalize_todo_label, normalize_todo_note,
    normalize_todo_title,
};

use crate::*;

fn todo_error(code: &str, message: impl Into<String>) -> ClientResponse {
    ClientResponse::Error {
        code: code.to_string(),
        message: message.into(),
    }
}

/// Compact error for helper results (a full `ClientResponse` is too large for `Result::Err`).
pub(crate) struct TodoError {
    code: &'static str,
    message: String,
}

impl TodoError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<TodoError> for ClientResponse {
    fn from(e: TodoError) -> Self {
        todo_error(e.code, e.message)
    }
}

fn non_empty(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

/// Split free-form assignee input into `(pane_id, label)`: `pane-*` is a stable pane ID,
/// anything else is a Team alias (`@dev-win` / `dev-win`).
fn split_assignee(raw: &str) -> (Option<String>, Option<String>) {
    let raw = raw.trim();
    if raw.starts_with("pane-") {
        (Some(raw.to_string()), None)
    } else {
        (None, Some(raw.to_string()))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ResolvedAssignee {
    pub pane_id: Option<String>,
    pub label: Option<String>,
}

impl ResolvedAssignee {
    fn matches(&self, item: &TodoItem) -> bool {
        match (&self.pane_id, &item.assignee_pane_id) {
            (Some(want), Some(have)) => want == have,
            _ => match (&self.label, &item.assignee_label) {
                (Some(want), Some(have)) => want.eq_ignore_ascii_case(have),
                _ => false,
            },
        }
    }
}

/// Filters applied by [`TmatedEngine::list_todos_filtered`].
#[derive(Debug, Clone, Default)]
pub(crate) struct TodoFilter {
    pub team_id: Option<String>,
    pub workspace_id: Option<String>,
    /// Every entry must match (`scope: mine` plus an explicit `assignee` is an intersection).
    pub assignees: Vec<ResolvedAssignee>,
    pub status: Option<TodoStatus>,
    pub include_done: bool,
}

impl TmatedEngine {
    /// Route an L1 Todo request. `created_by_pane_id` is only ever the authenticated MCP caller.
    pub(crate) fn handle_todo_request(
        &self,
        request: ClientRequest,
        created_by_pane_id: Option<&str>,
    ) -> ClientResponse {
        match request {
            ClientRequest::ListTodos {
                team_id,
                workspace_id,
                assignee,
                include_done,
            } => {
                let assignee = match non_empty(assignee.as_deref()) {
                    Some(raw) => {
                        let (pane, label) = split_assignee(raw);
                        match self.resolve_todo_assignee(
                            pane.as_deref(),
                            label.as_deref(),
                            team_id.as_deref(),
                        ) {
                            Ok(a) => Some(a),
                            Err(e) => return e.into(),
                        }
                    }
                    None => None,
                };
                let filter = TodoFilter {
                    team_id: non_empty(team_id.as_deref()).map(str::to_string),
                    workspace_id: non_empty(workspace_id.as_deref()).map(str::to_string),
                    assignees: assignee.into_iter().collect(),
                    status: None,
                    include_done,
                };
                match self.list_todos_filtered(&filter) {
                    Ok(items) => ClientResponse::Todos(items),
                    Err(e) => err_resp("list_todos", e),
                }
            }
            ClientRequest::CreateTodo {
                title,
                priority,
                note,
                assignee_pane_id,
                assignee_label,
                workspace_id,
                team_id,
            } => {
                let Some(title) = normalize_todo_title(&title) else {
                    return todo_error("invalid_todo_title", "Todo title cannot be empty");
                };
                let team_id = non_empty(team_id.as_deref()).map(str::to_string);
                let workspace_id = non_empty(workspace_id.as_deref()).map(str::to_string);
                if let Err(e) =
                    self.validate_todo_scope(team_id.as_deref(), workspace_id.as_deref())
                {
                    return e.into();
                }
                let assignee = match self.resolve_todo_assignee(
                    non_empty(assignee_pane_id.as_deref()),
                    non_empty(assignee_label.as_deref()),
                    team_id.as_deref(),
                ) {
                    Ok(a) => a,
                    Err(e) => return e.into(),
                };
                let now = Utc::now().timestamp_millis();
                let item = TodoItem {
                    id: new_id("todo"),
                    title,
                    status: TodoStatus::Pending,
                    priority: priority.unwrap_or_default(),
                    note: note.as_deref().and_then(normalize_todo_note),
                    assignee_pane_id: assignee.pane_id,
                    assignee_label: assignee.label,
                    workspace_id,
                    team_id,
                    created_by_pane_id: non_empty(created_by_pane_id).map(str::to_string),
                    created_at_ms: now,
                    updated_at_ms: now,
                    deleted: false,
                    extra: Default::default(),
                };
                match self.store.insert_local_todo(&self.node_id, &item) {
                    Ok(_) => {
                        self.emit_todo_updated(&item, "created");
                        ClientResponse::Todo(Box::new(item))
                    }
                    Err(e) => err_resp("create_todo", e),
                }
            }
            ClientRequest::UpdateTodo {
                id,
                title,
                status,
                priority,
                note,
                assignee_pane_id,
                assignee_label,
                workspace_id,
                team_id,
            } => {
                let id = id.trim().to_string();
                let Ok(Some(current)) = self.store.get_todo(&id) else {
                    return todo_error("todo_not_found", format!("Todo '{id}' not found"));
                };
                if current.deleted {
                    return todo_error("todo_not_found", format!("Todo '{id}' was deleted"));
                }
                let title = match title {
                    Some(raw) => match normalize_todo_title(&raw) {
                        Some(t) => Some(t),
                        None => {
                            return todo_error("invalid_todo_title", "Todo title cannot be empty");
                        }
                    },
                    None => None,
                };
                // `Some("")` clears an optional field; `None` keeps it.
                let clearable =
                    |v: Option<String>| v.map(|s| non_empty(Some(&s)).map(str::to_string));
                let team_id = clearable(team_id);
                let workspace_id = clearable(workspace_id);
                if let Err(e) = self.validate_todo_scope(
                    team_id.clone().flatten().as_deref(),
                    workspace_id.clone().flatten().as_deref(),
                ) {
                    return e.into();
                }
                let assignee = if assignee_pane_id.is_some() || assignee_label.is_some() {
                    let scope_team = team_id.clone().unwrap_or(current.team_id.clone());
                    match self.resolve_todo_assignee(
                        non_empty(assignee_pane_id.as_deref()),
                        non_empty(assignee_label.as_deref()),
                        scope_team.as_deref(),
                    ) {
                        Ok(a) => Some(a),
                        Err(e) => return e.into(),
                    }
                } else {
                    None
                };
                let note = note.map(|n| normalize_todo_note(&n));
                if title.is_none()
                    && status.is_none()
                    && priority.is_none()
                    && note.is_none()
                    && assignee.is_none()
                    && team_id.is_none()
                    && workspace_id.is_none()
                {
                    return ClientResponse::Todo(Box::new(current));
                }
                let now = Utc::now().timestamp_millis();
                let result = self.store.mutate_local_todo(&self.node_id, &id, |t| {
                    if let Some(v) = title {
                        t.title = v;
                    }
                    if let Some(v) = status {
                        t.status = v;
                    }
                    if let Some(v) = priority {
                        t.priority = v;
                    }
                    if let Some(v) = note {
                        t.note = v;
                    }
                    if let Some(a) = assignee {
                        t.assignee_pane_id = a.pane_id;
                        t.assignee_label = a.label;
                    }
                    if let Some(v) = team_id {
                        t.team_id = v;
                    }
                    if let Some(v) = workspace_id {
                        t.workspace_id = v;
                    }
                    t.updated_at_ms = now.max(t.updated_at_ms);
                });
                match result {
                    Ok(Some(item)) => {
                        self.emit_todo_updated(&item, "updated");
                        ClientResponse::Todo(Box::new(item))
                    }
                    Ok(None) => todo_error("todo_not_found", format!("Todo '{id}' not found")),
                    Err(e) => err_resp("update_todo", e),
                }
            }
            ClientRequest::DeleteTodo { id } => {
                let id = id.trim().to_string();
                let now = Utc::now().timestamp_millis();
                match self.store.mutate_local_todo(&self.node_id, &id, |t| {
                    t.deleted = true;
                    t.updated_at_ms = now.max(t.updated_at_ms);
                }) {
                    Ok(Some(item)) => {
                        self.emit_todo_updated(&item, "deleted");
                        ClientResponse::Todo(Box::new(item))
                    }
                    Ok(None) => todo_error("todo_not_found", format!("Todo '{id}' not found")),
                    Err(e) => err_resp("delete_todo", e),
                }
            }
            _ => todo_error("unsupported", "not a Todo request"),
        }
    }

    pub(crate) fn list_todos_filtered(
        &self,
        filter: &TodoFilter,
    ) -> Result<Vec<TodoItem>, tmate_storage::StorageError> {
        let mut items: Vec<TodoItem> = self
            .store
            .list_todos()?
            .into_iter()
            .filter(|t| {
                filter
                    .team_id
                    .as_ref()
                    .is_none_or(|id| t.team_id.as_ref() == Some(id))
                    && filter
                        .workspace_id
                        .as_ref()
                        .is_none_or(|id| t.workspace_id.as_ref() == Some(id))
                    && filter.assignees.iter().all(|a| a.matches(t))
                    && filter.status.is_none_or(|s| t.status == s)
                    && (filter.include_done
                        || filter.status == Some(TodoStatus::Done)
                        || t.status != TodoStatus::Done)
            })
            .collect();
        items.sort_by(|a, b| {
            (a.status == TodoStatus::Done)
                .cmp(&(b.status == TodoStatus::Done))
                .then(a.priority.cmp(&b.priority))
                .then(b.updated_at_ms.cmp(&a.updated_at_ms))
                .then(a.id.cmp(&b.id))
        });
        Ok(items)
    }

    /// Scope references must name synced entities by stable ID (never `wN` / names).
    fn validate_todo_scope(
        &self,
        team_id: Option<&str>,
        workspace_id: Option<&str>,
    ) -> Result<(), TodoError> {
        if let Some(id) = team_id
            && !matches!(self.store.get_team(id), Ok(Some(_)))
        {
            return Err(TodoError::new(
                "unknown_team",
                format!("Team '{id}' not found"),
            ));
        }
        if let Some(id) = workspace_id
            && !matches!(self.store.get_workspace(id), Ok(Some(_)))
        {
            return Err(TodoError::new(
                "unknown_workspace",
                format!("Workspace '{id}' not found (use its ws-* id)"),
            ));
        }
        Ok(())
    }

    /// Resolve an assignee to a stable `pane-*` plus a display label snapshot.
    ///
    /// A Team alias is matched case-insensitively among members (within `team_id` when given);
    /// an alias bound to several different panes is rejected as ambiguous. An alias that no
    /// member bears is kept as a plain label (e.g. `user`).
    pub(crate) fn resolve_todo_assignee(
        &self,
        pane_id: Option<&str>,
        label: Option<&str>,
        team_id: Option<&str>,
    ) -> Result<ResolvedAssignee, TodoError> {
        let teams = self.store.list_teams().unwrap_or_default();
        let in_scope = |t: &&Team| team_id.is_none_or(|id| t.id == id);
        if let Some(pane) = non_empty(pane_id) {
            let member_alias = teams
                .iter()
                .filter(in_scope)
                .chain(teams.iter())
                .flat_map(|t| t.members.iter())
                .find(|m| m.pane_id.as_deref() == Some(pane))
                .and_then(|m| normalize_todo_label(&m.alias));
            let known = member_alias.is_some() || matches!(self.store.get_pane(pane), Ok(Some(_)));
            if !known {
                return Err(TodoError::new(
                    "unknown_assignee",
                    format!("Pane '{pane}' not found"),
                ));
            }
            return Ok(ResolvedAssignee {
                pane_id: Some(pane.to_string()),
                label: label.and_then(normalize_todo_label).or(member_alias),
            });
        }
        let Some(label) = label.and_then(normalize_todo_label) else {
            return Ok(ResolvedAssignee::default());
        };
        let matches: Vec<_> = teams
            .iter()
            .filter(in_scope)
            .flat_map(|t| t.members.iter())
            .filter(|m| {
                m.alias
                    .trim()
                    .trim_start_matches('@')
                    .eq_ignore_ascii_case(&label)
            })
            .collect();
        let panes: BTreeSet<&str> = matches
            .iter()
            .filter_map(|m| m.pane_id.as_deref())
            .collect();
        if panes.len() > 1 {
            return Err(TodoError::new(
                "ambiguous_assignee",
                format!(
                    "Alias '{label}' matches {} panes; pass team_id or a pane-* id",
                    panes.len()
                ),
            ));
        }
        let canonical = matches
            .first()
            .and_then(|m| normalize_todo_label(&m.alias))
            .unwrap_or(label);
        Ok(ResolvedAssignee {
            pane_id: panes.into_iter().next().map(str::to_string),
            label: Some(canonical),
        })
    }

    /// The Team (if any) whose member is bound to `pane_id` (or to its whole workspace).
    fn todo_caller_team(&self, pane_id: &str) -> Option<Team> {
        let pane_ws = self
            .store
            .get_pane(pane_id)
            .ok()
            .flatten()
            .map(|p| p.workspace_id);
        let teams = self.store.list_teams().ok()?;
        teams
            .iter()
            .find(|t| {
                t.members
                    .iter()
                    .any(|m| m.pane_id.as_deref() == Some(pane_id))
            })
            .or_else(|| {
                teams.iter().find(|t| {
                    t.members
                        .iter()
                        .any(|m| m.pane_id.is_none() && Some(&m.workspace_id) == pane_ws.as_ref())
                })
            })
            .cloned()
    }

    fn todo_caller_workspace(&self, pane_id: &str) -> Option<String> {
        self.store
            .get_pane(pane_id)
            .ok()
            .flatten()
            .map(|p| p.workspace_id)
            .filter(|w| !w.is_empty())
    }

    /// Publish `todo.updated` for Todos whose projection an inbound Mesh event changed (push,
    /// pull, or relay), so subscribers see remote edits without waiting for `mesh.synced`.
    pub(crate) fn spawn_remote_todo_events(self: &std::sync::Arc<Self>) {
        let mut changes = self.mesh.subscribe_todo_changes();
        let weak = std::sync::Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let ids = match changes.recv().await {
                    Ok(id) => vec![id],
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let Some(engine) = weak.upgrade() else { break };
                        engine.lagged_todo_ids()
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                };
                let Some(engine) = weak.upgrade() else { break };
                for id in ids {
                    if let Ok(Some(item)) = engine.store.get_todo(&id) {
                        let action = if item.deleted { "deleted" } else { "updated" };
                        engine.emit_todo_updated(&item, action);
                    }
                }
            }
        });
    }

    /// Change notices were dropped: re-announce every Todo, tombstones included, so a
    /// remote delete among the lost notices still reaches subscribers as `action=deleted`.
    fn lagged_todo_ids(&self) -> Vec<String> {
        self.store
            .list_todos_with_tombstones()
            .unwrap_or_default()
            .into_iter()
            .map(|t| t.id)
            .collect()
    }

    fn emit_todo_updated(&self, item: &TodoItem, action: &str) {
        self.emit_event(
            "todo.updated",
            &item.id,
            format!("Todo '{}' {action}", item.title),
            json!({ "todo": item, "action": action }),
        );
    }
}

// ============================================================================
// Pane-scoped MCP tools (`tmate_todo_*`)
// ============================================================================

pub(crate) const TODO_MCP_TOOLS: [&str; 4] = [
    "tmate_todo_list",
    "tmate_todo_add",
    "tmate_todo_update",
    "tmate_todo_delete",
];

pub(crate) fn todo_mcp_tool_definitions() -> Vec<Value> {
    let status_enum = json!(["pending", "in_progress", "blocked", "done"]);
    let priority_enum = json!(["p0", "p1", "p2"]);
    vec![
        json!({
            "name": "tmate_todo_list",
            "description": "List shared Teammate todos. Default scope is your Team (or all todos when you are not in a Team); done items are hidden unless include_done is true. Check this before starting work and keep it current with tmate_todo_update.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "scope": {
                        "type": "string",
                        "enum": ["mine", "team", "workspace", "all"],
                        "description": "mine = assigned to this pane; team = this pane's Team; workspace = this pane's workspace; all = every todo."
                    },
                    "assignee": {
                        "type": "string",
                        "description": "Optional Team alias (e.g. 'dev-win' or '@dev-win') or pane-* id."
                    },
                    "workspace_id": {
                        "type": "string",
                        "description": "Optional ws-* id: only that workspace's todos (scope then defaults to 'all')."
                    },
                    "status": { "type": "string", "enum": status_enum },
                    "include_done": { "type": "boolean", "description": "Include done todos (default false)." }
                }
            }
        }),
        json!({
            "name": "tmate_todo_add",
            "description": "Add a shared todo (one short line). Defaults to this pane's Team and workspace; the creator is recorded as this pane. Assign it by Team alias so the owner sees it in their list.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": "string", "description": "Single-line summary." },
                    "priority": { "type": "string", "enum": priority_enum, "description": "Default p2." },
                    "assignee": { "type": "string", "description": "Team alias (e.g. 'dev-win') or pane-* id." },
                    "note": { "type": "string", "description": "Optional detail, spec path, or commit." },
                    "workspace_id": { "type": "string", "description": "Optional ws-* id; '' for none." },
                    "team_id": { "type": "string", "description": "Optional team-* id; '' for none." }
                },
                "required": ["title"]
            }
        }),
        json!({
            "name": "tmate_todo_update",
            "description": "Update a shared todo by id: mark it in_progress when you start, blocked with a note when stuck, done when finished. Pass '' to clear note or assignee.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "todo-* id." },
                    "title": { "type": "string" },
                    "status": { "type": "string", "enum": status_enum },
                    "priority": { "type": "string", "enum": priority_enum },
                    "assignee": { "type": "string", "description": "Team alias or pane-* id; '' to unassign." },
                    "note": { "type": "string", "description": "'' clears the note." }
                },
                "required": ["id"]
            }
        }),
        json!({
            "name": "tmate_todo_delete",
            "description": "Delete a shared todo by id (prefer marking it done so the history stays visible).",
            "inputSchema": {
                "type": "object",
                "properties": { "id": { "type": "string", "description": "todo-* id." } },
                "required": ["id"]
            }
        }),
    ]
}

fn todo_to_mcp_row(item: &TodoItem) -> Value {
    let mut row = json!({
        "id": item.id,
        "title": item.title,
        "status": item.status.as_str(),
        "priority": item.priority.as_str(),
    });
    let obj = row.as_object_mut().expect("object");
    for (key, value) in [
        ("assignee", item.assignee_label.as_ref()),
        ("assignee_pane_id", item.assignee_pane_id.as_ref()),
        ("note", item.note.as_ref()),
        ("workspace_id", item.workspace_id.as_ref()),
        ("team_id", item.team_id.as_ref()),
        ("created_by_pane_id", item.created_by_pane_id.as_ref()),
    ] {
        if let Some(v) = value {
            obj.insert(key.into(), json!(v));
        }
    }
    if item.deleted {
        obj.insert("deleted".into(), json!(true));
    }
    row
}

fn mcp_result(resp: ClientResponse) -> (String, bool) {
    match resp {
        ClientResponse::Todo(item) => (todo_to_mcp_row(&item).to_string(), false),
        ClientResponse::Todos(items) => (
            Value::Array(items.iter().map(todo_to_mcp_row).collect()).to_string(),
            false,
        ),
        ClientResponse::Error { code, message } => (format!("{code}: {message}"), true),
        other => (format!("unexpected response: {other:?}"), true),
    }
}

/// Execute a `tmate_todo_*` tool; `None` when `tool_name` is not a Todo tool. `caller_pane` is
/// the pane bound to the MCP token and is the only trusted caller identity.
pub(crate) fn execute_todo_mcp_tool(
    engine: &TmatedEngine,
    tool_name: &str,
    args: &Value,
    caller_pane: Option<&str>,
) -> Option<(String, bool)> {
    if !TODO_MCP_TOOLS.contains(&tool_name) {
        return None;
    }
    let caller = non_empty(caller_pane).filter(|p| p.starts_with("pane-"));
    let raw = |key: &str| args.get(key).and_then(Value::as_str).map(str::to_string);
    let bad = |msg: String| Some((msg, true));
    let parse_status = |key: &str| -> Result<Option<TodoStatus>, String> {
        match non_empty(args.get(key).and_then(Value::as_str)) {
            None => Ok(None),
            Some(s) => TodoStatus::parse(s)
                .map(Some)
                .ok_or_else(|| format!("invalid {key} '{s}' (pending|in_progress|blocked|done)")),
        }
    };
    let parse_priority = || -> Result<Option<TodoPriority>, String> {
        match non_empty(args.get("priority").and_then(Value::as_str)) {
            None => Ok(None),
            Some(s) => TodoPriority::parse(s)
                .map(Some)
                .ok_or_else(|| format!("invalid priority '{s}' (p0|p1|p2)")),
        }
    };

    Some(match tool_name {
        "tmate_todo_list" => {
            let status = match parse_status("status") {
                Ok(s) => s,
                Err(e) => return bad(e),
            };
            let caller_team = caller.and_then(|p| engine.todo_caller_team(p));
            let workspace = non_empty(args.get("workspace_id").and_then(Value::as_str));
            let scope = non_empty(args.get("scope").and_then(Value::as_str))
                .map(str::to_ascii_lowercase)
                .unwrap_or_else(|| {
                    if caller_team.is_some() && workspace.is_none() {
                        "team"
                    } else {
                        "all"
                    }
                    .into()
                });
            let mut filter = TodoFilter {
                status,
                include_done: args.get("include_done").and_then(Value::as_bool) == Some(true),
                ..Default::default()
            };
            match scope.as_str() {
                "all" => {}
                "team" => match &caller_team {
                    Some(team) => filter.team_id = Some(team.id.clone()),
                    None => return bad("this pane is not in a Team; use scope 'all'".into()),
                },
                "workspace" => match caller.and_then(|p| engine.todo_caller_workspace(p)) {
                    Some(ws) => filter.workspace_id = Some(ws),
                    None => return bad("this pane has no workspace; use scope 'all'".into()),
                },
                "mine" => match caller {
                    Some(p) => match engine.resolve_todo_assignee(Some(p), None, None) {
                        Ok(a) => filter.assignees.push(a),
                        Err(e) => return Some(mcp_result(e.into())),
                    },
                    None => return bad("scope 'mine' needs a pane-bound caller".into()),
                },
                other => {
                    return bad(format!("invalid scope '{other}' (mine|team|workspace|all)"));
                }
            }
            if let Some(ws) = workspace {
                filter.workspace_id = Some(ws.to_string());
            }
            if let Some(raw) = non_empty(args.get("assignee").and_then(Value::as_str)) {
                let (pane, label) = split_assignee(raw);
                match engine.resolve_todo_assignee(
                    pane.as_deref(),
                    label.as_deref(),
                    filter
                        .team_id
                        .as_deref()
                        .or(caller_team.as_ref().map(|t| t.id.as_str())),
                ) {
                    Ok(a) => filter.assignees.push(a),
                    Err(e) => return Some(mcp_result(e.into())),
                }
            }
            match engine.list_todos_filtered(&filter) {
                Ok(items) => mcp_result(ClientResponse::Todos(items)),
                Err(e) => (format!("list_todos: {e}"), true),
            }
        }
        "tmate_todo_add" => {
            let Some(title) = raw("title") else {
                return bad("missing required argument 'title'".into());
            };
            let priority = match parse_priority() {
                Ok(p) => p,
                Err(e) => return bad(e),
            };
            let team_id = match raw("team_id") {
                Some(v) => Some(v),
                None => caller
                    .and_then(|p| engine.todo_caller_team(p))
                    .map(|t| t.id),
            };
            let workspace_id = match raw("workspace_id") {
                Some(v) => Some(v),
                None => caller.and_then(|p| engine.todo_caller_workspace(p)),
            };
            let (assignee_pane_id, assignee_label) = raw("assignee")
                .map(|a| split_assignee(&a))
                .unwrap_or_default();
            mcp_result(engine.handle_todo_request(
                ClientRequest::CreateTodo {
                    title,
                    priority,
                    note: raw("note"),
                    assignee_pane_id,
                    assignee_label,
                    workspace_id,
                    team_id,
                },
                caller,
            ))
        }
        "tmate_todo_update" => {
            let Some(id) = raw("id") else {
                return bad("missing required argument 'id'".into());
            };
            let (status, priority) = match (parse_status("status"), parse_priority()) {
                (Ok(s), Ok(p)) => (s, p),
                (Err(e), _) | (_, Err(e)) => return bad(e),
            };
            let (assignee_pane_id, assignee_label) = match raw("assignee") {
                Some(a) if a.trim().is_empty() => (Some(String::new()), Some(String::new())),
                Some(a) => split_assignee(&a),
                None => (None, None),
            };
            mcp_result(engine.handle_todo_request(
                ClientRequest::UpdateTodo {
                    id,
                    title: raw("title"),
                    status,
                    priority,
                    note: raw("note"),
                    assignee_pane_id,
                    assignee_label,
                    workspace_id: None,
                    team_id: None,
                },
                None,
            ))
        }
        "tmate_todo_delete" => {
            let Some(id) = raw("id") else {
                return bad("missing required argument 'id'".into());
            };
            mcp_result(engine.handle_todo_request(ClientRequest::DeleteTodo { id }, None))
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DaemonConfig;
    use tmate_domain::{PaneRecord, PaneStatus, TeamMember, WorkspaceRecord};

    async fn test_engine() -> (tempfile::TempDir, std::sync::Arc<TmatedEngine>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = DaemonConfig {
            data_dir: dir.path().to_path_buf(),
            config_dir: dir.path().to_path_buf(),
            ipc_endpoint: dir.path().join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".to_string(),
            sandbox_mode: true,
            node_name: Some("todo-test".to_string()),
            runner_binary: crate::find_sibling_runner_binary(),
            repo_root_hint: None,
        };
        let engine = TmatedEngine::initialize(cfg).await.expect("engine");
        (dir, engine)
    }

    fn member(alias: &str, ws: &str, pane: Option<&str>) -> TeamMember {
        TeamMember {
            id: format!("tm-{alias}"),
            server_id: "local".into(),
            workspace_id: ws.into(),
            pane_id: pane.map(str::to_string),
            alias: alias.into(),
            ..Default::default()
        }
    }

    /// Team `team-dev` (lead, dev-win, dev-linux) + Team `team-other` (a second dev-win).
    fn seed(engine: &TmatedEngine) {
        for (ws, pane) in [
            ("ws-lead", "pane-lead"),
            ("ws-win", "pane-win"),
            ("ws-linux", "pane-linux"),
            ("ws-x", "pane-x"),
        ] {
            engine
                .store
                .upsert_workspace(&WorkspaceRecord {
                    id: ws.into(),
                    primary_server_id: "local".into(),
                    ..Default::default()
                })
                .unwrap();
            engine
                .store
                .upsert_pane(&PaneRecord {
                    id: pane.into(),
                    workspace_id: ws.into(),
                    server_id: "local".into(),
                    status: PaneStatus::Running,
                    ..Default::default()
                })
                .unwrap();
        }
        engine
            .store
            .upsert_team(&Team {
                id: "team-dev".into(),
                name: "dev".into(),
                members: vec![
                    member("lead", "ws-lead", Some("pane-lead")),
                    member("dev-win", "ws-win", Some("pane-win")),
                    member("Dev-Linux", "ws-linux", Some("pane-linux")),
                ],
                ..Default::default()
            })
            .unwrap();
        engine
            .store
            .upsert_team(&Team {
                id: "team-other".into(),
                name: "other".into(),
                members: vec![member("dev-win", "ws-x", Some("pane-x"))],
                ..Default::default()
            })
            .unwrap();
    }

    fn call(engine: &TmatedEngine, tool: &str, args: Value, caller: Option<&str>) -> Value {
        let (text, is_error) =
            execute_todo_mcp_tool(engine, tool, &args, caller).expect("todo tool");
        assert!(!is_error, "{tool} failed: {text}");
        serde_json::from_str(&text).unwrap()
    }

    fn call_err(engine: &TmatedEngine, tool: &str, args: Value, caller: Option<&str>) -> String {
        let (text, is_error) =
            execute_todo_mcp_tool(engine, tool, &args, caller).expect("todo tool");
        assert!(is_error, "{tool} unexpectedly succeeded: {text}");
        text
    }

    fn titles(rows: &Value) -> Vec<String> {
        rows.as_array()
            .unwrap()
            .iter()
            .map(|r| r["title"].as_str().unwrap().to_string())
            .collect()
    }

    fn ids(rows: &Value) -> Vec<String> {
        let mut out = titles(rows);
        out.sort();
        out
    }

    #[tokio::test]
    async fn mcp_add_binds_creator_to_caller_pane_and_resolves_team_alias() {
        let (_dir, engine) = test_engine().await;
        seed(&engine);
        let row = call(
            &engine,
            "tmate_todo_add",
            json!({"title": "  ship\n todo  sync ", "assignee": "@DEV-LINUX", "priority": "p0",
                   "created_by_pane_id": "pane-spoofed"}),
            Some("pane-lead"),
        );
        assert_eq!(row["title"], "ship todo sync");
        assert_eq!(row["priority"], "p0");
        assert_eq!(
            row["created_by_pane_id"], "pane-lead",
            "creator is the token's pane"
        );
        assert_eq!(row["assignee_pane_id"], "pane-linux");
        assert_eq!(
            row["assignee"], "Dev-Linux",
            "label keeps the member's alias"
        );
        assert_eq!(row["team_id"], "team-dev", "defaults to the caller's Team");
        assert_eq!(
            row["workspace_id"], "ws-lead",
            "defaults to the caller's workspace"
        );

        // `dev-win` is ambiguous across Teams unless the caller's Team scopes it.
        let scoped = call(
            &engine,
            "tmate_todo_add",
            json!({"title": "win", "assignee": "dev-win"}),
            Some("pane-lead"),
        );
        assert_eq!(scoped["assignee_pane_id"], "pane-win");
        let err = call_err(
            &engine,
            "tmate_todo_add",
            json!({"title": "win", "assignee": "dev-win"}),
            None,
        );
        assert!(err.starts_with("ambiguous_assignee"), "{err}");

        // Unknown aliases stay plain labels; unknown panes and non-stable scopes are rejected.
        let user = call(
            &engine,
            "tmate_todo_add",
            json!({"title": "review", "assignee": "user"}),
            None,
        );
        assert_eq!(user["assignee"], "user");
        assert!(user.get("assignee_pane_id").is_none());
        assert!(user.get("created_by_pane_id").is_none());
        let err = call_err(
            &engine,
            "tmate_todo_add",
            json!({"title": "x", "assignee": "pane-nope"}),
            None,
        );
        assert!(err.starts_with("unknown_assignee"), "{err}");
        let err = call_err(
            &engine,
            "tmate_todo_add",
            json!({"title": "x", "workspace_id": "w1"}),
            None,
        );
        assert!(err.starts_with("unknown_workspace"), "{err}");
        let err = call_err(&engine, "tmate_todo_add", json!({"title": "  "}), None);
        assert!(err.starts_with("invalid_todo_title"), "{err}");

        // L1 carries no creator field at all: CLI/Desktop writes record none.
        match engine.handle_todo_request(
            ClientRequest::CreateTodo {
                title: "from cli".into(),
                priority: None,
                note: None,
                assignee_pane_id: None,
                assignee_label: Some("lead".into()),
                workspace_id: None,
                team_id: Some("team-dev".into()),
            },
            None,
        ) {
            ClientResponse::Todo(item) => {
                assert!(item.created_by_pane_id.is_none());
                assert_eq!(item.assignee_pane_id.as_deref(), Some("pane-lead"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn mcp_list_scopes_filters_and_done_visibility() {
        let (_dir, engine) = test_engine().await;
        seed(&engine);
        let add = |title: &str, assignee: &str, caller: &str| {
            call(
                &engine,
                "tmate_todo_add",
                json!({"title": title, "assignee": assignee}),
                Some(caller),
            )["id"]
                .as_str()
                .unwrap()
                .to_string()
        };
        add("a-linux", "dev-linux", "pane-lead");
        let done = add("b-linux-done", "dev-linux", "pane-lead");
        add("c-win", "dev-win", "pane-lead");
        add("d-other-team", "dev-win", "pane-x");
        call(
            &engine,
            "tmate_todo_update",
            json!({"id": done, "status": "Done"}),
            Some("pane-linux"),
        );

        let mine = call(
            &engine,
            "tmate_todo_list",
            json!({"scope": "mine"}),
            Some("pane-linux"),
        );
        assert_eq!(ids(&mine), ["a-linux"]);
        let mine_all = call(
            &engine,
            "tmate_todo_list",
            json!({"scope": "mine", "include_done": true}),
            Some("pane-linux"),
        );
        assert_eq!(
            titles(&mine_all),
            ["a-linux", "b-linux-done"],
            "done sorts last"
        );
        // `mine` + `assignee` is an intersection: naming someone else never lists their todos.
        let mine_and_other = call(
            &engine,
            "tmate_todo_list",
            json!({"scope": "mine", "assignee": "@dev-win"}),
            Some("pane-linux"),
        );
        assert!(ids(&mine_and_other).is_empty(), "{mine_and_other}");
        let mine_and_self = call(
            &engine,
            "tmate_todo_list",
            json!({"scope": "mine", "assignee": "dev-linux"}),
            Some("pane-linux"),
        );
        assert_eq!(ids(&mine_and_self), ["a-linux"]);
        let team_default = call(&engine, "tmate_todo_list", json!({}), Some("pane-lead"));
        assert_eq!(ids(&team_default), ["a-linux", "c-win"]);
        let other_team = call(&engine, "tmate_todo_list", json!({}), Some("pane-x"));
        assert_eq!(ids(&other_team), ["d-other-team"]);
        let by_alias = call(
            &engine,
            "tmate_todo_list",
            json!({"scope": "team", "assignee": "@dev-win"}),
            Some("pane-lead"),
        );
        assert_eq!(ids(&by_alias), ["c-win"]);
        let ws = call(
            &engine,
            "tmate_todo_list",
            json!({"scope": "workspace"}),
            Some("pane-x"),
        );
        assert_eq!(ids(&ws), ["d-other-team"]);
        // An explicit workspace_id widens the default scope to `all`, even for a Team member.
        let by_ws = call(
            &engine,
            "tmate_todo_list",
            json!({"workspace_id": "ws-x"}),
            Some("pane-lead"),
        );
        assert_eq!(ids(&by_ws), ["d-other-team"]);
        let team_and_ws = call(
            &engine,
            "tmate_todo_list",
            json!({"scope": "team", "workspace_id": "ws-x"}),
            Some("pane-lead"),
        );
        assert!(ids(&team_and_ws).is_empty(), "{team_and_ws}");
        let only_done = call(
            &engine,
            "tmate_todo_list",
            json!({"scope": "all", "status": "done"}),
            None,
        );
        assert_eq!(ids(&only_done), ["b-linux-done"]);
        let all = call(&engine, "tmate_todo_list", json!({"scope": "all"}), None);
        assert_eq!(all.as_array().unwrap().len(), 3);
        assert!(
            call_err(&engine, "tmate_todo_list", json!({"scope": "team"}), None)
                .contains("not in a Team")
        );
        assert!(
            call_err(&engine, "tmate_todo_list", json!({"scope": "mine"}), None)
                .contains("pane-bound")
        );
    }

    #[tokio::test]
    async fn remote_todo_changes_emit_todo_updated() {
        let (_dir, engine) = test_engine().await;
        let ev = |seq: u64, item: &TodoItem| tmate_domain::CausalEvent {
            origin_node_id: "node-remote".into(),
            origin_seq: seq,
            hlc: tmate_domain::HlcTimestamp {
                wall_ms: 1_000 * seq as i64,
                logical: 0,
                node_id: "node-remote".into(),
            },
            entity_type: "todo".into(),
            entity_id: item.id.clone(),
            payload_json: serde_json::to_string(item).unwrap(),
            extra: Default::default(),
        };
        let mut item = TodoItem {
            id: "todo-remote".into(),
            title: "from a peer".into(),
            ..Default::default()
        };
        let created = ev(1, &item);
        item.deleted = true;
        let deleted = ev(2, &item);
        let actions = || -> Vec<String> {
            engine
                .event_history
                .lock()
                .unwrap()
                .iter()
                .filter(|e| e.event_type == "todo.updated" && e.entity_id == "todo-remote")
                .map(|e| e.payload["action"].as_str().unwrap().to_string())
                .collect()
        };
        let wait_for = |n: usize| async move {
            for _ in 0..200 {
                if actions().len() >= n {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        engine
            .mesh
            .apply_causal_batch(std::slice::from_ref(&created))
            .unwrap();
        wait_for(1).await;
        engine.mesh.apply_causal_batch(&[created, deleted]).unwrap();
        wait_for(2).await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(actions(), ["updated", "deleted"], "a replay emits nothing");
    }

    #[tokio::test]
    async fn a_lagged_change_feed_still_announces_remote_deletes() {
        let (_dir, engine) = test_engine().await;
        let ev = |seq: u64, item: &TodoItem| tmate_domain::CausalEvent {
            origin_node_id: "node-remote".into(),
            origin_seq: seq,
            hlc: tmate_domain::HlcTimestamp {
                wall_ms: 1_000 * seq as i64,
                logical: 0,
                node_id: "node-remote".into(),
            },
            entity_type: "todo".into(),
            entity_id: item.id.clone(),
            payload_json: serde_json::to_string(item).unwrap(),
            extra: Default::default(),
        };
        let mut gone = TodoItem {
            id: "todo-gone".into(),
            title: "deleted remotely".into(),
            ..Default::default()
        };
        let mut batch = vec![ev(1, &gone)];
        gone.deleted = true;
        batch.push(ev(2, &gone));
        // Enough later notices to push the delete out of the 256-slot feed before the relay
        // task (same current-thread runtime) gets to run.
        for n in 0..300u64 {
            let item = TodoItem {
                id: format!("todo-filler-{n}"),
                title: "filler".into(),
                ..Default::default()
            };
            batch.push(ev(3 + n, &item));
        }
        engine.mesh.apply_causal_batch(&batch).unwrap();
        let deleted_announced = || {
            engine.event_history.lock().unwrap().iter().any(|e| {
                e.event_type == "todo.updated"
                    && e.entity_id == "todo-gone"
                    && e.payload["action"] == "deleted"
            })
        };
        for _ in 0..400 {
            if deleted_announced() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(deleted_announced(), "the lost delete is re-announced");
    }

    #[tokio::test]
    async fn update_clear_and_delete_emit_events_and_tombstone_is_final() {
        let (_dir, engine) = test_engine().await;
        seed(&engine);
        let created = call(
            &engine,
            "tmate_todo_add",
            json!({"title": "t", "assignee": "dev-linux", "note": "n"}),
            Some("pane-lead"),
        );
        let id = created["id"].as_str().unwrap().to_string();
        let updated = call(
            &engine,
            "tmate_todo_update",
            json!({"id": id, "status": "blocked", "note": "", "assignee": "", "title": "t2"}),
            Some("pane-linux"),
        );
        assert_eq!(updated["status"], "blocked");
        assert_eq!(updated["title"], "t2");
        assert!(updated.get("note").is_none() && updated.get("assignee").is_none());
        assert!(updated.get("assignee_pane_id").is_none());
        assert_eq!(
            updated["created_by_pane_id"], "pane-lead",
            "an update never rewrites the creator"
        );
        let err = call_err(
            &engine,
            "tmate_todo_update",
            json!({"id": id, "status": "nope"}),
            None,
        );
        assert!(err.contains("invalid status"), "{err}");

        let deleted = call(&engine, "tmate_todo_delete", json!({"id": id}), None);
        assert_eq!(deleted["deleted"], true);
        assert!(
            call(
                &engine,
                "tmate_todo_list",
                json!({"scope": "all", "include_done": true}),
                None
            )
            .as_array()
            .unwrap()
            .is_empty()
        );
        let err = call_err(
            &engine,
            "tmate_todo_update",
            json!({"id": id, "status": "done"}),
            None,
        );
        assert!(err.starts_with("todo_not_found"), "{err}");
        let err = call_err(&engine, "tmate_todo_delete", json!({"id": id}), None);
        assert!(err.starts_with("todo_not_found"), "{err}");

        let events: Vec<_> = engine
            .event_history
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.event_type == "todo.updated" && e.entity_id == id)
            .map(|e| e.payload["action"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(events, ["created", "updated", "deleted"]);
        let causal = engine
            .store
            .list_causal_events_of_type_after("todo", 0)
            .unwrap()
            .len();
        assert_eq!(causal, 3, "each write replicates exactly once");
    }

    #[test]
    fn todo_tools_are_listed_and_routed_only_by_name() {
        let names: Vec<String> = todo_mcp_tool_definitions()
            .iter()
            .map(|d| d["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(names, TODO_MCP_TOOLS);
    }
}
