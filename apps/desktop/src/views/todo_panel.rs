//! Synced Todo drawer tool (`docs/design/todo/TODO_PANEL.md` §4).
//!
//! The owner `tmated` is the single source of truth: this view keeps a push-fed cache
//! (`todo.updated` subscription events, seeded once at startup / L1 reconnect / when the Todo
//! tool opens) and never polls. Every mutation is an async L1 request.
//!
//! Ordering never compares payload wall clocks (`updated_at_ms` may tie or run backwards across
//! machines; storage merges by HLC with a sticky tombstone), and the wire carries no HLC. The
//! daemon emits `todo.updated` only after storage committed the change, but commits and
//! broadcasts are not one atomic order, so a live push (or reply) may carry an older value than
//! one already shown. Tombstones are final and apply at once; every live value is confirmed by a
//! `ListTodos` issued after it arrived (it reads a store at least as new), coalesced to one
//! request in flight. Ordering uses only a local arrival counter (`change_seq`).

use super::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use tmate_domain::{TodoItem, TodoPriority, TodoStatus};
use tmate_protocol::ClientRequest;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum TodoGrouping {
    #[default]
    ByAgent,
    ByStatus,
    Flat,
}

impl TodoGrouping {
    pub(crate) fn next(self) -> Self {
        match self {
            Self::ByAgent => Self::ByStatus,
            Self::ByStatus => Self::Flat,
            Self::Flat => Self::ByAgent,
        }
    }

    fn label_key(self) -> TextKey {
        match self {
            Self::ByAgent => TextKey::TodoGroupByAgent,
            Self::ByStatus => TextKey::TodoGroupByStatus,
            Self::Flat => TextKey::TodoGroupFlat,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TodoScope {
    Current,
    All,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TodoInputMode {
    Add,
    Edit(String),
}

#[derive(Debug, Clone)]
pub(crate) struct TodoMenu {
    pub(crate) todo_id: String,
    /// Right-click point; the menu is placed from it at render (`todo_menu_origin`).
    pub(crate) position: Point<Pixels>,
    pub(crate) viewport: Size<Pixels>,
    pub(crate) assigning: bool,
    pub(crate) confirming_delete: bool,
}

/// The Todo drawer context a draft, context menu, or delete confirmation was opened in. The
/// `Current`/`All` scope is part of it: a draft's ownership follows the scope it was typed in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TodoAnchor {
    Global,
    Workspace(String, TodoScope),
    Team(String, TodoScope),
}

/// A transient Todo control acts only while the drawer still shows the context it was opened in.
pub(crate) fn todo_transient_live(bound: Option<&TodoAnchor>, now: Option<&TodoAnchor>) -> bool {
    bound.is_some() && bound == now
}

/// Anchor of the shown drawer: `key` is `(is_team, id)` of its Workspace/Team, if any.
pub(crate) fn todo_anchor_of(
    key: Option<(bool, String)>,
    scope_override: Option<TodoScope>,
) -> TodoAnchor {
    let scope = effective_scope(key.is_some(), scope_override);
    match key {
        None => TodoAnchor::Global,
        Some((true, id)) => TodoAnchor::Team(id, scope),
        Some((false, id)) => TodoAnchor::Workspace(id, scope),
    }
}

#[derive(Debug, Default)]
pub(crate) struct TodoPanelState {
    /// Cache keyed by stable `todo-*` id (deleted ids are held back by `deleted_ids`).
    pub(crate) items: BTreeMap<String, TodoItem>,
    /// Local arrival counter of applied changes (pushes and own replies); never a wall clock.
    pub(crate) change_seq: u64,
    /// `todo-*` id → `change_seq` of its latest locally applied change (kept after a list
    /// merge drops a tombstone, so a stale reply still cannot revive it).
    pub(crate) touched: HashMap<String, u64>,
    /// Sticky local deletion barrier: ids seen deleted (tombstone push/reply, or omitted by a
    /// full list). Storage deletes are final, so no later push, reply, or list revives them.
    pub(crate) deleted_ids: HashSet<String>,
    pub(crate) loaded: bool,
    /// The last seed failed before anything loaded: show an error with Retry, not the empty state.
    pub(crate) load_failed: bool,
    pub(crate) fetch_gen: u64,
    /// `change_seq` when the in-flight `ListTodos` was issued.
    pub(crate) fetch_seq: u64,
    pub(crate) fetch_in_flight: bool,
    /// `change_seq` of the latest live push/reply, which a list issued after it must confirm.
    pub(crate) confirm_seq: u64,
    /// `fetch_seq` of the latest list that landed.
    pub(crate) confirmed_seq: u64,
    /// A caller (open, resync, confirm) asked for a list while one was in flight: issue exactly
    /// one more when it lands, so every entry shares the single in-flight slot.
    pub(crate) refetch_pending: bool,
    /// Refresh debt ledger: every explicit trigger (startup, open, resync, confirm, NotFound)
    /// bumps `debt_seq`; a list issued at `fetch_debt_seq` settles it only once it lands, so a
    /// failed list keeps the debt and retries instead of silently returning to idle.
    pub(crate) debt_seq: u64,
    pub(crate) fetch_debt_seq: u64,
    pub(crate) settled_debt_seq: u64,
    /// Consecutive failed lists since the last success (bounds the confirm retry backoff).
    pub(crate) fetch_failures: u32,
    /// A backoff retry timer is scheduled: event-driven confirms reuse it instead of issuing
    /// early or restarting the budget (only an exhausted backoff is restarted by an event).
    pub(crate) retry_armed: bool,
    pub(crate) anchor: Option<TodoAnchor>,
    pub(crate) grouping: TodoGrouping,
    pub(crate) scope_override: Option<TodoScope>,
    pub(crate) collapsed_groups: HashSet<String>,
    pub(crate) completed_open: bool,
    pub(crate) expanded: HashSet<String>,
    pub(crate) input_mode: Option<TodoInputMode>,
    pub(crate) menu: Option<TodoMenu>,
}

/// The Workspace or Team the Todo drawer is currently attached to (`Current` scope).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TodoContext {
    Workspace {
        id: String,
        pane_ids: HashSet<String>,
    },
    Team {
        id: String,
        pane_ids: HashSet<String>,
    },
}

pub(crate) fn todo_in_scope(item: &TodoItem, ctx: Option<&TodoContext>) -> bool {
    let (id, own, pane_ids) = match ctx {
        None => return true,
        Some(TodoContext::Workspace { id, pane_ids }) => (id, &item.workspace_id, pane_ids),
        Some(TodoContext::Team { id, pane_ids }) => (id, &item.team_id, pane_ids),
    };
    own.as_deref() == Some(id.as_str())
        || item
            .assignee_pane_id
            .as_deref()
            .is_some_and(|p| pane_ids.contains(p))
}

pub(crate) fn effective_scope(has_ctx: bool, scope_override: Option<TodoScope>) -> TodoScope {
    if !has_ctx {
        return TodoScope::All;
    }
    scope_override.unwrap_or(TodoScope::Current)
}

pub(crate) fn visible_todos<'a>(
    items: &'a BTreeMap<String, TodoItem>,
    ctx: Option<&TodoContext>,
    scope: TodoScope,
) -> Vec<&'a TodoItem> {
    let ctx = match scope {
        TodoScope::Current => ctx,
        TodoScope::All => None,
    };
    items
        .values()
        .filter(|t| !t.deleted && todo_in_scope(t, ctx))
        .collect()
}

pub(crate) fn todo_open_count(items: &[&TodoItem]) -> usize {
    items
        .iter()
        .filter(|t| !t.deleted && t.status != TodoStatus::Done)
        .count()
}

/// Compact rail badge text; `None` hides the badge entirely (no `0`).
pub(crate) fn badge_label(open: usize) -> Option<String> {
    match open {
        0 => None,
        1..=99 => Some(open.to_string()),
        _ => Some("99+".to_string()),
    }
}

/// Status icon click cycle: Pending → InProgress → Done → Pending; Blocked resumes to InProgress.
pub(crate) fn todo_next_status(status: TodoStatus) -> TodoStatus {
    match status {
        TodoStatus::Pending | TodoStatus::Blocked => TodoStatus::InProgress,
        TodoStatus::InProgress => TodoStatus::Done,
        TodoStatus::Done => TodoStatus::Pending,
    }
}

fn status_rank(status: TodoStatus) -> u8 {
    match status {
        TodoStatus::InProgress => 0,
        TodoStatus::Blocked => 1,
        TodoStatus::Pending => 2,
        TodoStatus::Done => 3,
    }
}

fn cmp_rows(a: &TodoItem, b: &TodoItem) -> std::cmp::Ordering {
    status_rank(a.status)
        .cmp(&status_rank(b.status))
        .then(a.priority.cmp(&b.priority))
        .then(b.updated_at_ms.cmp(&a.updated_at_ms))
        .then(a.id.cmp(&b.id))
}

/// Display label of an assignee: alias snapshot first, then the bound pane id.
pub(crate) fn assignee_display(item: &TodoItem) -> Option<String> {
    let label = item
        .assignee_label
        .as_deref()
        .map(|l| l.trim().trim_start_matches('@'))
        .filter(|l| !l.is_empty());
    label
        .map(str::to_string)
        .or_else(|| item.assignee_pane_id.clone().filter(|p| !p.is_empty()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TodoGroupHead {
    /// `None` is the `Unassigned` bucket.
    Agent(Option<String>),
    Status(TodoStatus),
    /// Flat list: no header row.
    None,
}

#[derive(Debug)]
pub(crate) struct TodoGroup<'a> {
    pub(crate) key: String,
    pub(crate) head: TodoGroupHead,
    pub(crate) items: Vec<&'a TodoItem>,
    pub(crate) active: usize,
    pub(crate) open: usize,
}

/// Groups the open (non-Done) todos; Done items go to the separate `Completed` section
/// (returned second, newest first).
pub(crate) fn group_todos<'a>(
    items: &[&'a TodoItem],
    grouping: TodoGrouping,
) -> (Vec<TodoGroup<'a>>, Vec<&'a TodoItem>) {
    let mut completed: Vec<&TodoItem> = items
        .iter()
        .copied()
        .filter(|t| t.status == TodoStatus::Done)
        .collect();
    completed.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms).then(a.id.cmp(&b.id)));
    let open: Vec<&TodoItem> = items
        .iter()
        .copied()
        .filter(|t| t.status != TodoStatus::Done)
        .collect();

    let mut groups: Vec<TodoGroup> = Vec::new();
    match grouping {
        TodoGrouping::ByAgent => {
            for item in open {
                let label = assignee_display(item);
                let key = label.as_deref().map(str::to_lowercase).unwrap_or_default();
                match groups.iter_mut().find(|g| g.key == key) {
                    Some(g) => g.items.push(item),
                    None => groups.push(TodoGroup {
                        key,
                        head: TodoGroupHead::Agent(label),
                        items: vec![item],
                        active: 0,
                        open: 0,
                    }),
                }
            }
        }
        TodoGrouping::ByStatus => {
            for status in [
                TodoStatus::InProgress,
                TodoStatus::Blocked,
                TodoStatus::Pending,
            ] {
                let members: Vec<&TodoItem> = open
                    .iter()
                    .copied()
                    .filter(|t| t.status == status)
                    .collect();
                if !members.is_empty() {
                    groups.push(TodoGroup {
                        key: status.as_str().to_string(),
                        head: TodoGroupHead::Status(status),
                        items: members,
                        active: 0,
                        open: 0,
                    });
                }
            }
        }
        TodoGrouping::Flat => {
            if !open.is_empty() {
                groups.push(TodoGroup {
                    key: String::new(),
                    head: TodoGroupHead::None,
                    items: open,
                    active: 0,
                    open: 0,
                });
            }
        }
    }
    for g in &mut groups {
        g.items.sort_by(|a, b| cmp_rows(a, b));
        g.active = g
            .items
            .iter()
            .filter(|t| t.status == TodoStatus::InProgress)
            .count();
        g.open = g.items.len();
    }
    if grouping == TodoGrouping::ByAgent {
        // Groups with running work first, `Unassigned` last, then case-insensitive alias.
        groups.sort_by(|a, b| {
            let unassigned = |g: &TodoGroup| matches!(g.head, TodoGroupHead::Agent(None));
            (a.active == 0)
                .cmp(&(b.active == 0))
                .then(unassigned(a).cmp(&unassigned(b)))
                .then(a.key.cmp(&b.key))
        });
    }
    (groups, completed)
}

