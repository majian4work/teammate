//! `tmate todo` — shared, synced Todos (`docs/design/todo/TODO_PANEL.md`).

use clap::Subcommand;
use tmate_client::TmateClient;
use tmate_domain::{TodoItem, TodoPriority, TodoStatus};
use tmate_protocol::ClientRequest;

#[derive(Debug, Subcommand)]
pub(crate) enum TodoCmd {
    /// List open todos (newest first within each priority).
    Ls {
        /// Include done todos.
        #[arg(long)]
        all: bool,
        /// Only todos assigned to this Team alias (`dev-win` / `@dev-win`) or `pane-*` id.
        #[arg(long)]
        assignee: Option<String>,
        /// Only todos of this Team (`team-*` id).
        #[arg(long)]
        team_id: Option<String>,
    },
    /// Add a todo.
    Add {
        title: String,
        #[arg(long, value_parser = parse_priority)]
        priority: Option<TodoPriority>,
        /// Team alias or `pane-*` id.
        #[arg(long)]
        assignee: Option<String>,
        #[arg(long)]
        note: Option<String>,
        /// Group under a Team (`team-*` id).
        #[arg(long)]
        team_id: Option<String>,
        /// Group under a workspace (`ws-*` id).
        #[arg(long)]
        workspace_id: Option<String>,
    },
    /// Update a todo; pass an empty string to clear `--note` / `--assignee`.
    Update {
        id: String,
        #[arg(long, value_parser = parse_status)]
        status: Option<TodoStatus>,
        #[arg(long, value_parser = parse_priority)]
        priority: Option<TodoPriority>,
        #[arg(long)]
        assignee: Option<String>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        note: Option<String>,
    },
    /// Delete a todo.
    Rm { id: String },
}

fn parse_status(raw: &str) -> Result<TodoStatus, String> {
    TodoStatus::parse(raw).ok_or_else(|| "expected pending|in_progress|blocked|done".to_string())
}

fn parse_priority(raw: &str) -> Result<TodoPriority, String> {
    TodoPriority::parse(raw).ok_or_else(|| "expected p0|p1|p2".to_string())
}

/// `pane-*` is a stable pane id; anything else is a Team alias resolved by `tmated`.
fn split_assignee(raw: String) -> (Option<String>, Option<String>) {
    if raw.trim().starts_with("pane-") {
        (Some(raw.trim().to_string()), None)
    } else {
        (None, Some(raw))
    }
}

fn format_todo_line(t: &TodoItem) -> String {
    let mut line = format!(
        "{}\t{}\t{}\t{}",
        t.id,
        t.priority.as_str(),
        t.status.as_str(),
        t.title
    );
    if let Some(who) = t.assignee_label.as_ref().or(t.assignee_pane_id.as_ref()) {
        line.push_str(&format!("\t→ {who}"));
    }
    line
}

pub(crate) async fn run(client: &TmateClient, action: TodoCmd, json: bool) -> anyhow::Result<()> {
    let print_item = |item: &TodoItem| -> anyhow::Result<()> {
        if json {
            println!("{}", serde_json::to_string_pretty(item)?);
        } else {
            println!("{}", format_todo_line(item));
        }
        Ok(())
    };
    match action {
        TodoCmd::Ls {
            all,
            assignee,
            team_id,
        } => {
            let todos = client.list_todos(team_id, None, assignee, all).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&todos)?);
            } else if todos.is_empty() {
                println!("No open todos. Add one with `tmate todo add <title>`.");
            } else {
                for t in &todos {
                    println!("{}", format_todo_line(t));
                }
            }
        }
        TodoCmd::Add {
            title,
            priority,
            assignee,
            note,
            team_id,
            workspace_id,
        } => {
            let (assignee_pane_id, assignee_label) =
                assignee.map(split_assignee).unwrap_or_default();
            let item = client
                .mutate_todo(ClientRequest::CreateTodo {
                    title,
                    priority,
                    note,
                    assignee_pane_id,
                    assignee_label,
                    workspace_id,
                    team_id,
                })
                .await?;
            print_item(&item)?;
        }
        TodoCmd::Update {
            id,
            status,
            priority,
            assignee,
            title,
            note,
        } => {
            let (assignee_pane_id, assignee_label) = match assignee {
                Some(a) if a.trim().is_empty() => (Some(String::new()), Some(String::new())),
                Some(a) => split_assignee(a),
                None => (None, None),
            };
            let item = client
                .mutate_todo(ClientRequest::UpdateTodo {
                    id,
                    title,
                    status,
                    priority,
                    note,
                    assignee_pane_id,
                    assignee_label,
                    workspace_id: None,
                    team_id: None,
                })
                .await?;
            print_item(&item)?;
        }
        TodoCmd::Rm { id } => {
            let item = client.mutate_todo(ClientRequest::DeleteTodo { id }).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&item)?);
            } else {
                println!("Deleted {} ({})", item.id, item.title);
            }
        }
    }
    Ok(())
}
