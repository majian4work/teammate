//! Synced, agent-managed Todo items (`docs/design/todo/TODO_PANEL.md`).
//!
//! Replicated over L3 causal sync as `entity_type = "todo"` (HLC last-writer-wins, sticky
//! `deleted` tombstone). Cross-machine references use stable IDs only (`todo-*`, `pane-*`,
//! `ws-*`, `team-*`).

use serde::{Deserialize, Serialize};

/// Maximum title length in characters (titles are single-line summaries).
pub const TODO_TITLE_MAX_CHARS: usize = 200;
/// Maximum note length in characters.
pub const TODO_NOTE_MAX_CHARS: usize = 2000;
/// Maximum assignee display label length in characters.
pub const TODO_LABEL_MAX_CHARS: usize = 64;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    #[default]
    Pending,
    InProgress,
    Blocked,
    Done,
}

impl TodoStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Blocked => "blocked",
            Self::Done => "done",
        }
    }

    /// Lenient parse for CLI / MCP input (`in-progress`, `In Progress`, `doing` …).
    pub fn parse(raw: &str) -> Option<Self> {
        let norm: String = raw
            .trim()
            .chars()
            .filter(|c| !matches!(c, '_' | '-' | ' '))
            .flat_map(char::to_lowercase)
            .collect();
        match norm.as_str() {
            "pending" | "todo" | "open" => Some(Self::Pending),
            "inprogress" | "doing" | "active" => Some(Self::InProgress),
            "blocked" => Some(Self::Blocked),
            "done" | "completed" | "closed" => Some(Self::Done),
            _ => None,
        }
    }
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TodoPriority {
    P0,
    P1,
    #[default]
    P2,
}

impl TodoPriority {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::P0 => "p0",
            Self::P1 => "p1",
            Self::P2 => "p2",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "p0" | "0" => Some(Self::P0),
            "p1" | "1" => Some(Self::P1),
            "p2" | "2" => Some(Self::P2),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TodoItem {
    /// Stable `todo-<hex>` identifier.
    pub id: String,
    pub title: String,
    pub status: TodoStatus,
    pub priority: TodoPriority,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Stable `pane-*` of the assigned agent, when bound to a known pane.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignee_pane_id: Option<String>,
    /// Display alias snapshot (e.g. `dev-win`) so offline/historical todos keep a readable group.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignee_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub team_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by_pane_id: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    /// Tombstone for L3 sync: once set, the item never comes back.
    pub deleted: bool,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Normalize a title into a trimmed single line; `None` when empty after normalization.
pub fn normalize_todo_title(raw: &str) -> Option<String> {
    let line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return None;
    }
    Some(truncate_chars(&line, TODO_TITLE_MAX_CHARS))
}

/// Normalize an optional free-text note; empty (after trim) clears it.
pub fn normalize_todo_note(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| truncate_chars(trimmed, TODO_NOTE_MAX_CHARS))
}

/// Normalize an assignee label / alias (`@dev-win` → `dev-win`); empty clears it.
pub fn normalize_todo_label(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches('@').trim();
    (!trimmed.is_empty()).then(|| truncate_chars(trimmed, TODO_LABEL_MAX_CHARS))
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn todo_item_minimal_json_uses_defaults_and_keeps_unknown_fields() {
        let item: TodoItem =
            serde_json::from_str(r#"{"id":"todo-1","title":"x","future_field":{"a":1}}"#).unwrap();
        assert_eq!(item.status, TodoStatus::Pending);
        assert_eq!(item.priority, TodoPriority::P2);
        assert!(!item.deleted);
        let back = serde_json::to_value(&item).unwrap();
        assert_eq!(
            back["future_field"]["a"], 1,
            "extra must survive N-1 relays"
        );
    }

    #[test]
    fn todo_title_and_label_normalization() {
        assert_eq!(
            normalize_todo_title("  fix\n  the\tbug  ").as_deref(),
            Some("fix the bug")
        );
        assert_eq!(normalize_todo_title(" \n "), None);
        let long = "a".repeat(TODO_TITLE_MAX_CHARS + 10);
        assert_eq!(
            normalize_todo_title(&long).unwrap().chars().count(),
            TODO_TITLE_MAX_CHARS
        );
        assert_eq!(
            normalize_todo_label(" @dev-win ").as_deref(),
            Some("dev-win")
        );
        assert_eq!(normalize_todo_label("@"), None);
        assert_eq!(normalize_todo_note("  "), None);
    }

    #[test]
    fn todo_status_and_priority_parse_leniently() {
        assert_eq!(
            TodoStatus::parse("In-Progress"),
            Some(TodoStatus::InProgress)
        );
        assert_eq!(
            TodoStatus::parse("in_progress"),
            Some(TodoStatus::InProgress)
        );
        assert_eq!(TodoStatus::parse("DONE"), Some(TodoStatus::Done));
        assert_eq!(TodoStatus::parse("nope"), None);
        assert_eq!(TodoPriority::parse("P0"), Some(TodoPriority::P0));
        assert_eq!(TodoPriority::parse("p3"), None);
    }
}