impl TodoPanelState {
    /// Records that a fresh list is owed (kept until a list issued after it lands).
    pub(crate) fn owe_refresh(&mut self) {
        self.debt_seq += 1;
    }

    /// Event-driven refresh debt (a mutation answered `todo_not_found`): always owed, but
    /// issued now with a fresh budget only when no backoff retry is pending; a pending timer
    /// settles it on its own schedule, so repeated clicks cannot pre-empt or reset the backoff.
    pub(crate) fn owe_event_refresh(&mut self) -> bool {
        self.owe_refresh();
        if self.retry_armed {
            return false;
        }
        self.fetch_failures = 0;
        true
    }

    fn refresh_owed(&self) -> bool {
        self.debt_seq > self.settled_debt_seq
    }

    fn record_change(&mut self, id: &str) {
        self.change_seq += 1;
        self.touched.insert(id.to_string(), self.change_seq);
    }

    /// Authoritative-order `todo.updated` push, applied in arrival order whatever its
    /// `updated_at_ms` (slow clocks and same-millisecond edits included). Only a revive of a
    /// tombstone is refused. A live value may still be older than one already shown, so it asks
    /// for a confirming list (`needs_confirm`); a tombstone is final and needs none.
    pub(crate) fn apply_push(&mut self, item: TodoItem) -> bool {
        if !item.deleted && self.deleted_ids.contains(&item.id) {
            return false;
        }
        let changed = match self.items.get(&item.id) {
            Some(existing) => existing != &item,
            None => true,
        };
        if item.deleted {
            self.deleted_ids.insert(item.id.clone());
        }
        self.record_change(&item.id);
        if !item.deleted {
            self.confirm_seq = self.change_seq;
        }
        if changed {
            self.items.insert(item.id.clone(), item);
        }
        changed
    }

    /// A live value arrived after the last list was issued, or a refresh debt (e.g. a clean row
    /// answered `todo_not_found`) is still unsettled after its bounded retries ran out: the next
    /// event (tombstone or refused revive included) asks for one more `ListTodos`. Event-driven,
    /// one in flight at a time — never a poll.
    pub(crate) fn needs_confirm(&self) -> bool {
        !self.fetch_in_flight
            && !self.retry_armed
            && (self.confirm_seq > self.confirmed_seq || self.refresh_owed())
    }

    /// Reply to an own mutation issued at `issued_seq`: dropped when a push (or a later reply)
    /// for the same todo already arrived, since that one is at least as recent.
    pub(crate) fn apply_reply(&mut self, item: TodoItem, issued_seq: u64) -> bool {
        if self
            .touched
            .get(&item.id)
            .is_some_and(|&seq| seq > issued_seq)
        {
            return false;
        }
        self.apply_push(item)
    }

    /// Replaces the cache with a full `ListTodos` response issued at `fetch_seq`, except for
    /// todos that changed locally while it was in flight (kept until a later list confirms them,
    /// whether the list shows a different value or omits them). The list (all non-deleted todos)
    /// never clears the deletion barrier: listed ids already deleted locally stay deleted, and a
    /// locally live todo the list omits (unchanged since the fetch) was deleted in storage.
    ///
    /// Returns `true` when a live value arrived after this list was issued: arrival order cannot
    /// tell whether it is newer than the list, so the caller fetches once more; that fetch no
    /// longer counts it as in flight and settles it either way.
    pub(crate) fn merge_list(&mut self, list: Vec<TodoItem>, fetch_seq: u64) -> bool {
        let mut merged: BTreeMap<String, TodoItem> = list
            .into_iter()
            .filter(|t| !t.deleted && !self.deleted_ids.contains(&t.id))
            .map(|t| (t.id.clone(), t))
            .collect();
        for (id, local) in &self.items {
            let raced = self.touched.get(id).is_some_and(|&seq| seq > fetch_seq);
            if raced {
                merged.insert(id.clone(), local.clone());
            } else if !local.deleted && !merged.contains_key(id) {
                self.deleted_ids.insert(id.clone());
            }
        }
        self.items = merged;
        self.confirmed_seq = self.confirmed_seq.max(fetch_seq);
        self.confirm_seq > fetch_seq
    }

    /// Claims the single in-flight `ListTodos` slot: `Some((generation, fetch_seq))` to issue,
    /// or `None` when one is already in flight (that one is followed by exactly one more).
    pub(crate) fn begin_fetch(&mut self) -> Option<(u64, u64)> {
        if self.fetch_in_flight {
            self.refetch_pending = true;
            return None;
        }
        self.fetch_gen = self.fetch_gen.wrapping_add(1);
        self.fetch_seq = self.change_seq;
        self.fetch_debt_seq = self.debt_seq;
        self.fetch_in_flight = true;
        self.retry_armed = false;
        self.load_failed = false;
        Some((self.fetch_gen, self.fetch_seq))
    }

    /// Lands the list issued as `generation` (`None` = the RPC failed) and says what to do
    /// next; `None` when a newer fetch superseded it. A failure leaves unconfirmed live values
    /// marked dirty (`confirm_seq` stays ahead) and retries them on a bounded backoff; past
    /// the bound the next push, reply, open, or resync retries.
    pub(crate) fn land_fetch(
        &mut self,
        generation: u64,
        list: Option<Vec<TodoItem>>,
    ) -> Option<TodoFetchNext> {
        if self.fetch_gen != generation {
            return None;
        }
        self.fetch_in_flight = false;
        let pending = std::mem::take(&mut self.refetch_pending);
        let Some(list) = list else {
            if !self.loaded {
                self.load_failed = true;
            }
            self.fetch_failures = self.fetch_failures.saturating_add(1);
            let dirty = pending
                || self.refresh_owed()
                || (self.loaded && self.confirm_seq > self.confirmed_seq);
            return Some(match todo_retry_delay(self.fetch_failures) {
                Some(delay) if dirty => {
                    self.retry_armed = true;
                    TodoFetchNext::RetryAfter(delay)
                }
                _ => TodoFetchNext::Idle,
            });
        };
        let fetch_seq = self.fetch_seq;
        let unconfirmed = self.merge_list(list, fetch_seq);
        self.loaded = true;
        self.fetch_failures = 0;
        self.settled_debt_seq = self.settled_debt_seq.max(self.fetch_debt_seq);
        Some(if unconfirmed || pending || self.refresh_owed() {
            TodoFetchNext::Refetch
        } else {
            TodoFetchNext::Idle
        })
    }

    /// What actually follows a landed list: nothing while the Todo tool is hidden. Its debt
    /// stays owed and the next open edge lists again with a fresh budget.
    pub(crate) fn follow_up(&mut self, next: TodoFetchNext, shown: bool) -> TodoFetchNext {
        if shown {
            return next;
        }
        self.retry_armed = false;
        TodoFetchNext::Idle
    }

    /// A backoff timer armed after the failed list `generation` fired: retry only if no fetch
    /// superseded it and the Todo tool is still shown; a hidden tool disarms it.
    pub(crate) fn retry_due(&mut self, generation: u64, shown: bool) -> bool {
        if self.fetch_gen != generation || self.fetch_in_flight || !self.retry_armed {
            return false;
        }
        if !shown {
            self.retry_armed = false;
        }
        shown
    }
}

/// What follows a landed `ListTodos`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TodoFetchNext {
    Idle,
    Refetch,
    RetryAfter(std::time::Duration),
}

const TODO_RETRY_MAX: u32 = 5;

/// Backoff before retrying the `failures`-th consecutive failed list: 1s, 2s, 4s, 8s, 16s,
/// then give up until the next event-driven trigger.
pub(crate) fn todo_retry_delay(failures: u32) -> Option<std::time::Duration> {
    (1..=TODO_RETRY_MAX)
        .contains(&failures)
        .then(|| std::time::Duration::from_secs(1 << (failures - 1)))
}

pub(crate) const TODO_MENU_W: f32 = 184.0;
const TODO_MENU_MARGIN: f32 = 8.0;

/// `p_1` padding + border around the menu rows.
const TODO_MENU_CHROME: f32 = 10.0;

/// Estimated menu height: `p_1` + border, `py_1` text_xs rows with 2px gaps, 1px separators.
pub(crate) fn todo_menu_height(rows: usize, separators: usize) -> f32 {
    TODO_MENU_CHROME + rows as f32 * 26.0 + separators as f32 * 7.0
}

/// Menu height bounded by the window (8px margin on both edges); the rows scroll beyond it.
pub(crate) fn todo_menu_fit_height(natural: f32, viewport_h: f32) -> f32 {
    natural
        .min(viewport_h - 2.0 * TODO_MENU_MARGIN)
        .max(TODO_MENU_CHROME + 26.0)
}

/// Top-left of a context menu opened at `click`: flips left/up when it would cross the right or
/// bottom window edge, then keeps an 8px margin on every side.
pub(crate) fn todo_menu_origin(
    click: Point<Pixels>,
    menu: Size<Pixels>,
    viewport: Size<Pixels>,
) -> Point<Pixels> {
    let (cx, cy) = (f32::from(click.x), f32::from(click.y));
    let (mw, mh) = (f32::from(menu.width), f32::from(menu.height));
    let (vw, vh) = (f32::from(viewport.width), f32::from(viewport.height));
    let m = TODO_MENU_MARGIN;
    let x = if cx + mw + m > vw { cx - mw } else { cx };
    let y = if cy + mh + m > vh { cy - mh } else { cy };
    point(px(x.min(vw - mw - m).max(m)), px(y.min(vh - mh - m).max(m)))
}

pub(crate) fn todo_error_is_not_found(err: &tmate_client::ClientError) -> bool {
    matches!(err, tmate_client::ClientError::Remote { code, .. } if code == "todo_not_found")
}

/// Structured, localized reason for a failed mutation (never the raw English error text).
pub(crate) fn todo_mutation_error_key(err: &tmate_client::ClientError) -> TextKey {
    use tmate_client::ClientError as E;
    match err {
        E::Remote { code, .. } => match code.as_str() {
            "invalid_todo_title" => TextKey::TodoErrInvalidTitle,
            "todo_not_found" => TextKey::TodoErrNotFound,
            "unknown_team" | "unknown_workspace" => TextKey::TodoErrUnknownScope,
            "unknown_assignee" => TextKey::TodoErrUnknownAssignee,
            _ => TextKey::TodoMutateFailed,
        },
        E::Io(_) | E::DaemonUnavailable { .. } | E::ProtocolMismatch { .. } => {
            TextKey::TodoErrDaemonUnavailable
        }
        _ => TextKey::TodoMutateFailed,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TodoBody {
    Loading,
    LoadFailed,
    Empty,
    List,
}

/// A failed first load is an error with Retry, never the `Add todo` empty state.
pub(crate) fn todo_body(loaded: bool, load_failed: bool, empty: bool, adding: bool) -> TodoBody {
    match (loaded, load_failed) {
        (false, true) => TodoBody::LoadFailed,
        (false, false) => TodoBody::Loading,
        _ if empty && !adding => TodoBody::Empty,
        _ => TodoBody::List,
    }
}

/// Assign-to-Agent candidates `(label, pane_id)`: the todo's own Team members when it has one,
/// otherwise every Team member (deduped by alias), in alias order.
pub(crate) fn assign_candidates(
    teams: &[tmate_domain::Team],
    team_id: Option<&str>,
) -> Vec<(String, Option<String>)> {
    let scoped: Vec<&tmate_domain::Team> = match team_id {
        Some(id) if teams.iter().any(|t| t.id == id) => {
            teams.iter().filter(|t| t.id == id).collect()
        }
        _ => teams.iter().collect(),
    };
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    for member in scoped.iter().flat_map(|t| t.members.iter()) {
        let alias = member.alias.trim().trim_start_matches('@');
        if alias.is_empty() || out.iter().any(|(l, _)| l.eq_ignore_ascii_case(alias)) {
            continue;
        }
        out.push((
            alias.to_string(),
            member.pane_id.clone().filter(|p| !p.is_empty()),
        ));
    }
    out.sort_by_key(|(l, _)| l.to_lowercase());
    out
}

fn status_icon(status: TodoStatus) -> gpui_kit::assets::IconName {
    use gpui_kit::assets::IconName as I;
    match status {
        TodoStatus::Pending => I::Circle,
        TodoStatus::InProgress => I::CircleDot,
        TodoStatus::Blocked => I::CircleSlash,
        TodoStatus::Done => I::CircleCheck,
    }
}

fn status_label(status: TodoStatus) -> TextKey {
    match status {
        TodoStatus::Pending => TextKey::TodoStatusPending,
        TodoStatus::InProgress => TextKey::TodoStatusInProgress,
        TodoStatus::Blocked => TextKey::TodoStatusBlocked,
        TodoStatus::Done => TextKey::TodoStatusDone,
    }
}

impl TmateApp {
    pub(crate) fn todo_context(&self) -> Option<TodoContext> {
        match self.active_view {
            ActiveView::Sessions => {
                let id = self.active_pane_group_id()?;
                let pane_ids = self
                    .snapshot
                    .sessions
                    .iter()
                    .filter(|p| p.workspace_key() == id)
                    .map(|p| p.id.clone())
                    .collect();
                Some(TodoContext::Workspace { id, pane_ids })
            }
            ActiveView::TeamChat => {
                let id = self.effective_team_id()?;
                let pane_ids = self
                    .snapshot
                    .teams
                    .iter()
                    .filter(|t| t.id == id)
                    .flat_map(|t| t.members.iter())
                    .filter_map(|m| m.pane_id.clone())
                    .collect();
                Some(TodoContext::Team { id, pane_ids })
            }
            _ => None,
        }
    }

    /// Context the visible Todo drawer is attached to; `None` when the Todo tool is not shown.
    pub(crate) fn todo_anchor(&self) -> Option<TodoAnchor> {
        if !super::right_rail::drawer_visible(
            self.active_view,
            self.right_panel_open,
            self.right_tab,
        ) || self.right_tab != RightInspectorTab::Todo
        {
            return None;
        }
        let key = match self.active_view {
            ActiveView::Sessions => self.active_pane_group_id().map(|id| (false, id)),
            ActiveView::TeamChat => self.effective_team_id().map(|id| (true, id)),
            _ => None,
        };
        Some(todo_anchor_of(key, self.todo_panel.scope_override))
    }

    fn todo_transient_is_live(&self) -> bool {
        todo_transient_live(self.todo_panel.anchor.as_ref(), self.todo_anchor().as_ref())
    }

    /// Render-time backstop for every entry point that switches Team/Workspace/view or hides the
    /// drawer: a draft, context menu, or delete confirmation never survives its context.
    pub(crate) fn reconcile_todo_transient(&mut self) {
        let open = self.todo_panel.menu.is_some() || self.todo_panel.input_mode.is_some();
        if open && !self.todo_transient_is_live() {
            self.clear_todo_transient();
        }
    }

    /// Open todos the Todo tool shows for the current context (also feeds the rail badge so the
    /// two never disagree). `None` until the first list has loaded.
    pub(crate) fn todo_badge_count(&self) -> Option<usize> {
        if !self.todo_panel.loaded {
            return None;
        }
        let ctx = self.todo_context();
        let scope = effective_scope(ctx.is_some(), self.todo_panel.scope_override);
        Some(todo_open_count(&visible_todos(
            &self.todo_panel.items,
            ctx.as_ref(),
            scope,
        )))
    }

    /// Full `ListTodos` seed. Called when the Todo tool opens, on L1 resync while it is shown,
    /// and to confirm live values that arrived after the last list (`confirm_todos_async`); never
    /// at startup and never polled.
    /// Every entry shares one in-flight slot (`begin_fetch`) and a fresh trigger restarts the
    /// bounded failure backoff.
    pub(crate) fn refresh_todos_async(&mut self, cx: &mut Context<Self>) {
        self.todo_panel.fetch_failures = 0;
        self.todo_panel.owe_refresh();
        self.issue_todo_list(cx);
    }

    fn issue_todo_list(&mut self, cx: &mut Context<Self>) {
        let Some((generation, _)) = self.todo_panel.begin_fetch() else {
            return;
        };
        let client = self.client.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let res = runtime
                .spawn(async move { client.list_todos(None, None, None, true).await })
                .await;
            let _ = this.update(cx, |this, cx| {
                let list = match res {
                    Ok(Ok(list)) => Some(list),
                    _ => None,
                };
                let Some(next) = this.todo_panel.land_fetch(generation, list) else {
                    return;
                };
                let shown = this.shown_right_tool() == Some(RightInspectorTab::Todo);
                match this.todo_panel.follow_up(next, shown) {
                    TodoFetchNext::Idle => {}
                    TodoFetchNext::Refetch => this.issue_todo_list(cx),
                    TodoFetchNext::RetryAfter(delay) => this.retry_todo_list_after(delay, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// One timer per failed list; a fetch issued meanwhile (new generation) cancels it.
    fn retry_todo_list_after(&mut self, delay: std::time::Duration, cx: &mut Context<Self>) {
        let generation = self.todo_panel.fetch_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |this, cx| {
                let shown = this.shown_right_tool() == Some(RightInspectorTab::Todo);
                if this.todo_panel.retry_due(generation, shown) {
                    this.issue_todo_list(cx);
                }
            });
        })
        .detach();
    }

    /// Event-driven (never polled): one confirming `ListTodos` per burst of live values, and
    /// none while a list is in flight (its landing re-checks) or the Todo tool is hidden (its
    /// next open edge lists anyway).
    pub(crate) fn confirm_todos_async(&mut self, cx: &mut Context<Self>) {
        if self.todo_panel.needs_confirm()
            && self.shown_right_tool() == Some(RightInspectorTab::Todo)
        {
            self.refresh_todos_async(cx);
        }
    }

    pub(crate) fn apply_todo_events(
        &mut self,
        events: Vec<TodoItem>,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut changed = false;
        for item in events {
            changed |= self.todo_panel.apply_push(item);
        }
        self.confirm_todos_async(cx);
        changed
    }

    fn mutate_todo_async(&mut self, request: ClientRequest, cx: &mut Context<Self>) {
        let issued_seq = self.todo_panel.change_seq;
        let client = self.client.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let res = runtime
                .spawn(async move { client.mutate_todo(request).await })
                .await;
            let _ = this.update(cx, |this, cx| {
                let key = match res {
                    Ok(Ok(item)) => {
                        this.todo_panel.apply_reply(item, issued_seq);
                        this.confirm_todos_async(cx);
                        None
                    }
                    Ok(Err(err)) => {
                        // The todo is gone in storage: a fresh list settles the ghost row.
                        if todo_error_is_not_found(&err) && this.todo_panel.owe_event_refresh() {
                            this.issue_todo_list(cx);
                        }
                        Some(todo_mutation_error_key(&err))
                    }
                    Err(_) => Some(TextKey::TodoMutateFailed),
                };
                if let Some(key) = key {
                    this.banner_message = Some(t(this.locale, key).to_string());
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn update_todo(&mut self, id: String, cx: &mut Context<Self>, f: impl FnOnce(&mut TodoPatch)) {
        let mut patch = TodoPatch::default();
        f(&mut patch);
        self.mutate_todo_async(
            ClientRequest::UpdateTodo {
                id,
                title: patch.title,
                status: patch.status,
                priority: None,
                note: None,
                assignee_pane_id: patch.assignee_pane_id,
                assignee_label: patch.assignee_label,
                workspace_id: None,
                team_id: None,
            },
            cx,
        );
    }

    fn set_todo_status(&mut self, id: String, status: TodoStatus, cx: &mut Context<Self>) {
        self.update_todo(id, cx, |p| p.status = Some(status));
    }

    fn open_todo_input(
        &mut self,
        mode: TodoInputMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let loc = self.locale;
        let (placeholder, value) = match &mode {
            TodoInputMode::Add => (t(loc, TextKey::TodoAddPlaceholder), String::new()),
            TodoInputMode::Edit(id) => (
                t(loc, TextKey::TodoEditPlaceholder),
                self.todo_panel
                    .items
                    .get(id)
                    .map(|t| t.title.clone())
                    .unwrap_or_default(),
            ),
        };
        self.todo_panel.input_mode = Some(mode);
        self.todo_panel.menu = None;
        self.todo_panel.anchor = self.todo_anchor();
        self.todo_input.update(cx, |inp, cx| {
            inp.set_placeholder(placeholder, window, cx);
            inp.set_value(value, window, cx);
            inp.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn submit_todo_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let live = self.todo_transient_is_live();
        let Some(mode) = self.todo_panel.input_mode.take() else {
            return;
        };
        let raw = self.todo_input.read(cx).value().to_string();
        self.todo_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        // A draft from another Team/Workspace (or a hidden drawer) is dropped, never re-scoped.
        let title = live
            .then(|| tmate_domain::normalize_todo_title(&raw))
            .flatten();
        let Some(title) = title else {
            self.clear_todo_transient();
            cx.notify();
            return;
        };
        match mode {
            TodoInputMode::Add => {
                let ctx = self.todo_context();
                let scope = effective_scope(ctx.is_some(), self.todo_panel.scope_override);
                let (workspace_id, team_id) = match (scope, ctx) {
                    (TodoScope::Current, Some(TodoContext::Workspace { id, .. })) => {
                        (Some(id), None)
                    }
                    (TodoScope::Current, Some(TodoContext::Team { id, .. })) => (None, Some(id)),
                    _ => (None, None),
                };
                self.mutate_todo_async(
                    ClientRequest::CreateTodo {
                        title,
                        priority: None,
                        note: None,
                        assignee_pane_id: None,
                        assignee_label: None,
                        workspace_id,
                        team_id,
                    },
                    cx,
                );
            }
            TodoInputMode::Edit(id) => {
                let unchanged = self
                    .todo_panel
                    .items
                    .get(&id)
                    .is_some_and(|t| t.title == title);
                if !unchanged {
                    self.update_todo(id, cx, |p| p.title = Some(title));
                }
            }
        }
        cx.notify();
    }

    /// Esc chain hook: closes the Todo context menu first, then the inline input.
    pub(crate) fn dismiss_todo_transient(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.todo_panel.menu.take().is_some() {
            cx.notify();
            return true;
        }
        if self.todo_panel.input_mode.take().is_some() {
            self.todo_input
                .update(cx, |inp, cx| inp.set_value("", window, cx));
            cx.notify();
            return true;
        }
        false
    }

    /// Drops per-tool transient state when the drawer tool changes or closes.
    pub(crate) fn clear_todo_transient(&mut self) {
        self.todo_panel.menu = None;
        self.todo_panel.input_mode = None;
        self.todo_panel.anchor = None;
    }

    fn jump_to_todo_pane(&mut self, pane_id: String, cx: &mut Context<Self>) {
        self.todo_panel.menu = None;
        self.show_pane_in_workspaces(pane_id, cx);
        cx.notify();
    }

    fn live_pane(&self, pane_id: Option<&str>) -> Option<String> {
        let pid = pane_id.filter(|p| !p.is_empty())?;
        self.snapshot
            .sessions
            .iter()
            .any(|p| p.id == pid)
            .then(|| pid.to_string())
    }

    pub(crate) fn render_todo_header_actions(&self, cx: &mut Context<Self>) -> AnyElement {
        let loc = self.locale;
        let grouping = self.todo_panel.grouping;
        let ctx = self.todo_context();
        let scope = effective_scope(ctx.is_some(), self.todo_panel.scope_override);
        let has_items = !visible_todos(&self.todo_panel.items, ctx.as_ref(), scope).is_empty();
        h_flex()
            .gap_1()
            .items_center()
            .child(
                Button::new("todo-grouping")
                    .outline()
                    .xsmall()
                    .label(t(loc, grouping.label_key()))
                    .tooltip(t(loc, TextKey::TodoGroupTooltip))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.todo_panel.grouping = this.todo_panel.grouping.next();
                        cx.notify();
                    })),
            )
            .when(has_items, |el| {
                el.child(
                    Button::new("todo-add")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Plus)
                        .tooltip(t(loc, TextKey::TodoAdd))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_todo_input(TodoInputMode::Add, window, cx);
                        })),
                )
            })
            .into_any_element()
    }

    pub(crate) fn render_todo_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let loc = self.locale;
        let ctx = self.todo_context();
        let scope = effective_scope(ctx.is_some(), self.todo_panel.scope_override);
        let visible = visible_todos(&self.todo_panel.items, ctx.as_ref(), scope);
        let (groups, completed) = group_todos(&visible, self.todo_panel.grouping);
        let adding = self.todo_panel.input_mode == Some(TodoInputMode::Add);

        let scope_bar = ctx.is_some().then(|| {
            let seg = |id: &'static str, s: TodoScope, key: TextKey| {
                Button::new(id)
                    .outline()
                    .xsmall()
                    .selected(scope == s)
                    .label(t(loc, key))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.todo_panel.scope_override = Some(s);
                        this.todo_panel.menu = None;
                        // A draft typed under the other scope must not change owner on Enter.
                        this.reconcile_todo_transient();
                        cx.notify();
                    }))
            };
            h_flex()
                .flex_shrink_0()
                .gap_1()
                .child(seg(
                    "todo-scope-current",
                    TodoScope::Current,
                    TextKey::TodoScopeCurrent,
                ))
                .child(seg("todo-scope-all", TodoScope::All, TextKey::TodoScopeAll))
        });

        let add_input = adding.then(|| {
            div()
                .flex_shrink_0()
                .child(Input::new(&self.todo_input).xsmall())
        });

        let body = todo_body(
            self.todo_panel.loaded,
            self.todo_panel.load_failed,
            visible.is_empty(),
            adding,
        );
        if matches!(body, TodoBody::Loading | TodoBody::LoadFailed) {
            let failed = body == TodoBody::LoadFailed;
            return v_flex()
                .size_full()
                .gap_2()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(t(
                    loc,
                    if failed {
                        TextKey::TodoLoadFailed
                    } else {
                        TextKey::TodoLoading
                    },
                ))
                .when(failed, |el| {
                    el.child(
                        Button::new("todo-retry")
                            .outline()
                            .xsmall()
                            .label(t(loc, TextKey::RetryAction))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_right_tool(cx);
                                cx.notify();
                            })),
                    )
                })
                .into_any_element();
        }

        if body == TodoBody::Empty {
            return v_flex()
                .size_full()
                .min_h_0()
                .gap_2()
                .children(scope_bar)
                .child(
                    v_flex().flex_1().items_center().justify_center().child(
                        empty_state_cta_button("todo-add-cta")
                            .label(t(loc, TextKey::TodoAdd))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_todo_input(TodoInputMode::Add, window, cx);
                            })),
                    ),
                )
                .into_any_element();
        }

        let mut list = v_flex()
            .id("todo-list")
            .flex_1()
            .min_h_0()
            .pr_3()
            .gap_0p5()
            .overflow_y_scrollbar();
        let mut row_ix = 0usize;
        for group in &groups {
            let collapse_key = format!("{:?}:{}", self.todo_panel.grouping, group.key);
            let collapsed = self.todo_panel.collapsed_groups.contains(&collapse_key);
            if group.head != TodoGroupHead::None {
                list =
                    list.child(self.render_todo_group_header(group, collapse_key, collapsed, cx));
            }
            if !collapsed {
                for item in &group.items {
                    list = list.child(self.render_todo_row(item, row_ix, cx));
                    row_ix += 1;
                }
            }
        }
        if !completed.is_empty() {
            let open = self.todo_panel.completed_open;
            list = list.child(
                h_flex()
                    .id("todo-completed-toggle")
                    .mt_2()
                    .px_1()
                    .py_0p5()
                    .gap_1()
                    .items_center()
                    .rounded_sm()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .hover(|h| h.bg(cx.theme().list_hover))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.todo_panel.completed_open = !this.todo_panel.completed_open;
                        cx.notify();
                    }))
                    .child(
                        Icon::new(if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(px(12.0)),
                    )
                    .child(
                        t(loc, TextKey::TodoCompleted).replace("{n}", &completed.len().to_string()),
                    ),
            );
            if open {
                for item in &completed {
                    list = list.child(self.render_todo_row(item, row_ix, cx));
                    row_ix += 1;
                }
            }
        }

        v_flex()
            .size_full()
            .min_h_0()
            .gap_2()
            .children(scope_bar)
            .children(add_input)
            .child(list)
            .into_any_element()
    }

    fn render_todo_group_header(
        &self,
        group: &TodoGroup,
        collapse_key: String,
        collapsed: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let loc = self.locale;
        let (avatar, label): (AnyElement, String) = match &group.head {
            TodoGroupHead::Agent(Some(alias)) => {
                let theme = cx.theme();
                let colors = [
                    theme.chart_1,
                    theme.chart_2,
                    theme.chart_3,
                    theme.chart_4,
                    theme.chart_5,
                ];
                let tint = colors[crate::team_chat::avatar_palette_index(alias) % colors.len()];
                (
                    div()
                        .flex_shrink_0()
                        .size(px(20.0))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(tint.opacity(0.2))
                        .text_color(tint)
                        .text_size(px(9.0))
                        .font_semibold()
                        .child(crate::team_chat::avatar_initials(alias))
                        .into_any_element(),
                    alias.clone(),
                )
            }
            TodoGroupHead::Agent(None) => (
                div()
                    .flex_shrink_0()
                    .size(px(20.0))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(cx.theme().secondary)
                    .text_color(cx.theme().muted_foreground)
                    .child(Icon::new(IconName::User).size(px(11.0)))
                    .into_any_element(),
                t(loc, TextKey::TodoUnassigned).to_string(),
            ),
            TodoGroupHead::Status(status) => (
                div()
                    .flex_shrink_0()
                    .size(px(20.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Icon::new(status_icon(*status))
                            .size(px(13.0))
                            .text_color(self.todo_status_color(*status, cx)),
                    )
                    .into_any_element(),
                t(loc, status_label(*status)).to_string(),
            ),
            TodoGroupHead::None => return div().into_any_element(),
        };
        let counts_tip: SharedString = t(loc, TextKey::TodoGroupCountTooltip)
            .replace("{active}", &group.active.to_string())
            .replace("{open}", &group.open.to_string())
            .into();
        h_flex()
            .id(SharedString::from(format!("todo-group-{collapse_key}")))
            .mt_1()
            .px_1()
            .py_0p5()
            .gap_1p5()
            .items_center()
            .rounded_sm()
            .hover(|h| h.bg(cx.theme().list_hover))
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.todo_panel.collapsed_groups.remove(&collapse_key) {
                    this.todo_panel
                        .collapsed_groups
                        .insert(collapse_key.clone());
                }
                cx.notify();
            }))
            .child(avatar)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .font_semibold()
                    .child(label),
            )
            .child(
                div()
                    .id(SharedString::from(format!(
                        "todo-group-count-{}",
                        group.key
                    )))
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(counts_tip.clone())
                            .build(window, cx)
                    })
                    .child(format!("{}/{}", group.active, group.open)),
            )
            .child(
                Icon::new(if collapsed {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronDown
                })
                .size(px(12.0))
                .text_color(cx.theme().muted_foreground),
            )
            .into_any_element()
    }

    fn todo_status_color(&self, status: TodoStatus, cx: &Context<Self>) -> gpui::Hsla {
        match status {
            TodoStatus::Pending | TodoStatus::Done => cx.theme().muted_foreground,
            TodoStatus::InProgress => cx.theme().primary,
            TodoStatus::Blocked => cx.theme().warning,
        }
    }

    fn render_todo_row(&self, item: &TodoItem, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let loc = self.locale;
        if self.todo_panel.input_mode == Some(TodoInputMode::Edit(item.id.clone())) {
            return div()
                .py_0p5()
                .child(Input::new(&self.todo_input).xsmall())
                .into_any_element();
        }
        let done = item.status == TodoStatus::Done;
        let has_note = item.note.as_deref().is_some_and(|n| !n.trim().is_empty());
        let expanded = has_note && self.todo_panel.expanded.contains(&item.id);
        let jump_pane = self.live_pane(item.assignee_pane_id.as_deref());
        let cycle_id = item.id.clone();
        let cycle_to = todo_next_status(item.status);
        let menu_id = item.id.clone();
        let expand_id = item.id.clone();
        let priority = match item.priority {
            TodoPriority::P0 => Some("P0"),
            TodoPriority::P1 => Some("P1"),
            TodoPriority::P2 => None,
        };
        let priority_color = if item.priority == TodoPriority::P0 {
            cx.theme().danger
        } else {
            cx.theme().warning
        };

        let row = h_flex()
            .id(("todo-row", ix))
            .w_full()
            .min_w_0()
            .px_1()
            .py_0p5()
            .gap_1p5()
            .items_center()
            .rounded_sm()
            .when(
                self.todo_panel.menu.as_ref().map(|m| m.todo_id.as_str()) == Some(item.id.as_str()),
                |el| el.bg(cx.theme().list_active),
            )
            .hover(|h| h.bg(cx.theme().list_hover))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.todo_panel.menu = Some(TodoMenu {
                        todo_id: menu_id.clone(),
                        position: ev.position,
                        viewport: window.viewport_size(),
                        assigning: false,
                        confirming_delete: false,
                    });
                    this.todo_panel.anchor = this.todo_anchor();
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id(("todo-status", ix))
                    .flex_shrink_0()
                    .cursor_pointer()
                    .tooltip({
                        let tip: SharedString = t(loc, TextKey::TodoCycleStatusTooltip).into();
                        move |window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(tip.clone())
                                .build(window, cx)
                        }
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_todo_status(cycle_id.clone(), cycle_to, cx);
                    }))
                    .child(
                        Icon::new(status_icon(item.status))
                            .size(px(14.0))
                            .text_color(self.todo_status_color(item.status, cx)),
                    ),
            )
            .child(
                div()
                    .id(("todo-title", ix))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .when(done, |el| {
                        el.line_through().text_color(cx.theme().muted_foreground)
                    })
                    .when(has_note, |el| {
                        el.cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !this.todo_panel.expanded.remove(&expand_id) {
                                    this.todo_panel.expanded.insert(expand_id.clone());
                                }
                                cx.notify();
                            }))
                    })
                    .child(item.title.clone()),
            )
            .children(jump_pane.map(|pid| {
                Button::new(("todo-jump", ix))
                    .ghost()
                    .xsmall()
                    .icon(gpui_kit::assets::IconName::Crosshair)
                    .tooltip(t(loc, TextKey::TodoJumpToPane))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.jump_to_todo_pane(pid.clone(), cx);
                    }))
            }))
            .child(
                div()
                    .flex_shrink_0()
                    .w(px(18.0))
                    .text_size(px(10.0))
                    .font_semibold()
                    .text_right()
                    .text_color(priority_color)
                    .children(priority),
            );

        if expanded {
            v_flex()
                .w_full()
                .child(row)
                .child(
                    div()
                        .pl(px(26.0))
                        .pr_1()
                        .pb_1()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(item.note.clone().unwrap_or_default()),
                )
                .into_any_element()
        } else {
            row.into_any_element()
        }
    }

    pub(crate) fn render_todo_context_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.todo_panel.menu.clone()?;
        let item = self.todo_panel.items.get(&menu.todo_id)?.clone();
        // A menu left over from another Workspace/Team or a collapsed drawer is never shown.
        let ctx = self.todo_context();
        let scope = effective_scope(ctx.is_some(), self.todo_panel.scope_override);
        if !super::right_rail::drawer_visible(
            self.active_view,
            self.right_panel_open,
            self.right_tab,
        ) || self.right_tab != RightInspectorTab::Todo
            || !self.todo_transient_is_live()
            || item.deleted
            || (scope == TodoScope::Current && !todo_in_scope(&item, ctx.as_ref()))
        {
            return None;
        }
        let loc = self.locale;

        let entry = |id: SharedString, icon: Icon, label: String, cx: &mut Context<Self>| {
            h_flex()
                .id(id)
                .w_full()
                .px_2()
                .py_1()
                .gap_2()
                .items_center()
                .rounded_sm()
                .text_xs()
                .text_color(cx.theme().foreground)
                .hover(|h| h.bg(cx.theme().list_hover))
                .child(icon.size(px(13.0)).text_color(cx.theme().muted_foreground))
                .child(div().flex_1().min_w_0().truncate().child(label))
        };

        let (rows, seps) = if menu.assigning {
            (
                assign_candidates(&self.snapshot.teams, item.team_id.as_deref()).len() + 1,
                0,
            )
        } else {
            let statuses = [
                TodoStatus::InProgress,
                TodoStatus::Blocked,
                TodoStatus::Done,
            ]
            .iter()
            .filter(|s| **s != item.status)
            .count();
            let jump = usize::from(self.live_pane(item.assignee_pane_id.as_deref()).is_some());
            (statuses + 3 + jump, 1)
        };
        let menu_h = todo_menu_fit_height(
            todo_menu_height(rows, seps),
            f32::from(menu.viewport.height),
        );
        let origin = todo_menu_origin(
            menu.position,
            size(px(TODO_MENU_W), px(menu_h)),
            menu.viewport,
        );

        let mut panel = v_flex()
            .id("todo-ctx-menu")
            .absolute()
            .left(origin.x)
            .top(origin.y)
            .w(px(TODO_MENU_W))
            .p_1()
            .gap(px(2.0))
            .bg(cx.theme().popover)
            .text_color(cx.theme().popover_foreground)
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius)
            .shadow_md()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation());

        if menu.assigning {
            let mut candidates: Vec<(String, Option<String>)> =
                assign_candidates(&self.snapshot.teams, item.team_id.as_deref());
            candidates.push((t(loc, TextKey::TodoUnassigned).to_string(), None));
            let unassigned_ix = candidates.len() - 1;
            // Long member lists scroll inside a window-bounded menu (`pr_3` keeps the
            // scrollbar off the labels) so the last rows, `Unassigned` included, stay reachable.
            let mut list = v_flex().gap(px(2.0));
            for (ix, (label, pane)) in candidates.into_iter().enumerate() {
                let id = item.id.clone();
                let clear = ix == unassigned_ix;
                list = list.child(
                    entry(
                        SharedString::from(format!("todo-assign-{ix}")),
                        Icon::new(IconName::User),
                        label.clone(),
                        cx,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.todo_panel.menu = None;
                        let (pane_id, label) = if clear {
                            (Some(String::new()), Some(String::new()))
                        } else {
                            (pane.clone(), Some(label.clone()))
                        };
                        this.update_todo(id.clone(), cx, |p| {
                            p.assignee_pane_id = pane_id;
                            p.assignee_label = label;
                        });
                        cx.notify();
                    })),
                );
            }
            panel = panel.child(
                div()
                    .id("todo-assign-scroll")
                    .h(px(menu_h - TODO_MENU_CHROME))
                    .pr_3()
                    .overflow_y_scrollbar()
                    .child(list),
            );
        } else {
            for status in [
                TodoStatus::InProgress,
                TodoStatus::Blocked,
                TodoStatus::Done,
            ] {
                if status == item.status {
                    continue;
                }
                let id = item.id.clone();
                panel = panel.child(
                    entry(
                        SharedString::from(format!("todo-set-{}", status.as_str())),
                        Icon::new(status_icon(status)),
                        t(loc, status_label(status)).to_string(),
                        cx,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.todo_panel.menu = None;
                        this.set_todo_status(id.clone(), status, cx);
                        cx.notify();
                    })),
                );
            }
            panel = panel.child(
                entry(
                    "todo-assign".into(),
                    Icon::new(IconName::User),
                    t(loc, TextKey::TodoAssign).to_string(),
                    cx,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(m) = this.todo_panel.menu.as_mut() {
                        m.assigning = true;
                    }
                    cx.notify();
                })),
            );
            if let Some(pid) = self.live_pane(item.assignee_pane_id.as_deref()) {
                panel = panel.child(
                    entry(
                        "todo-ctx-jump".into(),
                        Icon::new(gpui_kit::assets::IconName::Crosshair),
                        t(loc, TextKey::TodoJumpToPane).to_string(),
                        cx,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.jump_to_todo_pane(pid.clone(), cx);
                    })),
                );
            }
            let edit_id = item.id.clone();
            panel = panel.child(
                entry(
                    "todo-edit".into(),
                    Icon::new(gpui_kit::assets::IconName::Pencil),
                    t(loc, TextKey::TodoEdit).to_string(),
                    cx,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_todo_input(TodoInputMode::Edit(edit_id.clone()), window, cx);
                })),
            );
            panel = panel.child(div().h(px(1.0)).my(px(2.0)).bg(cx.theme().border));
            let confirming = menu.confirming_delete;
            let del_id = item.id.clone();
            let fg = if confirming {
                cx.theme().danger_foreground
            } else {
                cx.theme().danger
            };
            panel = panel.child(
                h_flex()
                    .id(if confirming {
                        "todo-confirm-delete"
                    } else {
                        "todo-delete"
                    })
                    .w_full()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .items_center()
                    .rounded_sm()
                    .text_xs()
                    .text_color(fg)
                    .when(confirming, |s| s.bg(cx.theme().danger))
                    .when(!confirming, |s| s.hover(|h| h.bg(cx.theme().list_hover)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.todo_transient_is_live() {
                            this.clear_todo_transient();
                        } else if confirming {
                            this.todo_panel.menu = None;
                            this.mutate_todo_async(
                                ClientRequest::DeleteTodo { id: del_id.clone() },
                                cx,
                            );
                        } else if let Some(m) = this.todo_panel.menu.as_mut() {
                            m.confirming_delete = true;
                        }
                        cx.notify();
                    }))
                    .child(Icon::new(IconName::Close).size(px(13.0)).text_color(fg))
                    .child(if confirming {
                        t(loc, TextKey::TodoConfirmDelete)
                    } else {
                        t(loc, TextKey::TodoDelete)
                    }),
            );
        }

        Some(
            div()
                .id("todo-ctx-backdrop")
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.todo_panel.menu = None;
                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, _, cx| {
                        this.todo_panel.menu = None;
                        cx.notify();
                    }),
                )
                .child(panel)
                .into_any_element(),
        )
    }
}

#[derive(Default)]
struct TodoPatch {
    title: Option<String>,
    status: Option<TodoStatus>,
    assignee_pane_id: Option<String>,
    assignee_label: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    // `super::*` re-exports gpui's `test` attribute; pin the std one.
    use core::prelude::rust_2024::test;

    fn todo(id: &str, status: TodoStatus, label: Option<&str>, updated: i64) -> TodoItem {
        TodoItem {
            id: id.to_string(),
            title: id.to_string(),
            status,
            assignee_label: label.map(str::to_string),
            updated_at_ms: updated,
            ..Default::default()
        }
    }

    #[test]
    fn by_agent_groups_running_first_unassigned_last_and_done_apart() {
        let items = [
            todo("a", TodoStatus::Pending, Some("zed"), 1),
            todo("b", TodoStatus::Pending, None, 2),
            todo("c", TodoStatus::InProgress, Some("Yak"), 3),
            todo("d", TodoStatus::Done, Some("yak"), 4),
            todo("e", TodoStatus::Blocked, Some("@yak"), 5),
            todo("f", TodoStatus::Pending, Some("alpha"), 6),
        ];
        let refs: Vec<&TodoItem> = items.iter().collect();
        let (groups, completed) = group_todos(&refs, TodoGrouping::ByAgent);
        let heads: Vec<_> = groups.iter().map(|g| g.head.clone()).collect();
        assert_eq!(
            heads,
            vec![
                TodoGroupHead::Agent(Some("Yak".into())),
                TodoGroupHead::Agent(Some("alpha".into())),
                TodoGroupHead::Agent(Some("zed".into())),
                TodoGroupHead::Agent(None),
            ]
        );
        let yak: Vec<&str> = groups[0].items.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            yak,
            vec!["c", "e"],
            "InProgress before Blocked; `@yak` joins `Yak`"
        );
        assert_eq!((groups[0].active, groups[0].open), (1, 2));
        assert_eq!(
            completed.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["d"]
        );
    }

    #[test]
    fn by_status_and_flat_grouping_order_rows_by_status_then_priority() {
        let mut p0 = todo("p0", TodoStatus::Pending, None, 1);
        p0.priority = TodoPriority::P0;
        let items = [
            todo("p2", TodoStatus::Pending, None, 9),
            p0,
            todo("run", TodoStatus::InProgress, None, 1),
            todo("blk", TodoStatus::Blocked, None, 1),
        ];
        let refs: Vec<&TodoItem> = items.iter().collect();
        let (groups, _) = group_todos(&refs, TodoGrouping::ByStatus);
        let heads: Vec<_> = groups.iter().map(|g| g.head.clone()).collect();
        assert_eq!(
            heads,
            vec![
                TodoGroupHead::Status(TodoStatus::InProgress),
                TodoGroupHead::Status(TodoStatus::Blocked),
                TodoGroupHead::Status(TodoStatus::Pending),
            ]
        );
        let pending: Vec<&str> = groups[2].items.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(pending, vec!["p0", "p2"]);

        let (flat, _) = group_todos(&refs, TodoGrouping::Flat);
        assert_eq!(flat.len(), 1);
        assert_eq!(flat[0].head, TodoGroupHead::None);
        let order: Vec<&str> = flat[0].items.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(order, vec!["run", "blk", "p0", "p2"]);
    }

    #[test]
    fn scope_filter_matches_owner_or_assigned_pane_and_all_ignores_context() {
        let mut in_ws = todo("ws", TodoStatus::Pending, None, 1);
        in_ws.workspace_id = Some("ws-1".into());
        let mut assigned = todo("assigned", TodoStatus::Pending, None, 1);
        assigned.assignee_pane_id = Some("pane-1".into());
        let mut other = todo("other", TodoStatus::Pending, None, 1);
        other.workspace_id = Some("ws-2".into());
        let mut gone = todo("gone", TodoStatus::Pending, None, 1);
        gone.workspace_id = Some("ws-1".into());
        gone.deleted = true;
        let items: BTreeMap<String, TodoItem> = [in_ws, assigned, other, gone]
            .into_iter()
            .map(|t| (t.id.clone(), t))
            .collect();
        let ctx = TodoContext::Workspace {
            id: "ws-1".into(),
            pane_ids: ["pane-1".to_string()].into_iter().collect(),
        };
        let ids = |v: Vec<&TodoItem>| v.iter().map(|t| t.id.clone()).collect::<Vec<_>>();
        assert_eq!(
            ids(visible_todos(&items, Some(&ctx), TodoScope::Current)),
            vec!["assigned", "ws"]
        );
        assert_eq!(
            ids(visible_todos(&items, Some(&ctx), TodoScope::All)),
            vec!["assigned", "other", "ws"]
        );
        let team = TodoContext::Team {
            id: "team-1".into(),
            pane_ids: HashSet::new(),
        };
        assert!(visible_todos(&items, Some(&team), TodoScope::Current).is_empty());
        assert_eq!(effective_scope(true, None), TodoScope::Current);
        assert_eq!(
            effective_scope(false, Some(TodoScope::Current)),
            TodoScope::All
        );
        assert_eq!(effective_scope(true, Some(TodoScope::All)), TodoScope::All);
    }

    #[test]
    fn open_count_badge_and_status_cycle() {
        let items = [
            todo("a", TodoStatus::Pending, None, 1),
            todo("b", TodoStatus::Done, None, 1),
            todo("c", TodoStatus::Blocked, None, 1),
        ];
        let refs: Vec<&TodoItem> = items.iter().collect();
        assert_eq!(todo_open_count(&refs), 2);
        assert_eq!(badge_label(0), None);
        assert_eq!(badge_label(7).as_deref(), Some("7"));
        assert_eq!(badge_label(100).as_deref(), Some("99+"));
        assert_eq!(
            todo_next_status(TodoStatus::Pending),
            TodoStatus::InProgress
        );
        assert_eq!(todo_next_status(TodoStatus::InProgress), TodoStatus::Done);
        assert_eq!(
            todo_next_status(TodoStatus::Blocked),
            TodoStatus::InProgress
        );
        assert_eq!(todo_next_status(TodoStatus::Done), TodoStatus::Pending);
    }

    fn dead(id: &str, updated: i64) -> TodoItem {
        TodoItem {
            deleted: true,
            ..todo(id, TodoStatus::Done, None, updated)
        }
    }

    #[test]
    fn pushes_are_authoritative_whatever_their_wall_clock_and_tombstones_never_revive() {
        let mut st = TodoPanelState::default();
        assert!(st.apply_push(todo("a", TodoStatus::Pending, None, 50)));
        // Slow-clock peer deletes: its `updated_at_ms` is older, yet the store already merged it.
        assert!(st.apply_push(dead("a", 10)));
        assert!(st.items["a"].deleted);
        assert!(!st.apply_push(todo("a", TodoStatus::Pending, None, 99)));
        assert!(st.items["a"].deleted, "a tombstone is never revived");

        // Same-millisecond edits must both land, in arrival order.
        assert!(st.apply_push(todo("b", TodoStatus::Pending, None, 7)));
        assert!(st.apply_push(todo("b", TodoStatus::InProgress, None, 7)));
        assert_eq!(st.items["b"].status, TodoStatus::InProgress);
        // Slow-clock update (older stamp) still wins when it arrives later.
        assert!(st.apply_push(todo("b", TodoStatus::Blocked, None, 3)));
        assert_eq!(st.items["b"].status, TodoStatus::Blocked);
    }

    #[test]
    fn own_mutation_replies_yield_to_pushes_that_arrived_after_the_request() {
        let mut st = TodoPanelState::default();
        st.apply_push(todo("a", TodoStatus::Pending, None, 1));
        let issued = st.change_seq;
        st.apply_push(todo("a", TodoStatus::Blocked, None, 1));
        assert!(!st.apply_reply(todo("a", TodoStatus::Done, None, 9), issued));
        assert_eq!(st.items["a"].status, TodoStatus::Blocked);

        // A reply with no newer local change applies.
        let issued = st.change_seq;
        assert!(st.apply_reply(todo("a", TodoStatus::Done, None, 0), issued));
        assert_eq!(st.items["a"].status, TodoStatus::Done);

        // Deleted by a push, then the tombstone is dropped by a list merge: a late reply of an
        // edit issued earlier still can't bring the todo back.
        let issued = st.change_seq;
        st.apply_push(dead("a", 0));
        let fetch = st.change_seq;
        st.merge_list(Vec::new(), fetch);
        assert!(!st.items.contains_key("a"));
        assert!(!st.apply_reply(todo("a", TodoStatus::Pending, None, 99), issued));
        assert!(!st.items.contains_key("a"));
    }

    #[test]
    fn list_reply_never_overrides_changes_received_while_it_was_in_flight() {
        let mut st = TodoPanelState::default();
        st.apply_push(todo("kept", TodoStatus::Pending, None, 1));
        st.apply_push(todo("stale", TodoStatus::Pending, None, 1));
        st.apply_push(todo("same-ms", TodoStatus::Pending, None, 40));
        let fetch = st.change_seq;
        // In flight: a slow-clock create and a same-millisecond update arrive as pushes.
        st.apply_push(todo("slow-new", TodoStatus::Pending, None, 1));
        st.apply_push(todo("same-ms", TodoStatus::Done, None, 40));
        let list = vec![
            todo("kept", TodoStatus::InProgress, None, 1),
            todo("same-ms", TodoStatus::Pending, None, 40),
            todo("listed", TodoStatus::Pending, None, 2),
        ];
        st.merge_list(list, fetch);
        assert!(
            st.items.contains_key("slow-new"),
            "created during the fetch"
        );
        assert_eq!(st.items["same-ms"].status, TodoStatus::Done);
        assert_eq!(st.items["kept"].status, TodoStatus::InProgress, "list wins");
        assert!(st.items.contains_key("listed"));
        assert!(!st.items.contains_key("stale"), "gone from the store");
    }

    #[test]
    fn deletion_barrier_survives_lists_that_omit_tombstones() {
        // Edit committed, then delete committed and pushed; the list (no tombstones) omits the
        // todo; the edit's push arrives late. It must not revive it.
        let mut st = TodoPanelState::default();
        st.apply_push(todo("a", TodoStatus::Pending, None, 1));
        st.apply_push(dead("a", 2));
        let fetch = st.change_seq;
        assert!(!st.merge_list(Vec::new(), fetch));
        assert!(!st.items.contains_key("a"));
        assert!(!st.apply_push(todo("a", TodoStatus::InProgress, None, 1)));
        assert!(
            !st.items.contains_key("a"),
            "late edit push revived a deleted todo"
        );

        // Delete push never arrived yet: a list omitting an unchanged live todo means it was
        // deleted in storage; a late older push for it stays refused.
        st.apply_push(todo("b", TodoStatus::Pending, None, 1));
        let fetch = st.change_seq;
        st.merge_list(vec![todo("c", TodoStatus::Pending, None, 1)], fetch);
        assert!(!st.items.contains_key("b"));
        assert!(!st.apply_push(todo("b", TodoStatus::Done, None, 5)));
        assert!(!st.items.contains_key("b"));
        // An older list that still shows a deleted todo cannot bring it back either.
        let fetch = st.change_seq;
        st.merge_list(
            vec![
                todo("b", TodoStatus::Pending, None, 1),
                todo("c", TodoStatus::Pending, None, 1),
            ],
            fetch,
        );
        assert!(!st.items.contains_key("b"));
        assert!(st.items.contains_key("c"));
    }

    #[test]
    fn late_push_that_disagrees_with_a_newer_list_triggers_one_reconcile_fetch() {
        let mut st = TodoPanelState::default();
        st.apply_push(todo("a", TodoStatus::Pending, None, 1));
        let fetch = st.change_seq;
        // Storage: Pending -> Blocked -> Done; the list reads Done, but the Blocked push only
        // arrives after the list was issued (it counts as in flight and is kept for now).
        st.apply_push(todo("a", TodoStatus::Blocked, None, 1));
        assert!(st.merge_list(vec![todo("a", TodoStatus::Done, None, 1)], fetch));
        // The reconcile fetch is issued after that push, so the store's value wins.
        let fetch = st.change_seq;
        assert!(!st.merge_list(vec![todo("a", TodoStatus::Done, None, 1)], fetch));
        assert_eq!(st.items["a"].status, TodoStatus::Done);
        assert!(!st.needs_confirm(), "settled: no further fetch");
        // The landing path turns an unconfirmed merge into exactly one more list.
        let mut st = TodoPanelState::default();
        let (g, _) = st.begin_fetch().unwrap();
        st.apply_push(todo("a", TodoStatus::Blocked, None, 1));
        assert_eq!(
            st.land_fetch(g, Some(vec![todo("a", TodoStatus::Done, None, 1)])),
            Some(TodoFetchNext::Refetch)
        );
    }

    /// Lands a list issued now, as `refresh_todos_async` + its reply would.
    fn land(st: &mut TodoPanelState, list: Vec<TodoItem>) -> bool {
        let fetch = st.change_seq;
        st.merge_list(list, fetch)
    }

    #[test]
    fn in_flight_live_todo_the_list_omits_stays_until_a_later_list_settles_it() {
        // Created while the list was in flight (its snapshot predates the create): kept, and the
        // confirming list keeps it.
        let mut st = TodoPanelState::default();
        let fetch = st.change_seq;
        st.apply_push(todo("new", TodoStatus::Pending, None, 1));
        assert!(
            st.merge_list(Vec::new(), fetch),
            "omitted in-flight value is unconfirmed"
        );
        assert!(
            st.items.contains_key("new"),
            "a fresh create never blinks away"
        );
        assert!(!land(
            &mut st,
            vec![todo("new", TodoStatus::Pending, None, 1)]
        ));
        assert!(st.items.contains_key("new"));

        // A late pre-delete edit arrives while the list is in flight and the list (no
        // tombstones) omits the id: the confirming list settles it as deleted for good.
        let mut st = TodoPanelState::default();
        land(&mut st, vec![todo("a", TodoStatus::Pending, None, 1)]);
        let fetch = st.change_seq;
        st.apply_push(todo("a", TodoStatus::InProgress, None, 1));
        assert!(st.merge_list(Vec::new(), fetch));
        assert!(!land(&mut st, Vec::new()));
        assert!(!st.items.contains_key("a"), "deleted in storage");
        assert!(
            !st.apply_push(todo("a", TodoStatus::Done, None, 9)),
            "never revived"
        );

        // Never seen before: an empty list lands first, then a stale live push shows the todo;
        // it asks for confirmation, which removes it.
        let mut st = TodoPanelState::default();
        land(&mut st, Vec::new());
        st.apply_push(todo("ghost", TodoStatus::Pending, None, 1));
        assert!(st.needs_confirm());
        assert!(!land(&mut st, Vec::new()));
        assert!(!st.items.contains_key("ghost"));
    }

    #[test]
    fn stale_push_after_a_newer_list_landed_is_actively_reconfirmed() {
        let mut st = TodoPanelState::default();
        land(&mut st, vec![todo("a", TodoStatus::Done, None, 5)]);
        assert!(!st.needs_confirm());
        // An older `todo.updated` (committed before the list read) arrives late, with no later
        // event: the cache must not stay regressed.
        st.apply_push(todo("a", TodoStatus::Blocked, None, 9));
        assert!(st.needs_confirm(), "a late live value must be confirmed");
        st.fetch_in_flight = true;
        assert!(
            !st.needs_confirm(),
            "one confirming list in flight at a time"
        );
        st.fetch_in_flight = false;
        assert!(!land(&mut st, vec![todo("a", TodoStatus::Done, None, 5)]));
        assert_eq!(
            st.items["a"].status,
            TodoStatus::Done,
            "the store's value wins"
        );
        assert!(!st.needs_confirm());

        // A tombstone is final: it needs no confirmation and a stale live push stays refused.
        st.apply_push(dead("a", 1));
        assert!(!st.needs_confirm());
        assert!(!st.apply_push(todo("a", TodoStatus::InProgress, None, 99)));
        assert!(!st.needs_confirm());

        let src = include_str!("todo_panel.rs");
        for wired in [
            "changed |= self.todo_panel.apply_push(item);\n        }\n        self.confirm_todos_async(cx);",
            "this.todo_panel.apply_reply(item, issued_seq);\n                        this.confirm_todos_async(cx);",
        ] {
            assert!(
                src.contains(wired),
                "live values must be confirmed: {wired}"
            );
        }
    }

    #[test]
    fn failed_confirm_list_keeps_the_ghost_dirty_and_retries_on_a_bounded_backoff() {
        use std::time::Duration;
        let mut st = TodoPanelState::default();
        let (g, _) = st.begin_fetch().unwrap();
        assert_eq!(
            st.land_fetch(g, Some(Vec::new())),
            Some(TodoFetchNext::Idle)
        );
        // A stale live push shows a todo storage no longer has; every confirm attempt fails.
        st.apply_push(todo("ghost", TodoStatus::Pending, None, 1));
        for secs in [1, 2, 4, 8, 16] {
            let (g, _) = st
                .begin_fetch()
                .expect("the confirm (or its retry) is issued");
            assert_eq!(
                st.land_fetch(g, None),
                Some(TodoFetchNext::RetryAfter(Duration::from_secs(secs)))
            );
            assert!(
                st.retry_armed && st.confirm_seq > st.confirmed_seq,
                "still dirty after a failed confirm; the armed retry owns it"
            );
            assert!(st.items.contains_key("ghost"));
        }
        let (g, _) = st.begin_fetch().unwrap();
        assert_eq!(
            st.land_fetch(g, None),
            Some(TodoFetchNext::Idle),
            "bounded: the next event-driven trigger retries"
        );
        assert!(st.needs_confirm(), "the dirty mark survives the give-up");
        // The next trigger (push, reply, open, resync) confirms and clears the ghost.
        st.fetch_failures = 0;
        let (g, _) = st.begin_fetch().unwrap();
        assert_eq!(
            st.land_fetch(g, Some(Vec::new())),
            Some(TodoFetchNext::Idle)
        );
        assert!(!st.items.contains_key("ghost"));
        assert!(!st.needs_confirm());
        assert_eq!(st.fetch_failures, 0);

        // A failed list with nothing to confirm is not retried behind the user's back.
        let (g, _) = st.begin_fetch().unwrap();
        assert_eq!(st.land_fetch(g, None), Some(TodoFetchNext::Idle));

        let src = include_str!("todo_panel.rs");
        for wired in [
            "TodoFetchNext::RetryAfter(delay) => this.retry_todo_list_after(delay, cx),",
            "if this.todo_panel.retry_due(generation, shown) {",
            "match this.todo_panel.follow_up(next, shown) {",
            "pub(crate) fn refresh_todos_async(&mut self, cx: &mut Context<Self>) {\n        self.todo_panel.fetch_failures = 0;",
        ] {
            assert!(src.contains(wired), "retry wiring: {wired}");
        }
    }

    #[test]
    fn a_hidden_todo_tool_never_refetches_or_retries_and_reopening_lists_again() {
        use std::time::Duration;
        let mut st = TodoPanelState::default();
        // A reply owed a refetch, but the drawer closed while it was in flight.
        let (g, _) = st.begin_fetch().unwrap();
        st.owe_refresh();
        assert_eq!(st.begin_fetch(), None, "second trigger coalesces");
        let next = st.land_fetch(g, Some(Vec::new())).unwrap();
        assert_eq!(next, TodoFetchNext::Refetch);
        assert_eq!(st.follow_up(next, false), TodoFetchNext::Idle);
        assert_eq!(st.follow_up(next, true), TodoFetchNext::Refetch);

        // A failed list arms a retry; closing the drawer disarms it at landing...
        st.apply_push(todo("ghost", TodoStatus::Pending, None, 1));
        let (g, _) = st.begin_fetch().unwrap();
        let next = st.land_fetch(g, None).unwrap();
        assert_eq!(next, TodoFetchNext::RetryAfter(Duration::from_secs(1)));
        assert_eq!(st.follow_up(next, false), TodoFetchNext::Idle);
        assert!(!st.retry_armed);
        assert!(!st.retry_due(g, true), "no timer was armed");

        // ...or when its timer fires after the drawer closed.
        let (g, _) = st.begin_fetch().unwrap();
        let next = st.land_fetch(g, None).unwrap();
        assert_eq!(st.follow_up(next, true), next);
        assert!(!st.retry_due(g, false), "hidden: the timer does not resend");
        assert!(!st.retry_armed, "and disarms itself");
        assert!(!st.retry_due(g, true), "a later fire is a no-op too");

        // The debt stays owed: the next open edge lists again.
        assert!(st.needs_confirm());
        assert!(st.begin_fetch().is_some());
    }

    #[test]
    fn not_found_mutation_confirms_the_list_and_clears_the_ghost() {
        let mut st = TodoPanelState::default();
        let (g, _) = st.begin_fetch().unwrap();
        st.land_fetch(g, Some(Vec::new()));
        st.apply_push(todo("ghost", TodoStatus::Pending, None, 1));
        let (g, _) = st.begin_fetch().unwrap();
        assert_eq!(
            st.land_fetch(g, None),
            Some(TodoFetchNext::RetryAfter(std::time::Duration::from_secs(1)))
        );
        // Before the retry fires the user acts on the ghost and the daemon says NotFound.
        let nf = tmate_client::ClientError::Remote {
            code: "todo_not_found".into(),
            message: "gone".into(),
        };
        assert!(todo_error_is_not_found(&nf));
        assert!(!todo_error_is_not_found(
            &tmate_client::ClientError::Remote {
                code: "unknown_team".into(),
                message: String::new(),
            }
        ));
        let (g, _) = st.begin_fetch().unwrap();
        assert_eq!(
            st.land_fetch(g, Some(Vec::new())),
            Some(TodoFetchNext::Idle)
        );
        assert!(!st.items.contains_key("ghost"));
        assert_eq!(st.fetch_failures, 0, "a landed list resets the backoff");
        let src = include_str!("todo_panel.rs");
        assert!(
            src.contains(
                "if todo_error_is_not_found(&err) && this.todo_panel.owe_event_refresh() {\n                            this.issue_todo_list(cx);"
            ),
            "NotFound must trigger a confirming list, not only a banner"
        );
    }

    #[test]
    fn repeated_not_found_reuses_a_pending_backoff_and_restarts_only_when_exhausted() {
        use std::time::Duration;
        let mut st = TodoPanelState::default();
        let (g, _) = st.begin_fetch().unwrap();
        st.land_fetch(g, Some(vec![todo("ghost", TodoStatus::Pending, None, 1)]));
        // First NotFound: nothing pending, so it is issued with a fresh budget.
        assert!(st.owe_event_refresh());
        let (mut g, _) = st.begin_fetch().unwrap();
        for secs in [1, 2, 4, 8, 16] {
            assert_eq!(
                st.land_fetch(g, None),
                Some(TodoFetchNext::RetryAfter(Duration::from_secs(secs))),
                "repeated clicks never cut the backoff short"
            );
            for _ in 0..3 {
                assert!(
                    !st.owe_event_refresh(),
                    "a pending {secs}s retry is reused, not pre-empted"
                );
            }
            assert_eq!(st.fetch_failures, secs.trailing_zeros() + 1, "budget kept");
            g = st.begin_fetch().unwrap().0; // the armed timer fires
        }
        assert_eq!(st.land_fetch(g, None), Some(TodoFetchNext::Idle));
        assert!(
            st.owe_event_refresh(),
            "exhausted: the next NotFound restarts"
        );
        assert_eq!(st.fetch_failures, 0);
        let (g, _) = st.begin_fetch().unwrap();
        assert_eq!(
            st.land_fetch(g, Some(Vec::new())),
            Some(TodoFetchNext::Idle)
        );
        assert!(!st.items.contains_key("ghost"));
    }

    #[test]
    fn clean_cache_not_found_owes_a_refresh_until_a_list_lands() {
        use std::time::Duration;
        let mut st = TodoPanelState::default();
        st.owe_refresh();
        let (g, _) = st.begin_fetch().unwrap();
        // A confirmed, clean cache (no live push): the ghost's delete push was missed.
        assert_eq!(
            st.land_fetch(g, Some(vec![todo("ghost", TodoStatus::Pending, None, 1)])),
            Some(TodoFetchNext::Idle)
        );
        assert!(!st.needs_confirm(), "clean cache, nothing dirty");
        // A mutation on it answers `todo_not_found` (no backoff pending: issued now).
        assert!(st.owe_event_refresh());
        let (g, _) = st.begin_fetch().unwrap();
        assert_eq!(
            st.land_fetch(g, None),
            Some(TodoFetchNext::RetryAfter(Duration::from_secs(1))),
            "a failed list keeps the debt and backs off instead of going idle"
        );
        let (g, _) = st.begin_fetch().unwrap();
        assert_eq!(
            st.land_fetch(g, None),
            Some(TodoFetchNext::RetryAfter(Duration::from_secs(2)))
        );
        assert!(st.items.contains_key("ghost"));
        let (g, _) = st.begin_fetch().unwrap();
        assert_eq!(
            st.land_fetch(g, Some(Vec::new())),
            Some(TodoFetchNext::Idle)
        );
        assert!(!st.items.contains_key("ghost"), "converged");
        let (g, _) = st.begin_fetch().unwrap();
        assert_eq!(
            st.land_fetch(g, None),
            Some(TodoFetchNext::Idle),
            "settled debt is not retried behind the user's back"
        );
    }

    #[test]
    fn exhausted_refresh_debt_is_resumed_by_the_next_delete_or_refused_push() {
        // `refresh_todos_async`, as `confirm_todos_async` runs it when `needs_confirm`.
        fn refresh(st: &mut TodoPanelState) -> u64 {
            st.fetch_failures = 0;
            st.owe_refresh();
            st.begin_fetch().unwrap().0
        }
        // Pushes that leave nothing dirty: a tombstone for another row, a refused revive.
        for (why, event) in [
            ("tombstone", dead("other", 5)),
            ("refused revive", todo("gone", TodoStatus::Pending, None, 5)),
        ] {
            let mut st = TodoPanelState::default();
            st.deleted_ids.insert("gone".into());
            st.owe_refresh();
            let (g, _) = st.begin_fetch().unwrap();
            st.land_fetch(g, Some(vec![todo("ghost", TodoStatus::Pending, None, 1)]));
            assert!(!st.needs_confirm(), "{why}: clean, confirmed cache");
            // A mutation on the ghost answers `todo_not_found`; every retry fails until give-up.
            let mut g = refresh(&mut st);
            let mut next = st.land_fetch(g, None);
            while let Some(TodoFetchNext::RetryAfter(_)) = next {
                g = st.begin_fetch().unwrap().0;
                next = st.land_fetch(g, None);
            }
            assert_eq!(next, Some(TodoFetchNext::Idle), "{why}: retries exhausted");
            assert!(st.items.contains_key("ghost"));
            st.apply_push(event);
            assert!(
                st.needs_confirm(),
                "{why}: the unsettled debt re-arms one bounded list"
            );
            let g = refresh(&mut st);
            assert!(!st.needs_confirm(), "{why}: one list in flight at a time");
            assert_eq!(
                st.land_fetch(g, Some(Vec::new())),
                Some(TodoFetchNext::Idle)
            );
            assert!(!st.items.contains_key("ghost"), "{why}: converged");
            st.apply_push(dead("third", 6));
            assert!(!st.needs_confirm(), "{why}: settled debt never re-fetches");
        }
    }

    #[test]
    fn events_during_a_pending_backoff_reuse_its_timer_and_budget() {
        use std::time::Duration;
        for (why, event) in [
            ("tombstone", dead("other", 5)),
            ("refused revive", todo("gone", TodoStatus::Pending, None, 5)),
            ("live push", todo("live", TodoStatus::Pending, None, 5)),
        ] {
            let mut st = TodoPanelState::default();
            st.deleted_ids.insert("gone".into());
            st.owe_refresh();
            let (mut g, _) = st.begin_fetch().unwrap();
            for secs in [1, 2, 4, 8, 16] {
                assert_eq!(
                    st.land_fetch(g, None),
                    Some(TodoFetchNext::RetryAfter(Duration::from_secs(secs))),
                    "{why}: the backoff keeps growing"
                );
                st.apply_push(event.clone());
                assert!(
                    !st.needs_confirm(),
                    "{why}: a pending {secs}s retry is reused, not pre-empted or reset"
                );
                assert_eq!(st.fetch_failures, secs.trailing_zeros() + 1);
                // The armed timer fires.
                g = st.begin_fetch().unwrap().0;
            }
            assert_eq!(st.land_fetch(g, None), Some(TodoFetchNext::Idle));
            st.apply_push(event);
            assert!(
                st.needs_confirm(),
                "{why}: exhausted, the event restarts the budget"
            );
        }
    }

    #[test]
    fn coalesced_refresh_debt_survives_a_failed_in_flight_list() {
        use std::time::Duration;
        let mut st = TodoPanelState::default();
        let (g, _) = st.begin_fetch().unwrap();
        st.land_fetch(g, Some(Vec::new()));
        // A list is in flight when open/Resync/NotFound owes a refresh (coalesced into the slot).
        let (g, _) = st.begin_fetch().unwrap();
        st.owe_refresh();
        assert!(st.begin_fetch().is_none());
        // Both the in-flight list and the follow-up retries fail: the debt is never dropped.
        let mut gen_ = g;
        for secs in [1, 2] {
            assert_eq!(
                st.land_fetch(gen_, None),
                Some(TodoFetchNext::RetryAfter(Duration::from_secs(secs)))
            );
            gen_ = st.begin_fetch().unwrap().0;
        }
        assert_eq!(
            st.land_fetch(gen_, Some(Vec::new())),
            Some(TodoFetchNext::Idle)
        );
        // A list issued before the debt does not settle it.
        let (g, _) = st.begin_fetch().unwrap();
        st.owe_refresh();
        assert_eq!(
            st.land_fetch(g, Some(Vec::new())),
            Some(TodoFetchNext::Refetch)
        );
        let src = include_str!("todo_panel.rs");
        assert!(src.contains(
            "self.todo_panel.fetch_failures = 0;\n        self.todo_panel.owe_refresh();"
        ));
    }

    #[test]
    fn every_list_entry_shares_one_in_flight_slot() {
        let mut st = TodoPanelState::default();
        // A push-driven confirm is in flight when the same batch carries a Resync.
        let (g1, _) = st.begin_fetch().unwrap();
        assert!(st.begin_fetch().is_none(), "no second concurrent ListTodos");
        assert!(st.begin_fetch().is_none(), "coalesced");
        assert_eq!(
            st.land_fetch(g1, Some(Vec::new())),
            Some(TodoFetchNext::Refetch),
            "exactly one follow-up for the coalesced callers"
        );
        let (g2, _) = st.begin_fetch().unwrap();
        assert_eq!(
            st.land_fetch(g2, Some(Vec::new())),
            Some(TodoFetchNext::Idle)
        );
        assert_eq!(st.land_fetch(g1, Some(Vec::new())), None, "stale reply");

        let src = include_str!("todo_panel.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap();
        assert_eq!(prod.matches("client.list_todos(").count(), 1);
        assert_eq!(
            prod.matches("fetch_gen = self.fetch_gen.wrapping_add(1)")
                .count(),
            1
        );
        assert!(!prod.contains("todo_panel.fetch_gen = "));
        assert!(!prod.contains("todo_panel.fetch_in_flight = "));
        let refresh = prod
            .split("pub(crate) fn refresh_todos_async(")
            .nth(1)
            .and_then(|s| s.split("\n    }\n").next())
            .unwrap();
        assert!(refresh.contains("self.issue_todo_list(cx);"));
    }

    #[test]
    fn switching_current_and_all_scope_drops_drafts_and_menus() {
        let team = Some((true, "team-a".to_string()));
        let ws = Some((false, "ws-1".to_string()));
        for key in [team, ws] {
            let current = todo_anchor_of(key.clone(), None);
            let all = todo_anchor_of(key.clone(), Some(TodoScope::All));
            assert_eq!(
                current,
                todo_anchor_of(key.clone(), Some(TodoScope::Current))
            );
            assert!(
                !todo_transient_live(Some(&current), Some(&all)),
                "Current -> All"
            );
            assert!(
                !todo_transient_live(Some(&all), Some(&current)),
                "All -> Current"
            );
        }
        assert_eq!(
            todo_anchor_of(None, Some(TodoScope::Current)),
            TodoAnchor::Global
        );
    }

    #[test]
    fn long_assign_menu_is_window_bounded_and_scrolls() {
        let natural = todo_menu_height(40, 0);
        let fit = todo_menu_fit_height(natural, 400.0);
        assert!(fit <= 400.0 - 16.0 && fit < natural);
        let origin = todo_menu_origin(
            point(px(100.0), px(390.0)),
            size(px(TODO_MENU_W), px(fit)),
            size(px(800.0), px(400.0)),
        );
        assert!(f32::from(origin.y) >= 8.0 && f32::from(origin.y) + fit <= 392.0);
        // Short menus keep their natural height.
        assert_eq!(
            todo_menu_fit_height(todo_menu_height(3, 0), 400.0),
            todo_menu_height(3, 0)
        );
        let src = include_str!("todo_panel.rs");
        let scroll = src.split(".id(\"todo-assign-scroll\")").nth(1).unwrap();
        let scroll = &scroll[..scroll.find(".child(list)").unwrap()];
        assert!(scroll.contains(".pr_3()") && scroll.contains(".overflow_y_scrollbar()"));
    }

    #[test]
    fn drafts_and_menus_are_bound_to_the_context_they_were_opened_in() {
        let team_a = TodoAnchor::Team("team-a".into(), TodoScope::Current);
        let team_b = TodoAnchor::Team("team-b".into(), TodoScope::Current);
        let ws = TodoAnchor::Workspace("ws-1".into(), TodoScope::Current);
        assert!(todo_transient_live(Some(&team_a), Some(&team_a)));
        assert!(!todo_transient_live(Some(&team_a), Some(&team_b)));
        assert!(!todo_transient_live(Some(&ws), Some(&team_a)));
        assert!(!todo_transient_live(Some(&team_a), None), "drawer hidden");
        assert!(!todo_transient_live(None, None));
        let lib = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs"),
        )
        .unwrap();
        assert!(
            lib.contains("self.reconcile_todo_transient();"),
            "render must drop drafts/menus once their context is gone"
        );
        let src = include_str!("todo_panel.rs");
        let submit = src
            .split("pub(crate) fn submit_todo_input")
            .nth(1)
            .unwrap()
            .split("match mode")
            .next()
            .unwrap();
        assert!(
            submit.contains("todo_transient_is_live()"),
            "a stale draft must never be submitted into the new context"
        );
    }

    #[test]
    fn context_menu_flips_and_clamps_inside_the_window() {
        let vp = size(px(1000.0), px(700.0));
        let menu = size(px(TODO_MENU_W), px(todo_menu_height(6, 1)));
        let o = todo_menu_origin(point(px(100.0), px(100.0)), menu, vp);
        assert_eq!((f32::from(o.x), f32::from(o.y)), (100.0, 100.0));
        // Bottom-right corner: flips left and up so the whole menu stays visible.
        let o = todo_menu_origin(point(px(990.0), px(690.0)), menu, vp);
        assert_eq!(f32::from(o.x), 990.0 - TODO_MENU_W);
        assert_eq!(f32::from(o.y), 690.0 - f32::from(menu.height));
        // Too tall to flip fully: clamped to the 8px margin.
        let tall = size(px(TODO_MENU_W), px(650.0));
        let o = todo_menu_origin(point(px(500.0), px(300.0)), tall, vp);
        assert_eq!(f32::from(o.y), 8.0);
        assert!(f32::from(o.y) + 650.0 <= 700.0 - 8.0 + 0.01);
    }

    #[test]
    fn failed_first_load_is_an_error_state_not_the_empty_state() {
        assert_eq!(todo_body(false, true, true, false), TodoBody::LoadFailed);
        assert_eq!(todo_body(false, false, true, false), TodoBody::Loading);
        assert_eq!(todo_body(true, false, true, false), TodoBody::Empty);
        assert_eq!(todo_body(true, false, true, true), TodoBody::List);
        assert_eq!(todo_body(true, false, false, false), TodoBody::List);
    }

    #[test]
    fn mutation_errors_map_to_localized_keys_never_raw_text() {
        use tmate_client::ClientError as E;
        let remote = |code: &str| E::Remote {
            code: code.into(),
            message: "raw english".into(),
        };
        assert_eq!(
            todo_mutation_error_key(&remote("todo_not_found")),
            TextKey::TodoErrNotFound
        );
        assert_eq!(
            todo_mutation_error_key(&remote("invalid_todo_title")),
            TextKey::TodoErrInvalidTitle
        );
        assert_eq!(
            todo_mutation_error_key(&remote("unknown_workspace")),
            TextKey::TodoErrUnknownScope
        );
        assert_eq!(
            todo_mutation_error_key(&remote("unknown_assignee")),
            TextKey::TodoErrUnknownAssignee
        );
        assert_eq!(
            todo_mutation_error_key(&remote("storage")),
            TextKey::TodoMutateFailed
        );
        assert_eq!(
            todo_mutation_error_key(&E::DaemonUnavailable {
                endpoint: "x".into(),
                reason: "y".into()
            }),
            TextKey::TodoErrDaemonUnavailable
        );
        for loc in [Locale::En, Locale::ZhCn] {
            assert!(!t(loc, TextKey::TodoMutateFailed).contains("{err}"));
        }
        let src = include_str!("todo_panel.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap();
        assert!(
            !prod.contains("replace(\"{err}\""),
            "mutation banners must not splice raw error text"
        );
    }

    #[test]
    fn assign_candidates_prefer_the_todo_team_and_dedupe_aliases() {
        let member = |alias: &str, pane: Option<&str>| tmate_domain::TeamMember {
            alias: alias.into(),
            pane_id: pane.map(str::to_string),
            ..Default::default()
        };
        let teams = vec![
            tmate_domain::Team {
                id: "team-a".into(),
                members: vec![member("lead", Some("pane-l")), member("dev", None)],
                ..Default::default()
            },
            tmate_domain::Team {
                id: "team-b".into(),
                members: vec![member("@Lead", Some("pane-x")), member("ops", None)],
                ..Default::default()
            },
        ];
        let labels =
            |v: Vec<(String, Option<String>)>| v.into_iter().map(|(l, _)| l).collect::<Vec<_>>();
        assert_eq!(
            labels(assign_candidates(&teams, Some("team-a"))),
            vec!["dev", "lead"]
        );
        assert_eq!(
            labels(assign_candidates(&teams, None)),
            vec!["dev", "lead", "ops"]
        );
        assert_eq!(
            assign_candidates(&teams, Some("team-a"))[1].1.as_deref(),
            Some("pane-l")
        );
    }

    #[test]
    fn todo_panel_never_blocks_the_ui_thread() {
        let src = include_str!("todo_panel.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap();
        for needle in ["block_on(", "refresh_sync(", "std::process::Command"] {
            assert!(
                !prod.contains(needle),
                "todo_panel.rs must not call {needle}"
            );
        }
    }
}
