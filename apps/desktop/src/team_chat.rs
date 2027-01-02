//! Teams & Team Chat UI:
//! - Dedicated left Teams sidebar (team list, member workspaces with live status & jump-to-pane, `+` create team)
//! - Team header with clickable `@alias` member pills, inline `+ Add Workspace` picker, and Delete Team
//! - Scrollable message stream with live Dispatch Cards (`Queued` / `Running` / `Done` / `Failed` / `Cancelled`)
//! - Collapsible ANSI-cleaned output excerpts, `Open Pane`, and `Cancel`
//! - Composer bar with live inline `@` autocomplete popover + clickable `@all` / `@member` quick-mention chips

use crate::gpui::prelude::FluentBuilder as _;
use crate::views::agent_activity::AgentActivity;
use crate::{ActiveModal, ActiveView, TmateApp, agent_icon};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, Textarea},
    scroll::ScrollableElement as _,
    switch::Switch,
    v_flex,
};
use gpui_kit::*;
use tmate_domain::{
    Dispatch, DispatchStatus, PaneRecord, Team, TeamKind, TeamMember, TeamMessage,
    TeamMessageAuthor, new_id,
};
use tmate_i18n::{TextKey, t};

/// Maximum width of a Team Chat bubble column, relative to the message stream.
const CHAT_BUBBLE_MAX_WIDTH: f32 = 0.8;
/// Number of categorical avatar colors (`chart_1..=chart_5` theme tokens).
const CHAT_AVATAR_PALETTE_LEN: usize = 5;
/// Messages fetched per Team Chat page (latest page on entry, then each older page).
pub(crate) const TEAM_CHAT_PAGE_SIZE: usize = 100;
/// Prefetch the next older page once the reader is within this distance of the top.
const TEAM_CHAT_PREFETCH_TOP_PX: f32 = 600.0;
/// New messages keep the stream pinned to the bottom only when the reader is this close to it.
const TEAM_CHAT_STICK_BOTTOM_PX: f32 = 80.0;

/// Largest page the daemon returns (`Store::list_team_messages` clamps `limit` to 500).
const TEAM_CHAT_MAX_PAGE: usize = 500;
/// First retry delay after an older-page request fails; doubles per failure up to the cap.
const TEAM_CHAT_OLDER_RETRY_BASE: std::time::Duration = std::time::Duration::from_secs(2);
const TEAM_CHAT_OLDER_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(60);
/// Frames to wait for the prepended layout before giving up on the sub-item anchor offset.
const TEAM_CHAT_ANCHOR_MAX_FRAMES: u8 = 4;

/// Paging state for the active Team Chat stream. `generation` changes whenever the
/// viewed Team changes, so in-flight responses for the previous Team are dropped.
/// `older_epoch` additionally changes when the latest page replaces the stream, so
/// older pages requested against the discarded stream are dropped too.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct TeamChatHistory {
    pub(crate) team_id: Option<String>,
    pub(crate) generation: u64,
    pub(crate) older_epoch: u64,
    pub(crate) initial_loaded: bool,
    pub(crate) has_more: bool,
    pub(crate) loading_older: bool,
    pub(crate) older_failures: u32,
    pub(crate) older_retry_at: Option<std::time::Instant>,
}

impl TeamChatHistory {
    /// Points the history at `team_id`; returns `true` when the Team changed and the
    /// caller must discard the messages loaded for the previous Team.
    pub(crate) fn switch_to(&mut self, team_id: Option<&str>) -> bool {
        if self.team_id.as_deref() == team_id {
            return false;
        }
        self.team_id = team_id.map(str::to_owned);
        self.generation = self.generation.wrapping_add(1);
        self.initial_loaded = false;
        self.has_more = false;
        self.reset_older_paging();
        true
    }

    fn reset_older_paging(&mut self) {
        self.older_epoch = self.older_epoch.wrapping_add(1);
        self.loading_older = false;
        self.older_failures = 0;
        self.older_retry_at = None;
    }

    pub(crate) fn accepts(&self, team_id: &str, generation: u64) -> bool {
        self.generation == generation && self.team_id.as_deref() == Some(team_id)
    }

    pub(crate) fn accepts_older(&self, team_id: &str, generation: u64, epoch: u64) -> bool {
        self.accepts(team_id, generation) && self.older_epoch == epoch
    }

    /// Records a merged latest page. When it replaced the stream (gap), older pages
    /// still in flight were requested against the discarded stream and must be dropped.
    pub(crate) fn latest_page_applied(
        &mut self,
        first_page: bool,
        replaced: bool,
        page_len: usize,
    ) {
        if replaced {
            self.reset_older_paging();
        }
        if first_page || replaced {
            self.initial_loaded = true;
            self.has_more = page_len >= TEAM_CHAT_PAGE_SIZE;
        }
    }

    /// An older page that arrives while Team Chat is hidden is dropped instead of
    /// prepended (prepending would shift the stream under the reader's scroll offset with
    /// no frame to re-pin it). Only the in-flight flag settles; `has_more`, the stream and
    /// any backoff stay untouched, so paging resumes by itself once Team Chat is shown.
    pub(crate) fn older_page_discarded(&mut self) {
        self.loading_older = false;
    }

    pub(crate) fn older_page_loaded(&mut self, has_more: bool) {
        self.loading_older = false;
        self.older_failures = 0;
        self.older_retry_at = None;
        self.has_more = has_more;
    }

    /// Backs off after a failed older-page request so the next frames do not re-send it.
    /// Returns the delay after which the caller wakes the view to retry.
    pub(crate) fn older_page_failed(&mut self, now: std::time::Instant) -> std::time::Duration {
        self.loading_older = false;
        self.older_failures = self.older_failures.saturating_add(1);
        let factor = 1u32 << (self.older_failures - 1).min(5);
        let delay = (TEAM_CHAT_OLDER_RETRY_BASE * factor).min(TEAM_CHAT_OLDER_RETRY_MAX);
        self.older_retry_at = Some(now + delay);
        delay
    }

    /// Whether a backoff wake-up armed for `(team_id, generation, epoch)` should retry
    /// now: Team Chat is the visible view, same Team and stream, still near the top,
    /// nothing in flight, delay elapsed. While another view is shown nothing is sent;
    /// returning to Team Chat re-renders the stream, which resumes paging by itself.
    pub(crate) fn older_retry_due(
        &self,
        teams_visible: bool,
        team_id: &str,
        generation: u64,
        epoch: u64,
        scroll_top_px: f32,
        now: std::time::Instant,
    ) -> bool {
        teams_visible
            && self.accepts_older(team_id, generation, epoch)
            && self.should_prefetch_older(scroll_top_px, now)
    }

    /// `scroll_top_px` is how far the stream is scrolled down from its top edge.
    pub(crate) fn should_prefetch_older(
        &self,
        scroll_top_px: f32,
        now: std::time::Instant,
    ) -> bool {
        self.initial_loaded
            && self.has_more
            && !self.loading_older
            && self.older_retry_at.is_none_or(|at| now >= at)
            && scroll_top_px <= TEAM_CHAT_PREFETCH_TOP_PX
    }
}

fn team_message_order(a: &TeamMessage, b: &TeamMessage) -> std::cmp::Ordering {
    a.created_at_ms
        .cmp(&b.created_at_ms)
        .then_with(|| a.id.cmp(&b.id))
}

/// Merges the latest page into the loaded stream, keeping older pages. Returns
/// `(new_tail, replaced)`: whether a newer message now ends the stream, and whether
/// the stream was reset because the page could not be stitched to it (gap).
pub(crate) fn merge_latest_team_messages(
    loaded: &mut Vec<TeamMessage>,
    page: Vec<TeamMessage>,
    page_size: usize,
) -> (bool, bool) {
    let old_tail = loaded.last().map(|m| (m.created_at_ms, m.id.clone()));
    let gap = match (loaded.last(), page.first()) {
        (Some(last), Some(first)) => {
            page.len() >= page_size && team_message_order(first, last).is_gt()
        }
        _ => false,
    };
    if gap || loaded.is_empty() {
        *loaded = page;
        loaded.sort_by(team_message_order);
        loaded.dedup_by(|a, b| a.id == b.id);
        return (!loaded.is_empty(), gap);
    }
    for msg in page {
        if let Some(slot) = loaded.iter_mut().rev().find(|m| m.id == msg.id) {
            *slot = msg;
        } else {
            loaded.push(msg);
        }
    }
    loaded.sort_by(team_message_order);
    let new_tail = loaded.last().map(|m| (m.created_at_ms, m.id.clone()));
    (new_tail != old_tail, false)
}

/// Prepends an older page requested with `limit`, dropping messages already loaded.
/// Returns `(added, has_more)`; paging stops once a short or fully duplicated page arrives.
pub(crate) fn prepend_older_team_messages(
    loaded: &mut Vec<TeamMessage>,
    older: Vec<TeamMessage>,
    limit: usize,
) -> (usize, bool) {
    let full_page = older.len() >= limit;
    let known: std::collections::HashSet<&str> = loaded.iter().map(|m| m.id.as_str()).collect();
    let mut fresh: Vec<TeamMessage> = older
        .into_iter()
        .filter(|m| !known.contains(m.id.as_str()))
        .collect();
    fresh.sort_by(team_message_order);
    fresh.dedup_by(|a, b| a.id == b.id);
    let added = fresh.len();
    if added > 0 {
        fresh.append(loaded);
        fresh.sort_by(team_message_order);
        *loaded = fresh;
    }
    (added, full_page && added > 0)
}

/// Index of the message with id `anchor_id`. The reader's anchor is tracked by stable
/// message id: a prepended older page (or a late message in the same millisecond) may
/// sort on either side of it, so `old index + added` can point at a different message.
pub(crate) fn team_chat_anchor_index(loaded: &[TeamMessage], anchor_id: &str) -> Option<usize> {
    loaded.iter().position(|m| m.id == anchor_id)
}

/// Id of the message at layout index `top_ix` of the last rendered frame. The scroll
/// handle's indices refer to that frame's children, so they must never be looked up in
/// `team_messages`, which a newer page may already have changed before the next paint.
pub(crate) fn team_chat_rendered_anchor(rendered: &[String], top_ix: usize) -> Option<String> {
    rendered.get(top_ix).cloned()
}

/// `(before_ms, limit)` for the next older page. The daemon filters `created_at < before`
/// and orders by `(created_at, id)` descending, so `oldest + 1` re-includes the loaded
/// messages of the oldest millisecond; the limit is widened by their count so a full page
/// always carries new messages, even when one millisecond holds more than a page.
/// Known limit (no protocol/schema change in Epoch 1): `ListTeamMessages` caps a page at
/// 500 and only filters by `created_at < before`, so at most 500 messages of a single
/// millisecond can be loaded. Once that millisecond alone reaches the cap, paging steps
/// past it (`before = oldest`) to keep loading earlier history instead of re-requesting
/// the same page forever; any further messages of that millisecond are not shown. An
/// exact `(created_at, id)` cursor (`before_id`) is left to an Epoch 2 protocol change.
pub(crate) fn team_chat_older_request(loaded: &[TeamMessage]) -> Option<(i64, usize)> {
    let oldest = loaded.first()?.created_at_ms;
    let same_ms = loaded
        .iter()
        .take_while(|m| m.created_at_ms == oldest)
        .count();
    if same_ms < TEAM_CHAT_MAX_PAGE {
        let limit = (same_ms + TEAM_CHAT_PAGE_SIZE).min(TEAM_CHAT_MAX_PAGE);
        Some((oldest.saturating_add(1), limit))
    } else {
        Some((oldest, TEAM_CHAT_PAGE_SIZE))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AnchorStep {
    Wait,
    Apply,
    GiveUp,
}

/// Decides when the sub-item anchor offset may be applied after older messages were
/// prepended. GPUI runs `on_next_frame` callbacks before the frame's prepaint, where
/// `scroll_to_top_of_item` overwrites the y offset; the offset is only applied once the
/// handle reports the anchor item pinned to the top with the new layout. When the anchor
/// moved (`target_ix != pinned_ix`) the pin is re-sent this frame, and the current top
/// still reflects the old layout, so it waits at least one more frame.
pub(crate) fn team_chat_anchor_step(
    target_ix: usize,
    pinned_ix: usize,
    top: (usize, f32),
    frames_waited: u8,
) -> AnchorStep {
    let repinned = target_ix != pinned_ix;
    if !repinned && top.0 == target_ix && top.1.abs() < 1.0 {
        AnchorStep::Apply
    } else if frames_waited >= TEAM_CHAT_ANCHOR_MAX_FRAMES {
        AnchorStep::GiveUp
    } else {
        AnchorStep::Wait
    }
}

/// Each frame re-resolves the anchor by its stable id, so a message merged in while the
/// layout settles (e.g. a late message of the same millisecond) cannot shift the pin.
fn restore_team_chat_anchor_delta(
    this: WeakEntity<TmateApp>,
    handle: ScrollHandle,
    anchor_id: String,
    pinned_ix: usize,
    delta: Pixels,
    frames_waited: u8,
    window: &mut Window,
) {
    window.on_next_frame(move |window, cx| {
        // Leaving Team Chat abandons the pin: no scroll writes or redraws while hidden.
        let Some(ix) = this.upgrade().and_then(|app| {
            let app = app.read(cx);
            (app.active_view == ActiveView::TeamChat)
                .then(|| team_chat_anchor_index(&app.team_messages, &anchor_id))
                .flatten()
        }) else {
            return;
        };
        if ix != pinned_ix {
            handle.scroll_to_top_of_item(ix);
        }
        let (top_ix, top_delta) = handle.logical_scroll_top();
        match team_chat_anchor_step(ix, pinned_ix, (top_ix, f32::from(top_delta)), frames_waited) {
            AnchorStep::Apply => {
                let offset = handle.offset();
                handle.set_offset(point(offset.x, offset.y + delta));
            }
            AnchorStep::Wait => {
                restore_team_chat_anchor_delta(
                    this,
                    handle,
                    anchor_id,
                    ix,
                    delta,
                    frames_waited + 1,
                    window,
                );
            }
            AnchorStep::GiveUp => return,
        }
        window.refresh();
    });
}

/// `offset_y` is the (non-positive) scroll offset and `max_y` the maximum scroll distance.
pub(crate) fn team_chat_near_bottom(offset_y: f32, max_y: f32) -> bool {
    max_y + offset_y <= TEAM_CHAT_STICK_BOTTOM_PX
}

/// Which edge of the Team Chat stream a message is anchored to: the local user's own
/// messages on the right, every other author (Members, System) on the left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChatSide {
    Left,
    Right,
}

pub(crate) fn team_message_side(author: &TeamMessageAuthor) -> ChatSide {
    match author {
        TeamMessageAuthor::User => ChatSide::Right,
        TeamMessageAuthor::Member { .. } | TeamMessageAuthor::System => ChatSide::Left,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChatAvatar {
    User,
    System,
    /// Initials plus an index into the categorical palette, both derived only from the
    /// member's alias (its pane id when unlabeled), so a member keeps its look everywhere.
    Member {
        initials: String,
        palette: usize,
    },
}

pub(crate) fn team_message_avatar(author: &TeamMessageAuthor) -> ChatAvatar {
    match author {
        TeamMessageAuthor::User => ChatAvatar::User,
        TeamMessageAuthor::System => ChatAvatar::System,
        TeamMessageAuthor::Member { label, pane_id, .. } => {
            let key = if label.trim().is_empty() {
                pane_id.to_string()
            } else {
                label.trim().to_string()
            };
            ChatAvatar::Member {
                initials: avatar_initials(&key),
                palette: avatar_palette_index(&key),
            }
        }
    }
}

/// Up to two uppercase initials from the first alphanumeric character of the first two
/// `-` / `_` / `.` / space separated words (`dev-win` → `DW`, `lead` → `L`).
pub(crate) fn avatar_initials(name: &str) -> String {
    let initials: String = name
        .split(|c: char| matches!(c, '-' | '_' | '.' | '/') || c.is_whitespace())
        .filter_map(|word| word.chars().find(|c| c.is_alphanumeric()))
        .take(2)
        .flat_map(char::to_uppercase)
        .collect();
    if initials.is_empty() {
        "?".to_string()
    } else {
        initials
    }
}

/// Stable (FNV-1a, process- and release-independent) palette slot for an avatar key.
pub(crate) fn avatar_palette_index(key: &str) -> usize {
    let hash = key.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    (hash % CHAT_AVATAR_PALETTE_LEN as u64) as usize
}

/// Stop driving 80ms breathing animation ticks once a Running dispatch has been quiet
/// for more than 10 minutes so zombie/stale Running cards consume 0 idle CPU.
pub(crate) const DISPATCH_RUNNING_ANIM_QUIET_CAP_MS: i64 = 10 * 60 * 1000;

pub(crate) fn dispatch_is_actively_animating(dispatch: &Dispatch, now_ms: i64) -> bool {
    if dispatch.status != DispatchStatus::Running {
        return false;
    }
    let last_ms = dispatch
        .last_activity_ms
        .or(dispatch.acked_at_ms)
        .or(dispatch.sent_at_ms)
        .unwrap_or(dispatch.started_at_ms);
    now_ms.saturating_sub(last_ms) <= DISPATCH_RUNNING_ANIM_QUIET_CAP_MS
}

/// Cached check for system/user reduced-motion preference (never spawns subprocesses in render).
pub(crate) fn detect_reduced_motion() -> bool {
    static REDUCED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *REDUCED.get_or_init(|| {
        for key in ["TMATE_REDUCED_MOTION", "PREFERS_REDUCED_MOTION"] {
            if let Ok(val) = std::env::var(key) {
                let v = val.trim().to_ascii_lowercase();
                if matches!(v.as_str(), "1" | "true" | "yes" | "reduce") {
                    return true;
                }
            }
        }
        false
    })
}

fn format_local_hms(epoch_ms: i64) -> String {
    if epoch_ms <= 0 {
        return String::new();
    }
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(epoch_ms)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%H:%M:%S")
                .to_string()
        })
        .unwrap_or_default()
}

fn sanitize_slug_part(raw: &str) -> String {
    let base = if raw.trim() == "~" {
        "home"
    } else {
        raw.trim()
    };
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    cleaned.trim_matches('-').to_string()
}

/// Build a default member alias from the workspace display name (sanitized for `@mention`).
/// Collisions within a team are disambiguated with `-2`, `-3`, ...
fn build_team_member_alias(ws_name: &str, fallback_ws_id: &str) -> String {
    let ws = sanitize_slug_part(ws_name);
    if !ws.is_empty() {
        ws
    } else {
        let fb = sanitize_slug_part(fallback_ws_id);
        if fb.is_empty() {
            "member".to_string()
        } else {
            fb
        }
    }
}

fn dedup_team_member_alias(
    base: &str,
    used_lower: &mut std::collections::BTreeSet<String>,
) -> String {
    if used_lower.insert(base.to_ascii_lowercase()) {
        return base.to_string();
    }
    for n in 2..=9999 {
        let candidate = format!("{base}-{n}");
        if used_lower.insert(candidate.to_ascii_lowercase()) {
            return candidate;
        }
    }
    base.to_string()
}

/// Extract trailing `@<prefix>` token if the user is actively typing a mention.
fn active_at_mention_prefix(input: &str) -> Option<&str> {
    let last_token = input.rsplit(|c: char| c.is_whitespace()).next()?;
    if let Some(rest) = last_token.strip_prefix('@')
        && rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
    {
        return Some(rest);
    }
    None
}

fn is_mention_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/')
}

/// If the collapsed caret at `cursor` sits immediately after a completed `@mention`
/// (with or without a single trailing space), return the UTF-8 byte range to delete atomically.
pub(crate) fn atomic_mention_backspace_range(
    text: &str,
    cursor: usize,
    known_mentions: &[String],
) -> Option<std::ops::Range<usize>> {
    if cursor == 0 || cursor > text.len() || !text.is_char_boundary(cursor) {
        return None;
    }
    let before = &text[..cursor];
    let has_trailing_space = before.ends_with(' ');
    let token_end = if has_trailing_space {
        before.len() - 1
    } else {
        before.len()
    };
    let head = &before[..token_end];
    if head.is_empty() {
        return None;
    }
    let mut name_start = token_end;
    for (idx, ch) in head.char_indices().rev() {
        if is_mention_char(ch) {
            name_start = idx;
        } else {
            break;
        }
    }
    if name_start == token_end {
        return None;
    }
    let at_start = name_start.checked_sub(1)?;
    if head.as_bytes().get(at_start) != Some(&b'@') {
        return None;
    }
    if at_start > 0
        && !head[..at_start]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_whitespace())
    {
        return None;
    }
    let token = &head[at_start..token_end];
    let is_known = token.eq_ignore_ascii_case("@all")
        || known_mentions.iter().any(|m| m.eq_ignore_ascii_case(token));
    if is_known || has_trailing_space {
        Some(at_start..cursor)
    } else {
        None
    }
}

impl TmateApp {
    pub(crate) fn pane_is_agent_pane(&self, sess: &PaneRecord) -> bool {
        self.pane_detected_agent(sess).is_some() || sess.is_agent_pane()
    }

    pub(crate) fn pane_matches_team_kind(&self, sess: &PaneRecord, kind: Option<TeamKind>) -> bool {
        match kind {
            None => true,
            Some(TeamKind::Agent) => self.pane_is_agent_pane(sess),
            Some(TeamKind::Shell) => !self.pane_is_agent_pane(sess),
        }
    }

    /// Returns the live pane bound to `member` if it is running AND still matches `team_kind`.
    /// When an Agent inside an Agent Team pane exits back to a plain shell, this returns `None`
    /// so the member is shown as offline and cannot be `@`-mentioned.
    pub(crate) fn member_live_pane<'a>(
        &'a self,
        member: &TeamMember,
        team_kind: Option<TeamKind>,
    ) -> Option<&'a PaneRecord> {
        let mut matches: Vec<&PaneRecord> = self
            .snapshot
            .sessions
            .iter()
            .filter(|s| {
                s.status.is_live()
                    && self.pane_matches_team_kind(s, team_kind)
                    && if let Some(sid) = member.pane_id.as_deref().filter(|x| !x.is_empty()) {
                        s.id == sid
                    } else {
                        s.workspace_key() == member.workspace_id
                    }
            })
            .collect();
        matches.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
        matches.into_iter().next()
    }

    /// Agent activity within the member's own binding scope: its bound pane, or every pane of
    /// its Workspace when it is bound at Workspace level (stable IDs only).
    pub(crate) fn member_agent_activity(&self, member: &TeamMember) -> AgentActivity {
        let bound_pane = member.pane_id.as_deref().filter(|x| !x.is_empty());
        self.agent_activity_of(self.snapshot.sessions.iter().filter(|s| match bound_pane {
            Some(pid) => s.id == pid,
            None => s.workspace_key() == member.workspace_id,
        }))
    }

    /// Returns the running pane bound to `member` regardless of `team_kind`, used so clicking
    /// an offline member pill can still jump to the underlying terminal pane.
    pub(crate) fn member_jump_pane<'a>(&'a self, member: &TeamMember) -> Option<&'a PaneRecord> {
        self.member_live_pane(member, None)
    }

    pub(crate) fn effective_team_id(&self) -> Option<String> {
        if let Some(id) = self.active_team_id.as_ref()
            && self.snapshot.teams.iter().any(|t| &t.id == id)
        {
            return Some(id.clone());
        }
        self.snapshot.teams.first().map(|t| t.id.clone())
    }

    pub(crate) fn ensure_active_team_selected(&mut self, cx: &mut Context<Self>) {
        let next_id = self.effective_team_id();
        if self.active_team_id != next_id {
            self.active_team_id = next_id;
            self.team_add_member_picker_open = false;
        }
        if self.active_team_id.is_some() {
            self.refresh_active_team_messages(cx);
        } else {
            self.team_chat_history.switch_to(None);
            self.team_messages.clear();
        }
    }

    pub(crate) fn open_create_team_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.team_new_name_input.update(cx, |inp, cx| {
            inp.set_value("", window, cx);
            inp.focus(window, cx);
        });
        self.team_new_member_filter_input.update(cx, |inp, cx| {
            inp.set_value("", window, cx);
        });
        self.team_new_selected_sessions.clear();
        self.active_modal = Some(ActiveModal::CreateTeam);
        cx.notify();
    }

    pub(crate) fn open_add_team_member_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.team_new_member_filter_input.update(cx, |inp, cx| {
            inp.set_value("", window, cx);
            inp.focus(window, cx);
        });
        self.team_new_selected_sessions.clear();
        self.team_add_member_picker_open = false;
        self.active_modal = Some(ActiveModal::AddTeamMember);
        cx.notify();
    }

    pub(crate) fn confirm_add_team_members_from_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(team_id) = self.effective_team_id() else {
            return;
        };
        let Some(team) = self
            .snapshot
            .teams
            .iter()
            .find(|tm| tm.id == team_id)
            .cloned()
        else {
            return;
        };
        let selected_sessions: Vec<PaneRecord> = self
            .team_new_selected_sessions
            .iter()
            .filter_map(|sid| {
                self.snapshot
                    .sessions
                    .iter()
                    .find(|s| s.id == *sid)
                    .cloned()
            })
            .collect();
        if selected_sessions.is_empty() {
            return;
        }

        let mut existing_aliases: std::collections::BTreeSet<String> = team
            .members
            .iter()
            .map(|m| m.alias.to_ascii_lowercase())
            .collect();

        let mut to_add: Vec<(String, String, String, String)> =
            Vec::with_capacity(selected_sessions.len());
        for sess in selected_sessions {
            let ws_key = sess.workspace_key().to_string();
            let ws_name = self
                .snapshot
                .workspaces
                .iter()
                .find(|w| w.id == ws_key)
                .map(|w| w.name.as_str())
                .filter(|n| !n.trim().is_empty())
                .unwrap_or(&sess.workspace_name);
            let base = build_team_member_alias(ws_name, &ws_key);
            let alias = dedup_team_member_alias(&base, &mut existing_aliases);
            to_add.push((sess.server_id, ws_key, sess.id, alias));
        }

        self.team_new_member_filter_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        self.team_new_selected_sessions.clear();
        self.active_modal = None;
        cx.notify();

        for (srv_id, ws_id, sid, alias) in to_add {
            self.add_pane_to_active_team(srv_id, ws_id, sid, alias, cx);
        }
    }

    pub(crate) fn create_team_selected_kind(&self) -> Option<TeamKind> {
        self.team_new_selected_sessions.iter().find_map(|sid| {
            self.snapshot
                .sessions
                .iter()
                .find(|s| s.id == *sid)
                .map(|s| {
                    if self.pane_is_agent_pane(s) {
                        TeamKind::Agent
                    } else {
                        TeamKind::Shell
                    }
                })
        })
    }

    pub(crate) fn toggle_create_team_pane(&mut self, pane_id: String, cx: &mut Context<Self>) {
        if let Some(pos) = self
            .team_new_selected_sessions
            .iter()
            .position(|id| id == &pane_id)
        {
            self.team_new_selected_sessions.remove(pos);
            cx.notify();
            return;
        }
        let Some(sess) = self.snapshot.sessions.iter().find(|s| s.id == pane_id) else {
            return;
        };
        let active_team_kind = if self.active_modal == Some(ActiveModal::AddTeamMember) {
            self.effective_team_id()
                .and_then(|id| self.snapshot.teams.iter().find(|tm| tm.id == id))
                .and_then(|tm| tm.kind)
        } else {
            None
        };
        let locked = active_team_kind.or_else(|| self.create_team_selected_kind());
        if let Some(kind) = locked {
            let sess_kind = if self.pane_is_agent_pane(sess) {
                TeamKind::Agent
            } else {
                TeamKind::Shell
            };
            if sess_kind != kind {
                return;
            }
        }
        self.team_new_selected_sessions.push(pane_id);
        cx.notify();
    }

    pub(crate) fn open_team_chat(&mut self, team_id: String, cx: &mut Context<Self>) {
        self.active_team_id = Some(team_id);
        self.set_active_view(ActiveView::TeamChat, cx);
        self.team_add_member_picker_open = false;
        self.team_context_menu = None;
        self.refresh_active_team_messages(cx);
        self.scroll_team_chat_to_bottom();
        cx.notify();
    }

    pub(crate) fn scroll_team_chat_to_bottom(&self) {
        self.team_chat_scroll_handle
            .set_offset(point(px(0.0), px(-10_000_000.0)));
    }

    pub(crate) fn refresh_active_team_messages(&mut self, cx: &mut Context<Self>) {
        let Some(team_id) = self.effective_team_id() else {
            self.team_chat_history.switch_to(None);
            self.team_messages.clear();
            return;
        };
        if self.active_team_id.as_deref() != Some(team_id.as_str()) {
            self.active_team_id = Some(team_id.clone());
        }
        if self.team_chat_history.switch_to(Some(&team_id)) {
            self.team_messages.clear();
        }
        let generation = self.team_chat_history.generation;
        let client = self.client.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let req_team = team_id.clone();
            let res = runtime
                .spawn(async move {
                    client
                        .list_team_messages(req_team, Some(TEAM_CHAT_PAGE_SIZE), None)
                        .await
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !this.team_chat_history.accepts(&team_id, generation) {
                    return;
                }
                match res {
                    Ok(Ok(msgs)) => {
                        this.upsert_dispatches_from(&msgs);
                        let handle = &this.team_chat_scroll_handle;
                        let was_near_bottom = team_chat_near_bottom(
                            handle.offset().y.into(),
                            handle.max_offset().y.into(),
                        );
                        let first_page = !this.team_chat_history.initial_loaded;
                        let page_len = msgs.len();
                        let (new_tail, replaced) = merge_latest_team_messages(
                            &mut this.team_messages,
                            msgs,
                            TEAM_CHAT_PAGE_SIZE,
                        );
                        this.team_chat_history
                            .latest_page_applied(first_page, replaced, page_len);
                        this.ensure_dispatch_anim_loop(cx);
                        if first_page || replaced || (new_tail && was_near_bottom) {
                            this.scroll_team_chat_to_bottom();
                        }
                    }
                    // A hidden Team Chat stays silent; the next refresh retries.
                    Ok(Err(_)) | Err(_) if this.active_view != ActiveView::TeamChat => {
                        return;
                    }
                    Ok(Err(err)) => {
                        this.banner_message = Some(format!("Team messages error: {err}"));
                    }
                    Err(err) => {
                        this.banner_message = Some(format!("Team messages task failed: {err}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn upsert_dispatches_from(&mut self, msgs: &[TeamMessage]) {
        for d in msgs.iter().flat_map(|m| &m.dispatches) {
            if let Some(slot) = self.dispatches.iter_mut().find(|x| x.id == d.id) {
                *slot = d.clone();
            } else {
                self.dispatches.push(d.clone());
            }
        }
    }

    /// Fetches the page before the oldest loaded message on the background runtime,
    /// prepends it, and keeps the message the reader was looking at in place.
    pub(crate) fn load_older_team_messages(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_view != ActiveView::TeamChat {
            return;
        }
        let Some(team_id) = self.team_chat_history.team_id.clone() else {
            return;
        };
        let scroll_top = -f32::from(self.team_chat_scroll_handle.offset().y);
        if !self
            .team_chat_history
            .should_prefetch_older(scroll_top, std::time::Instant::now())
        {
            return;
        }
        let Some((before_ms, limit)) = team_chat_older_request(&self.team_messages) else {
            return;
        };
        self.team_chat_history.loading_older = true;
        let generation = self.team_chat_history.generation;
        let epoch = self.team_chat_history.older_epoch;
        let client = self.client.clone();
        let runtime = self.runtime.clone();
        cx.spawn_in(window, async move |this, cx| {
            let req_team = team_id.clone();
            let res = runtime
                .spawn(async move {
                    client
                        .list_team_messages(req_team, Some(limit), Some(before_ms))
                        .await
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !this
                    .team_chat_history
                    .accepts_older(&team_id, generation, epoch)
                {
                    return;
                }
                let older = match res {
                    Ok(Ok(_)) if this.active_view != ActiveView::TeamChat => {
                        this.team_chat_history.older_page_discarded();
                        return;
                    }
                    Ok(Ok(older)) => older,
                    Ok(Err(err)) => {
                        let err = format!("Team messages error: {err}");
                        this.older_team_page_failed(err, team_id, generation, epoch, window, cx);
                        return;
                    }
                    Err(err) => {
                        let err = format!("Team messages task failed: {err}");
                        this.older_team_page_failed(err, team_id, generation, epoch, window, cx);
                        return;
                    }
                };
                this.upsert_dispatches_from(&older);
                let (anchor_ix, anchor_delta) = this.team_chat_scroll_handle.logical_scroll_top();
                let anchor_id =
                    team_chat_rendered_anchor(&this.team_chat_rendered_ids.borrow(), anchor_ix);
                let (added, has_more) =
                    prepend_older_team_messages(&mut this.team_messages, older, limit);
                this.team_chat_history.older_page_loaded(has_more);
                if added > 0 {
                    if let Some(anchor_id) = anchor_id {
                        this.keep_team_chat_anchor(anchor_id, anchor_delta, window, cx);
                    }
                    this.ensure_dispatch_anim_loop(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Backs off after a failed older page and wakes the view once the backoff expires,
    /// so an idle reader parked at the top is not stuck until the next scroll. Replacing
    /// the task drops any earlier wake-up, so at most one timer is armed.
    fn older_team_page_failed(
        &mut self,
        err: String,
        team_id: String,
        generation: u64,
        epoch: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let delay = self
            .team_chat_history
            .older_page_failed(std::time::Instant::now());
        let visible = self.active_view == ActiveView::TeamChat;
        if visible {
            self.banner_message = Some(err);
        }
        self.team_chat_older_retry_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update_in(cx, |this, window, cx| {
                let scroll_top = -f32::from(this.team_chat_scroll_handle.offset().y);
                if this.team_chat_history.older_retry_due(
                    this.active_view == ActiveView::TeamChat,
                    &team_id,
                    generation,
                    epoch,
                    scroll_top,
                    std::time::Instant::now(),
                ) {
                    this.load_older_team_messages(window, cx);
                }
            });
        }));
        if visible {
            cx.notify();
        }
    }

    /// Re-pins the stream so the message `anchor_id` sits `delta` px from the viewport
    /// top after older messages were prepended: the next frame's prepaint scrolls it to
    /// the top using its fresh layout, then the sub-item remainder is restored on a later
    /// frame. The anchor is located by stable id, never by `old index + added`.
    fn keep_team_chat_anchor(
        &self,
        anchor_id: String,
        delta: Pixels,
        window: &mut Window,
        cx: &Context<Self>,
    ) {
        let Some(ix) = team_chat_anchor_index(&self.team_messages, &anchor_id) else {
            return;
        };
        let handle = self.team_chat_scroll_handle.clone();
        handle.scroll_to_top_of_item(ix);
        restore_team_chat_anchor_delta(cx.weak_entity(), handle, anchor_id, ix, delta, 0, window);
    }

    pub(crate) fn send_team_chat_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(team_id) = self.effective_team_id() else {
            return;
        };
        self.active_team_id = Some(team_id.clone());
        let body = self.team_chat_input.read(cx).value().to_string();
        let trimmed = body.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        self.team_chat_error = None;
        self.team_chat_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));

        let client = self.client.clone();
        let runtime = self.runtime.clone();
        let restore_body = body.clone();
        cx.spawn_in(window, async move |this, cx| {
            let res = runtime
                .spawn(async move {
                    client
                        .send_team_message(team_id, trimmed, Vec::new(), None, None, 0)
                        .await
                })
                .await;
            match res {
                Ok(Ok(msg)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.team_chat_error = None;
                        if this.team_chat_history.team_id.as_deref() == Some(msg.team_id.as_str())
                            && !this.team_messages.iter().any(|m| m.id == msg.id)
                        {
                            this.team_messages.push(msg);
                        }
                        this.scroll_team_chat_to_bottom();
                        this.refresh_active_team_messages(cx);
                        cx.notify();
                    });
                }
                Ok(Err(err)) => {
                    let _ = this.update_in(cx, |this, window, cx| {
                        if this.team_chat_input.read(cx).value().trim().is_empty() {
                            let end = restore_body.len();
                            this.team_chat_input.update(cx, |inp, cx| {
                                inp.set_value(restore_body.clone(), window, cx);
                                inp.set_selections(vec![(end..end, false)], cx);
                                inp.focus(window, cx);
                            });
                        }
                        this.team_chat_error = Some(team_chat_send_error(&err, this.locale));
                        cx.notify();
                    });
                }
                Err(err) => {
                    let _ = this.update_in(cx, |this, window, cx| {
                        if this.team_chat_input.read(cx).value().trim().is_empty() {
                            let end = restore_body.len();
                            this.team_chat_input.update(cx, |inp, cx| {
                                inp.set_value(restore_body.clone(), window, cx);
                                inp.set_selections(vec![(end..end, false)], cx);
                                inp.focus(window, cx);
                            });
                        }
                        this.team_chat_error = Some(format!("Send team message failed: {err}"));
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    pub(crate) fn insert_team_mention(
        &mut self,
        token: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cur = self.team_chat_input.read(cx).value().to_string();
        let next = if active_at_mention_prefix(&cur).is_some() {
            // Replace the trailing partial `@...` token cleanly
            let cut = cur
                .rfind(|c: char| c.is_whitespace())
                .map(|i| i + 1)
                .unwrap_or(0);
            format!("{}{token} ", &cur[..cut])
        } else if cur.is_empty() || cur.ends_with(' ') {
            format!("{cur}{token} ")
        } else {
            format!("{cur} {token} ")
        };
        let end = next.len();
        self.team_ac_dismissed = false;
        self.team_ac_selected = 0;
        self.team_chat_input.update(cx, |inp, cx| {
            inp.set_value(next, window, cx);
            inp.set_selections(vec![(end..end, false)], cx);
            inp.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn active_team_known_mentions(&self) -> Vec<String> {
        let Some(team) = self
            .effective_team_id()
            .and_then(|id| self.snapshot.teams.iter().find(|tm| tm.id == id))
        else {
            return vec!["@all".to_string()];
        };
        let mut tokens = vec!["@all".to_string()];
        for m in &team.members {
            let alias = if !m.alias.is_empty() {
                m.alias.as_str()
            } else {
                m.workspace_id.as_str()
            };
            tokens.push(format!("@{alias}"));
            if let Some(ws) = self
                .snapshot
                .workspaces
                .iter()
                .find(|w| w.id == m.workspace_id)
            {
                tokens.push(format!("@w{}", ws.workspace_num));
            }
        }
        tokens
    }

    pub(crate) fn try_atomic_mention_backspace(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let (focused, sel, text) = {
            let inp = self.team_chat_input.read(cx);
            (
                inp.focus_handle(cx).is_focused(window),
                inp.selected_range(),
                inp.value().to_string(),
            )
        };
        if !focused || sel.start != sel.end {
            return false;
        }
        let known = self.active_team_known_mentions();
        let Some(del_range) = atomic_mention_backspace_range(&text, sel.start, &known) else {
            return false;
        };
        self.team_ac_dismissed = false;
        self.team_ac_selected = 0;
        self.team_chat_input.update(cx, |inp, cx| {
            inp.set_selections(vec![(del_range, false)], cx);
            inp.replace("", window, cx);
        });
        cx.notify();
        true
    }

    pub(crate) fn active_team_mention_suggestions(
        &self,
        cx: &Context<Self>,
    ) -> Vec<(String, String, bool)> {
        if self.team_ac_dismissed {
            return Vec::new();
        }
        let Some(team) = self
            .effective_team_id()
            .and_then(|id| self.snapshot.teams.iter().find(|tm| tm.id == id))
        else {
            return Vec::new();
        };
        let current_input = self.team_chat_input.read(cx).value().to_string();
        let Some(prefix) = active_at_mention_prefix(&current_input) else {
            return Vec::new();
        };
        let loc = self.locale;
        let needle = prefix.to_ascii_lowercase();
        let mut suggestions: Vec<(String, String, bool)> = Vec::new();
        if "all".starts_with(&needle) {
            suggestions.push((
                "@all".to_string(),
                t(loc, TextKey::TeamAllLiveWorkspaces).to_string(),
                true,
            ));
        }
        for m in &team.members {
            let live_pane = self.member_live_pane(m, team.kind);
            let is_live = live_pane.is_some();
            let alias = if !m.alias.is_empty() {
                m.alias.clone()
            } else {
                m.workspace_id.clone()
            };
            let srv_label = self.team_server_label(&m.server_id);
            let ws_opt = self
                .snapshot
                .workspaces
                .iter()
                .find(|w| w.id == m.workspace_id);
            let addr = match (ws_opt, live_pane) {
                (Some(ws), Some(pane)) if m.pane_id.is_some() => {
                    if pane.pane_num > 1 {
                        format!(
                            "{srv_label}/w{}/t{}/p{}",
                            ws.workspace_num, pane.tab_num, pane.pane_num
                        )
                    } else {
                        format!("{srv_label}/w{}/t{}", ws.workspace_num, pane.tab_num)
                    }
                }
                (Some(ws), _) => format!("{srv_label}/w{}", ws.workspace_num),
                (None, _) => srv_label.clone(),
            };
            let ws_name_lower = ws_opt
                .map(|w| w.name.to_ascii_lowercase())
                .unwrap_or_default();
            if needle.is_empty()
                || alias.to_ascii_lowercase().contains(&needle)
                || addr.to_ascii_lowercase().contains(&needle)
                || ws_name_lower.contains(&needle)
            {
                suggestions.push((format!("@{alias}"), addr, is_live));
            }
        }
        // Rank live suggestions before offline ones while preserving stable order.
        suggestions.sort_by_key(|(_, _, live)| if *live { 0 } else { 1 });
        suggestions.truncate(8);
        suggestions
    }

    pub(crate) fn step_team_mention_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let suggestions = self.active_team_mention_suggestions(cx);
        let live_indices: Vec<usize> = suggestions
            .iter()
            .enumerate()
            .filter_map(|(i, (_, _, live))| live.then_some(i))
            .collect();
        if live_indices.is_empty() {
            return;
        }
        let cur_pos = live_indices
            .iter()
            .position(|&i| i == self.team_ac_selected)
            .unwrap_or(0) as isize;
        let len = live_indices.len() as isize;
        let next_pos = (cur_pos + delta).rem_euclid(len) as usize;
        self.team_ac_selected = live_indices[next_pos];
        cx.notify();
    }

    pub(crate) fn accept_selected_team_mention(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let suggestions = self.active_team_mention_suggestions(cx);
        let chosen = suggestions
            .get(self.team_ac_selected)
            .filter(|(_, _, live)| *live)
            .or_else(|| suggestions.iter().find(|(_, _, live)| *live));
        let Some((tok, _, _)) = chosen else {
            return false;
        };
        let tok = tok.clone();
        self.insert_team_mention(&tok, window, cx);
        true
    }

    pub(crate) fn create_team_from_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.team_new_name_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            return;
        }

        // Build initial pane-bound members from the selected sessions, disambiguating
        // duplicate workspace aliases with `/t{tab}` or `/t{tab}/p{pane}`.
        let selected_sessions: Vec<PaneRecord> = self
            .team_new_selected_sessions
            .iter()
            .filter_map(|sid| {
                self.snapshot
                    .sessions
                    .iter()
                    .find(|s| s.id == *sid)
                    .cloned()
            })
            .collect();
        if selected_sessions.len() < 2 {
            return;
        }
        let mut used_aliases: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        let mut initial_members: Vec<TeamMember> = Vec::with_capacity(selected_sessions.len());
        for sess in selected_sessions {
            let ws_key = sess.workspace_key().to_string();
            let ws_name = self
                .snapshot
                .workspaces
                .iter()
                .find(|w| w.id == ws_key)
                .map(|w| w.name.as_str())
                .filter(|n| !n.trim().is_empty())
                .unwrap_or(&sess.workspace_name);
            let base = build_team_member_alias(ws_name, &ws_key);
            let alias = dedup_team_member_alias(&base, &mut used_aliases);
            initial_members.push(TeamMember {
                id: String::new(),
                server_id: sess.server_id.clone(),
                workspace_id: ws_key,
                pane_id: Some(sess.id.clone()),
                alias,
                role_label: String::new(),
                local_dirty: false,
                extra: Default::default(),
            });
        }
        let has_initial_members = !initial_members.is_empty();

        self.team_new_name_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        self.team_new_member_filter_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        self.team_new_selected_sessions.clear();
        self.active_modal = None;

        let client = self.client.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let res = runtime
                .spawn(async move {
                    client
                        .create_team(name, String::new(), initial_members)
                        .await
                })
                .await;
            match res {
                Ok(Ok(team)) => {
                    let _ = this.update(cx, |this, cx| {
                        let id = team.id.clone();
                        this.snapshot.teams.push(team);
                        this.open_team_chat(id, cx);
                        this.team_add_member_picker_open = !has_initial_members;
                        this.refresh_async(cx);
                    });
                }
                Ok(Err(err)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.banner_message = Some(format!("Create team failed: {err}"));
                        cx.notify();
                    });
                }
                Err(err) => {
                    let _ = this.update(cx, |this, cx| {
                        this.banner_message = Some(format!("Create team failed: {err}"));
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    pub(crate) fn add_pane_to_active_team(
        &mut self,
        server_id: String,
        workspace_id: String,
        pane_id: String,
        alias: String,
        cx: &mut Context<Self>,
    ) {
        let Some(team_id) = self.effective_team_id() else {
            return;
        };
        self.active_team_id = Some(team_id.clone());
        let member = TeamMember {
            id: new_id("tm"),
            server_id,
            workspace_id,
            pane_id: Some(pane_id),
            alias,
            role_label: String::new(),
            ..Default::default()
        };
        let client = self.client.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let res = runtime
                .spawn(async move { client.add_team_member(team_id, member).await })
                .await;
            match res {
                Ok(Ok(updated)) => {
                    let _ = this.update(cx, |this, cx| {
                        if let Some(slot) =
                            this.snapshot.teams.iter_mut().find(|t| t.id == updated.id)
                        {
                            *slot = updated;
                        }
                        this.refresh_async(cx);
                        cx.notify();
                    });
                }
                Ok(Err(err)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.banner_message = Some(format!("Add pane failed: {err}"));
                        cx.notify();
                    });
                }
                Err(err) => {
                    let _ = this.update(cx, |this, cx| {
                        this.banner_message = Some(format!("Add pane failed: {err}"));
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    pub(crate) fn remove_member_from_active_team(
        &mut self,
        workspace_id: String,
        pane_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(team_id) = self.effective_team_id() else {
            return;
        };
        self.active_team_id = Some(team_id.clone());
        let client = self.client.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let res = runtime
                .spawn(async move {
                    client
                        .remove_team_member_pane(team_id, workspace_id, pane_id)
                        .await
                })
                .await;
            match res {
                Ok(Ok(updated)) => {
                    let _ = this.update(cx, |this, cx| {
                        if let Some(slot) =
                            this.snapshot.teams.iter_mut().find(|t| t.id == updated.id)
                        {
                            *slot = updated;
                        }
                        this.refresh_async(cx);
                        cx.notify();
                    });
                }
                Ok(Err(err)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.banner_message = Some(format!("Remove workspace failed: {err}"));
                        cx.notify();
                    });
                }
                Err(err) => {
                    let _ = this.update(cx, |this, cx| {
                        this.banner_message = Some(format!("Remove workspace failed: {err}"));
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    pub(crate) fn delete_team_by_id(&mut self, team_id: String, cx: &mut Context<Self>) {
        let was_active = self.effective_team_id().as_deref() == Some(team_id.as_str());
        self.snapshot.teams.retain(|t| t.id != team_id);
        if was_active {
            self.active_team_id = self.snapshot.teams.first().map(|t| t.id.clone());
            self.team_chat_history.switch_to(None);
            self.team_messages.clear();
            self.team_add_member_picker_open = false;
        }
        self.team_context_menu = None;
        cx.notify();

        let client = self.client.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let res = runtime
                .spawn(async move { client.delete_team(team_id).await })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Ok(Err(err)) = res {
                    this.banner_message = Some(format!("Delete team failed: {err}"));
                }
                this.refresh_async(cx);
                this.refresh_active_team_messages(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn toggle_team_chain_approval(
        &mut self,
        team_id: String,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(t) = self.snapshot.teams.iter_mut().find(|t| t.id == team_id) {
            t.require_chain_approval = enabled;
        }
        cx.notify();
        let client = self.client.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let res = runtime
                .spawn(async move {
                    client
                        .update_team(team_id, None, None, None, Some(enabled))
                        .await
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Ok(Err(err)) = res {
                    this.banner_message = Some(format!("Update team policy failed: {err}"));
                }
                this.refresh_async(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn cancel_team_dispatch_action(
        &mut self,
        dispatch_id: String,
        interrupt_and_send: bool,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let res = runtime
                .spawn(async move {
                    client
                        .cancel_dispatch(dispatch_id, interrupt_and_send)
                        .await
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Ok(Err(err)) = res {
                    this.banner_message = Some(format!("Cancel dispatch failed: {err}"));
                }
                this.refresh_active_team_messages(cx);
            });
        })
        .detach();
    }

    pub(crate) fn jump_to_pane(&mut self, pane_id: String, cx: &mut Context<Self>) {
        if let Some(sess) = self
            .snapshot
            .sessions
            .iter()
            .find(|s| s.id == pane_id)
            .cloned()
        {
            self.selected_pane_id = Some(sess.id);
            self.set_active_view(ActiveView::Sessions, cx);
            self.reconcile_terminal_search();
            self.refresh_workspace_inspector(cx);
            cx.notify();
        }
    }

    /// Reloads the recent Dispatch list, then re-reads by id (off the UI thread) the launch
    /// Dispatches of live delegated children that fell off its cap, so long-lived children keep
    /// their terminal status after a restart or resync (`docs/design/DELEGATION.md` §7).
    /// On-demand Dispatch list load `generation` (see `app::on_demand`): a reply for a view that
    /// was hidden or superseded meanwhile is dropped.
    pub(crate) fn refresh_dispatches_async(&mut self, generation: u64, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let list_client = client.clone();
            let res = runtime
                .spawn(async move { list_client.list_dispatches(None, None).await })
                .await;
            let list = match res {
                Ok(Ok(list)) => Some(list),
                _ => None,
            };
            let Ok((missing, baseline)) = this.update(cx, |this, cx| {
                if !this.dispatch_load_current(generation) {
                    return (Vec::new(), Vec::new());
                }
                let Some(list) = list else {
                    this.land_dispatch_load(generation, false, cx);
                    return (Vec::new(), Vec::new());
                };
                let live = crate::views::delegation::live_launch_dispatch_ids(
                    this.snapshot.sessions.iter(),
                );
                let missing = crate::views::delegation::apply_recent_dispatches(
                    &mut this.dispatches,
                    list,
                    &live,
                );
                let baseline =
                    crate::views::delegation::launch_backfill_baseline(&this.dispatches, &missing);
                this.ensure_dispatch_anim_loop(cx);
                this.land_dispatch_load(generation, true, cx);
                cx.notify();
                (missing, baseline)
            }) else {
                return;
            };
            if missing.is_empty() {
                return;
            }
            let res = runtime
                .spawn(async move { client.get_dispatches(missing).await })
                .await;
            if let Ok(Ok(found)) = res {
                let _ = this.update(cx, |this, cx| {
                    // Hidden, reopened or reloaded meanwhile: a newer load owns the rows.
                    if !this.dispatch_load_current(generation) {
                        return;
                    }
                    let live = crate::views::delegation::live_launch_dispatch_ids(
                        this.snapshot.sessions.iter(),
                    );
                    crate::views::delegation::backfill_launch_dispatches(
                        &mut this.dispatches,
                        found,
                        &baseline,
                        &live,
                    );
                    this.ensure_dispatch_anim_loop(cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(crate) fn apply_dispatch_update(&mut self, dispatch: Dispatch, cx: &mut Context<Self>) {
        let prev_status = self
            .dispatches
            .iter()
            .find(|d| d.id == dispatch.id)
            .map(|d| d.status);

        // Delivery fade-in flash (<= 300ms) on Sent/Undelivered -> Running.
        if dispatch.status == DispatchStatus::Running
            && matches!(
                prev_status,
                Some(DispatchStatus::Sent | DispatchStatus::Undelivered)
            )
        {
            self.dispatch_acked_flash
                .insert(dispatch.id.clone(), std::time::Instant::now());
        }

        // Reuse existing unread_completed highlight when a dispatch completes while its
        // caller/target pane is not in the foreground.
        if dispatch.status.is_terminal() && prev_status != Some(dispatch.status) {
            let active_pane = if self.active_view == ActiveView::Sessions {
                self.selected_pane_id.as_deref()
            } else {
                None
            };
            let caller_pid = match &dispatch.origin {
                tmate_domain::DispatchOrigin::Mcp { caller_pane_id } => {
                    Some(caller_pane_id.as_str())
                }
                _ => None,
            };
            for sess in &mut self.snapshot.sessions {
                let is_relevant =
                    sess.id == dispatch.resolved_pane_id || caller_pid == Some(sess.id.as_str());
                if is_relevant && active_pane != Some(sess.id.as_str()) {
                    sess.unread_completed = true;
                }
            }
        }

        // Update flat dispatch cache.
        if let Some(slot) = self.dispatches.iter_mut().find(|d| d.id == dispatch.id) {
            *slot = dispatch.clone();
        } else {
            self.dispatches.insert(0, dispatch.clone());
            if self.dispatches.len() > 200 {
                let keep = crate::views::delegation::live_launch_dispatch_ids(
                    self.snapshot.sessions.iter(),
                );
                crate::views::delegation::trim_dispatch_cache(&mut self.dispatches, 200, &keep);
            }
        }

        // Update matching message card in Team Chat if currently loaded.
        for msg in &mut self.team_messages {
            if let Some(slot) = msg.dispatches.iter_mut().find(|d| d.id == dispatch.id) {
                *slot = dispatch.clone();
            }
        }

        self.ensure_dispatch_anim_loop(cx);
    }

    pub(crate) fn has_running_dispatch_for_pane(&self, pane_id: &str) -> bool {
        let now_ms = chrono::Utc::now().timestamp_millis();
        self.dispatches
            .iter()
            .any(|d| d.resolved_pane_id == pane_id && dispatch_is_actively_animating(d, now_ms))
    }

    /// Calm breathing opacity (period 2.4s >= 2s) for a target pane currently executing a dispatch.
    pub(crate) fn pane_breathing_opacity(&self) -> f32 {
        if self.reduced_motion {
            return 0.65;
        }
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f32())
            .unwrap_or(0.0);
        let phase = (secs % 2.4) / 2.4 * std::f32::consts::TAU;
        let wave = 0.5 - 0.5 * phase.cos();
        0.28 + 0.57 * wave
    }

    /// Demand-driven animation ticker: runs ONLY while at least one dispatch is actively Running
    /// (quiet <= 10 minutes) or within the <= 300ms delivery fade-in window; exits immediately
    /// when idle (0 idle CPU, even if a zombie Running dispatch is left quiet > 10 minutes).
    pub(crate) fn ensure_dispatch_anim_loop(&mut self, cx: &mut Context<Self>) {
        if self.dispatch_anim_running {
            return;
        }
        let now_ms = chrono::Utc::now().timestamp_millis();
        let has_running = !self.reduced_motion
            && self
                .dispatches
                .iter()
                .any(|d| dispatch_is_actively_animating(d, now_ms));
        let has_flash = !self.dispatch_acked_flash.is_empty();
        if !has_running && !has_flash {
            return;
        }
        self.dispatch_anim_running = true;
        cx.spawn(async move |this, cx| {
            loop {
                let sleep_ms = this
                    .update(cx, |this, cx| {
                        let now = std::time::Instant::now();
                        let now_ms = chrono::Utc::now().timestamp_millis();
                        this.dispatch_acked_flash.retain(|_, ts| {
                            now.saturating_duration_since(*ts)
                                < std::time::Duration::from_millis(320)
                        });
                        let flash_active = !this.dispatch_acked_flash.is_empty();
                        let running_active = !this.reduced_motion
                            && this
                                .dispatches
                                .iter()
                                .any(|d| dispatch_is_actively_animating(d, now_ms));
                        if !flash_active && !running_active {
                            this.dispatch_anim_running = false;
                            cx.notify();
                            return None;
                        }
                        cx.notify();
                        Some(if flash_active { 30u64 } else { 80u64 })
                    })
                    .ok()
                    .flatten();
                let Some(ms) = sleep_ms else {
                    break;
                };
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(ms))
                    .await;
            }
        })
        .detach();
    }

    pub(crate) fn render_create_team_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let name_non_empty = !self.team_new_name_input.read(cx).value().trim().is_empty();
        let filter_query = self
            .team_new_member_filter_input
            .read(cx)
            .value()
            .trim()
            .to_ascii_lowercase();
        let locked_kind = self.create_team_selected_kind();

        // Collect all live candidate panes, compute disambiguated aliases, and filter by
        // locked TeamKind + search query.
        struct CreatePaneCand {
            pane_id: String,
            alias: String,
            server_label: String,
            workspace_name: String,
            tab_label: String,
            is_agent: bool,
            agent_label: Option<String>,
            selected: bool,
        }

        let live_sessions: Vec<&PaneRecord> = self
            .snapshot
            .sessions
            .iter()
            .filter(|s| s.status.is_live())
            .collect();
        let mut used_aliases: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        let mut all_cands: Vec<CreatePaneCand> = Vec::new();
        for sess in live_sessions {
            let ws_key = sess.workspace_key().to_string();
            let ws_name = self
                .snapshot
                .workspaces
                .iter()
                .find(|w| w.id == ws_key)
                .map(|w| w.name.as_str())
                .filter(|n| !n.trim().is_empty())
                .unwrap_or(&sess.workspace_name);
            let base = build_team_member_alias(ws_name, &ws_key);
            let alias = dedup_team_member_alias(&base, &mut used_aliases);
            let tab_num = sess.tab_num.max(1);
            let pane_num = sess.pane_num.max(1);
            let tab_label = if pane_num > 1 {
                format!("t{tab_num}/p{pane_num}")
            } else {
                format!("t{tab_num}")
            };
            let is_agent = self.pane_is_agent_pane(sess);
            let agent_label = self
                .pane_detected_agent(sess)
                .or_else(|| sess.detected_agent.clone());
            let selected = self
                .team_new_selected_sessions
                .iter()
                .any(|id| id == &sess.id);
            let server_label = self.team_server_label(&sess.server_id);
            all_cands.push(CreatePaneCand {
                pane_id: sess.id.clone(),
                alias,
                server_label,
                workspace_name: sess.workspace_name.clone(),
                tab_label,
                is_agent,
                agent_label,
                selected,
            });
        }

        // Order: Agent panes first when unlocked, then by alias.
        all_cands.sort_by(|a, b| {
            b.is_agent.cmp(&a.is_agent).then_with(|| {
                a.alias
                    .to_ascii_lowercase()
                    .cmp(&b.alias.to_ascii_lowercase())
            })
        });

        let selected_cands: Vec<&CreatePaneCand> = self
            .team_new_selected_sessions
            .iter()
            .filter_map(|sid| all_cands.iter().find(|c| c.pane_id == *sid))
            .collect();

        let visible_cands: Vec<&CreatePaneCand> = all_cands
            .iter()
            .filter(|c| {
                if let Some(kind) = locked_kind {
                    let c_kind = if c.is_agent {
                        TeamKind::Agent
                    } else {
                        TeamKind::Shell
                    };
                    if c_kind != kind {
                        return false;
                    }
                }
                if filter_query.is_empty() {
                    return true;
                }
                c.alias.to_ascii_lowercase().contains(&filter_query)
                    || c.server_label.to_ascii_lowercase().contains(&filter_query)
                    || c.workspace_name
                        .to_ascii_lowercase()
                        .contains(&filter_query)
                    || c.tab_label.to_ascii_lowercase().contains(&filter_query)
                    || c.agent_label
                        .as_deref()
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .contains(&filter_query)
            })
            .collect();

        // Header kind badge when locked by first pick
        let locked_badge = locked_kind.map(|kind| {
            let (icon, label, is_agent) = match kind {
                TeamKind::Agent => (
                    Icon::new(IconName::Bot).size(px(12.0)),
                    t(loc, TextKey::TeamKindAgent),
                    true,
                ),
                TeamKind::Shell => (
                    Icon::new(gpui_kit::assets::IconName::Terminal).size(px(12.0)),
                    t(loc, TextKey::TeamKindShell),
                    false,
                ),
            };
            h_flex()
                .items_center()
                .gap_1()
                .px_2()
                .py_0p5()
                .rounded_full()
                .border_1()
                .border_color(if is_agent {
                    cx.theme().primary.opacity(0.6)
                } else {
                    cx.theme().border
                })
                .bg(if is_agent {
                    cx.theme().primary.opacity(0.12)
                } else {
                    cx.theme().secondary
                })
                .text_xs()
                .font_medium()
                .text_color(if is_agent {
                    cx.theme().primary
                } else {
                    cx.theme().muted_foreground
                })
                .child(icon)
                .child(label)
        });

        // Removable selected-member chips strip (IM-style)
        let selected_strip = if !selected_cands.is_empty() {
            let mut row = h_flex().flex_wrap().items_center().gap_1p5();
            for cand in &selected_cands {
                let sid = cand.pane_id.clone();
                let icon = if cand.is_agent {
                    agent_icon(cand.agent_label.as_deref())
                        .size(px(11.0))
                        .text_color(cx.theme().foreground)
                } else {
                    Icon::new(gpui_kit::assets::IconName::Terminal)
                        .size(px(11.0))
                        .text_color(cx.theme().muted_foreground)
                };
                row = row.child(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .h(px(24.0))
                        .pl_2()
                        .pr_1()
                        .rounded_full()
                        .bg(if cand.is_agent {
                            cx.theme().primary.opacity(0.14)
                        } else {
                            cx.theme().secondary
                        })
                        .border_1()
                        .border_color(if cand.is_agent {
                            cx.theme().primary.opacity(0.45)
                        } else {
                            cx.theme().border
                        })
                        .child(icon)
                        .child(
                            div()
                                .text_xs()
                                .font_medium()
                                .child(format!("@{}", cand.alias)),
                        )
                        .child(
                            div()
                                .id(gpui::SharedString::from(format!(
                                    "create-team-sel-rm-{}",
                                    cand.pane_id
                                )))
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(px(16.0))
                                .rounded_full()
                                .text_color(cx.theme().muted_foreground)
                                .hover(|el| {
                                    el.bg(cx.theme().secondary)
                                        .text_color(cx.theme().foreground)
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_create_team_pane(sid.clone(), cx);
                                }))
                                .child(Icon::new(IconName::Close).size(px(10.0))),
                        ),
                );
            }
            Some(row)
        } else {
            None
        };

        // Scrollable candidate pane list wrapped in a clipped border box so rows never overlap footer
        let mut cand_list = v_flex()
            .size_full()
            .p_1()
            .pr_3()
            .gap_0p5()
            .overflow_y_scrollbar();

        if visible_cands.is_empty() {
            cand_list = cand_list.child(
                div()
                    .px_3()
                    .py_6()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::TeamNoMoreWorkspaces)),
            );
        } else {
            for (idx, cand) in visible_cands.into_iter().enumerate() {
                let sid = cand.pane_id.clone();
                let is_sel = cand.selected;
                let is_agent = cand.is_agent;
                let role_icon = if is_agent {
                    agent_icon(cand.agent_label.as_deref())
                        .size(px(14.0))
                        .text_color(if is_sel {
                            cx.theme().foreground
                        } else {
                            cx.theme().muted_foreground
                        })
                } else {
                    Icon::new(gpui_kit::assets::IconName::Terminal)
                        .size(px(14.0))
                        .text_color(cx.theme().muted_foreground)
                };
                let kind_tag = cand
                    .agent_label
                    .clone()
                    .unwrap_or_else(|| "Shell".to_string());

                cand_list = cand_list.child(
                    h_flex()
                        .id(gpui::SharedString::from(format!(
                            "create-team-cand-row-{idx}"
                        )))
                        .h(px(36.0))
                        .px_2p5()
                        .rounded_md()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .when(is_sel, |el| {
                            el.bg(if is_agent {
                                cx.theme().primary.opacity(0.12)
                            } else {
                                cx.theme().secondary
                            })
                        })
                        .hover(|el| el.bg(cx.theme().secondary))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_create_team_pane(sid.clone(), cx);
                        }))
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .items_center()
                                .gap_2()
                                .overflow_hidden()
                                // Checkbox indicator
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .size(px(15.0))
                                        .flex_shrink_0()
                                        .rounded(px(4.0))
                                        .border_1()
                                        .border_color(if is_sel {
                                            cx.theme().primary
                                        } else {
                                            cx.theme().border
                                        })
                                        .when(is_sel, |el| {
                                            el.bg(cx.theme().primary).child(
                                                Icon::new(IconName::Check)
                                                    .size(px(11.0))
                                                    .text_color(cx.theme().primary_foreground),
                                            )
                                        }),
                                )
                                .child(role_icon)
                                .child(
                                    div()
                                        .text_xs()
                                        .font_medium()
                                        .truncate()
                                        .child(format!("@{}", cand.alias)),
                                ),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1p5()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(4.0))
                                        .text_xs()
                                        .bg(if is_agent {
                                            cx.theme().primary.opacity(0.14)
                                        } else {
                                            cx.theme().secondary
                                        })
                                        .text_color(if is_agent {
                                            cx.theme().primary
                                        } else {
                                            cx.theme().muted_foreground
                                        })
                                        .child(kind_tag),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(cand.tab_label.clone()),
                                ),
                        ),
                );
            }
        }

        let can_create = name_non_empty && selected_cands.len() >= 2;
        let confirm_label = if selected_cands.len() >= 2 {
            format!(
                "{} ({})",
                t(loc, TextKey::ActionCreate),
                selected_cands.len()
            )
        } else {
            t(loc, TextKey::ActionCreate).to_string()
        };
        let member_hint = if selected_cands.len() < 2 {
            format!(
                "{} ({}/2)",
                t(loc, TextKey::TeamKindHintAny),
                selected_cands.len()
            )
        } else {
            format!("{} {}", selected_cands.len(), t(loc, TextKey::TeamMembers))
        };

        let cand_list_box = div()
            .h(px(216.0))
            .overflow_hidden()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background)
            .child(cand_list);

        v_flex()
            // Header bar: title + locked kind badge + close button
            .child(
                h_flex()
                    .px_5()
                    .py_3()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .child(t(loc, TextKey::NewTeam)),
                            )
                            .children(locked_badge),
                    )
                    .child(
                        Button::new("close-create-team-modal")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_modal = None;
                                cx.notify();
                            })),
                    ),
            )
            // Body with generous horizontal & vertical breathing room
            .child(
                v_flex()
                    .px_5()
                    .py_4()
                    .gap_4()
                    // Team name input
                    .child(Input::new(&self.team_new_name_input).small())
                    // Member picker section
                    .child(
                        v_flex()
                            .gap_2p5()
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(cx.theme().foreground)
                                            .child(t(loc, TextKey::TeamSelectMembersLabel)),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(member_hint),
                                    ),
                            )
                            .child(Input::new(&self.team_new_member_filter_input).small())
                            .children(selected_strip)
                            .child(cand_list_box),
                    ),
            )
            // Footer bar with top border & comfortable bottom padding
            .child(
                h_flex()
                    .px_5()
                    .py_3p5()
                    .justify_end()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        Button::new("confirm-create-team")
                            .primary()
                            .small()
                            .min_w(px(100.0))
                            .disabled(!can_create)
                            .label(confirm_label)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.create_team_from_modal(window, cx);
                            })),
                    ),
            )
    }

    pub(crate) fn render_add_team_member_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let team: Option<&Team> = self
            .effective_team_id()
            .and_then(|id| self.snapshot.teams.iter().find(|tm| tm.id == id));
        let filter_query = self
            .team_new_member_filter_input
            .read(cx)
            .value()
            .trim()
            .to_ascii_lowercase();
        let locked_kind = team
            .and_then(|tm| tm.kind)
            .or_else(|| self.create_team_selected_kind());

        struct AddPaneCand {
            pane_id: String,
            alias: String,
            server_label: String,
            workspace_name: String,
            tab_label: String,
            is_agent: bool,
            agent_label: Option<String>,
            selected: bool,
        }

        let live_sessions: Vec<&PaneRecord> = self
            .snapshot
            .sessions
            .iter()
            .filter(|s| s.status.is_live())
            .filter(|s| {
                let ws_key = s.workspace_key();
                !team.is_some_and(|tm| {
                    tm.members.iter().any(|m| {
                        if let Some(sid) = m.pane_id.as_deref().filter(|id| !id.is_empty()) {
                            sid == s.id
                        } else {
                            m.workspace_id == ws_key
                        }
                    })
                })
            })
            .collect();

        let mut used_aliases: std::collections::BTreeSet<String> = team
            .map(|tm| {
                tm.members
                    .iter()
                    .map(|m| m.alias.to_ascii_lowercase())
                    .collect()
            })
            .unwrap_or_default();

        let mut all_cands: Vec<AddPaneCand> = Vec::new();
        for sess in live_sessions {
            let ws_key = sess.workspace_key().to_string();
            let ws_name = self
                .snapshot
                .workspaces
                .iter()
                .find(|w| w.id == ws_key)
                .map(|w| w.name.as_str())
                .filter(|n| !n.trim().is_empty())
                .unwrap_or(&sess.workspace_name);
            let base = build_team_member_alias(ws_name, &ws_key);
            let alias = dedup_team_member_alias(&base, &mut used_aliases);
            let tab_num = sess.tab_num.max(1);
            let pane_num = sess.pane_num.max(1);
            let tab_label = if pane_num > 1 {
                format!("t{tab_num}/p{pane_num}")
            } else {
                format!("t{tab_num}")
            };
            let is_agent = self.pane_is_agent_pane(sess);
            let agent_label = self
                .pane_detected_agent(sess)
                .or_else(|| sess.detected_agent.clone());
            let selected = self
                .team_new_selected_sessions
                .iter()
                .any(|id| id == &sess.id);
            let server_label = self.team_server_label(&sess.server_id);
            all_cands.push(AddPaneCand {
                pane_id: sess.id.clone(),
                alias,
                server_label,
                workspace_name: sess.workspace_name.clone(),
                tab_label,
                is_agent,
                agent_label,
                selected,
            });
        }

        all_cands.sort_by(|a, b| {
            b.is_agent.cmp(&a.is_agent).then_with(|| {
                a.alias
                    .to_ascii_lowercase()
                    .cmp(&b.alias.to_ascii_lowercase())
            })
        });

        let selected_cands: Vec<&AddPaneCand> = self
            .team_new_selected_sessions
            .iter()
            .filter_map(|sid| all_cands.iter().find(|c| c.pane_id == *sid))
            .collect();

        let visible_cands: Vec<&AddPaneCand> = all_cands
            .iter()
            .filter(|c| {
                if let Some(kind) = locked_kind {
                    let c_kind = if c.is_agent {
                        TeamKind::Agent
                    } else {
                        TeamKind::Shell
                    };
                    if c_kind != kind {
                        return false;
                    }
                }
                if filter_query.is_empty() {
                    return true;
                }
                c.alias.to_ascii_lowercase().contains(&filter_query)
                    || c.server_label.to_ascii_lowercase().contains(&filter_query)
                    || c.workspace_name
                        .to_ascii_lowercase()
                        .contains(&filter_query)
                    || c.tab_label.to_ascii_lowercase().contains(&filter_query)
                    || c.agent_label
                        .as_deref()
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .contains(&filter_query)
            })
            .collect();

        let locked_badge = locked_kind.map(|kind| {
            let (icon, label, is_agent) = match kind {
                TeamKind::Agent => (
                    Icon::new(IconName::Bot).size(px(12.0)),
                    t(loc, TextKey::TeamKindAgent),
                    true,
                ),
                TeamKind::Shell => (
                    Icon::new(gpui_kit::assets::IconName::Terminal).size(px(12.0)),
                    t(loc, TextKey::TeamKindShell),
                    false,
                ),
            };
            h_flex()
                .items_center()
                .gap_1()
                .px_2()
                .py_0p5()
                .rounded_full()
                .border_1()
                .border_color(if is_agent {
                    cx.theme().primary.opacity(0.6)
                } else {
                    cx.theme().border
                })
                .bg(if is_agent {
                    cx.theme().primary.opacity(0.12)
                } else {
                    cx.theme().secondary
                })
                .text_xs()
                .font_medium()
                .text_color(if is_agent {
                    cx.theme().primary
                } else {
                    cx.theme().muted_foreground
                })
                .child(icon)
                .child(label)
        });

        let selected_strip = if !selected_cands.is_empty() {
            let mut row = h_flex().flex_wrap().items_center().gap_1p5();
            for cand in &selected_cands {
                let sid = cand.pane_id.clone();
                let icon = if cand.is_agent {
                    agent_icon(cand.agent_label.as_deref())
                        .size(px(11.0))
                        .text_color(cx.theme().foreground)
                } else {
                    Icon::new(gpui_kit::assets::IconName::Terminal)
                        .size(px(11.0))
                        .text_color(cx.theme().muted_foreground)
                };
                row = row.child(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .h(px(24.0))
                        .pl_2()
                        .pr_1()
                        .rounded_full()
                        .bg(if cand.is_agent {
                            cx.theme().primary.opacity(0.14)
                        } else {
                            cx.theme().secondary
                        })
                        .border_1()
                        .border_color(if cand.is_agent {
                            cx.theme().primary.opacity(0.45)
                        } else {
                            cx.theme().border
                        })
                        .child(icon)
                        .child(
                            div()
                                .text_xs()
                                .font_medium()
                                .child(format!("@{}", cand.alias)),
                        )
                        .child(
                            div()
                                .id(gpui::SharedString::from(format!(
                                    "add-member-sel-rm-{}",
                                    cand.pane_id
                                )))
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(px(16.0))
                                .rounded_full()
                                .text_color(cx.theme().muted_foreground)
                                .hover(|el| {
                                    el.bg(cx.theme().secondary)
                                        .text_color(cx.theme().foreground)
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_create_team_pane(sid.clone(), cx);
                                }))
                                .child(Icon::new(IconName::Close).size(px(10.0))),
                        ),
                );
            }
            Some(row)
        } else {
            None
        };

        let mut cand_list = v_flex()
            .size_full()
            .p_1()
            .pr_3()
            .gap_0p5()
            .overflow_y_scrollbar();

        if visible_cands.is_empty() {
            cand_list = cand_list.child(
                div()
                    .px_3()
                    .py_6()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::TeamNoMoreWorkspaces)),
            );
        } else {
            for (idx, cand) in visible_cands.into_iter().enumerate() {
                let sid = cand.pane_id.clone();
                let is_sel = cand.selected;
                let is_agent = cand.is_agent;
                let role_icon = if is_agent {
                    agent_icon(cand.agent_label.as_deref())
                        .size(px(14.0))
                        .text_color(if is_sel {
                            cx.theme().foreground
                        } else {
                            cx.theme().muted_foreground
                        })
                } else {
                    Icon::new(gpui_kit::assets::IconName::Terminal)
                        .size(px(14.0))
                        .text_color(cx.theme().muted_foreground)
                };
                let kind_tag = cand
                    .agent_label
                    .clone()
                    .unwrap_or_else(|| "Shell".to_string());

                cand_list = cand_list.child(
                    h_flex()
                        .id(gpui::SharedString::from(format!(
                            "add-member-cand-row-{idx}"
                        )))
                        .h(px(36.0))
                        .px_2p5()
                        .rounded_md()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .when(is_sel, |el| {
                            el.bg(if is_agent {
                                cx.theme().primary.opacity(0.12)
                            } else {
                                cx.theme().secondary
                            })
                        })
                        .hover(|el| el.bg(cx.theme().secondary))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_create_team_pane(sid.clone(), cx);
                        }))
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .items_center()
                                .gap_2()
                                .overflow_hidden()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .size(px(15.0))
                                        .flex_shrink_0()
                                        .rounded(px(4.0))
                                        .border_1()
                                        .border_color(if is_sel {
                                            cx.theme().primary
                                        } else {
                                            cx.theme().border
                                        })
                                        .when(is_sel, |el| {
                                            el.bg(cx.theme().primary).child(
                                                Icon::new(IconName::Check)
                                                    .size(px(11.0))
                                                    .text_color(cx.theme().primary_foreground),
                                            )
                                        }),
                                )
                                .child(role_icon)
                                .child(
                                    div()
                                        .text_xs()
                                        .font_medium()
                                        .truncate()
                                        .child(format!("@{}", cand.alias)),
                                ),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1p5()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(4.0))
                                        .text_xs()
                                        .bg(if is_agent {
                                            cx.theme().primary.opacity(0.14)
                                        } else {
                                            cx.theme().secondary
                                        })
                                        .text_color(if is_agent {
                                            cx.theme().primary
                                        } else {
                                            cx.theme().muted_foreground
                                        })
                                        .child(kind_tag),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(cand.tab_label.clone()),
                                ),
                        ),
                );
            }
        }

        let can_add = !selected_cands.is_empty();
        let confirm_label = if selected_cands.is_empty() {
            t(loc, TextKey::ActionAdd).to_string()
        } else {
            format!("{} ({})", t(loc, TextKey::ActionAdd), selected_cands.len())
        };

        let cand_list_box = div()
            .h(px(236.0))
            .overflow_hidden()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background)
            .child(cand_list);

        v_flex()
            .child(
                h_flex()
                    .px_5()
                    .py_3()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .child(t(loc, TextKey::TeamAddMember)),
                            )
                            .children(locked_badge),
                    )
                    .child(
                        Button::new("close-add-member-modal")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_modal = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                v_flex()
                    .px_5()
                    .py_4()
                    .gap_3()
                    .child(Input::new(&self.team_new_member_filter_input).small())
                    .children(selected_strip)
                    .child(cand_list_box),
            )
            .child(
                h_flex()
                    .px_5()
                    .py_3p5()
                    .justify_end()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        Button::new("confirm-add-team-members")
                            .primary()
                            .small()
                            .min_w(px(100.0))
                            .disabled(!can_add)
                            .label(confirm_label)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.confirm_add_team_members_from_modal(window, cx);
                            })),
                    ),
            )
    }

    fn effective_team_kind(&self, team: &Team) -> Option<TeamKind> {
        if let Some(kind) = team.kind {
            return Some(kind);
        }
        let mut has_live = false;
        for m in &team.members {
            if let Some(sess) = self.member_live_pane(m, None) {
                has_live = true;
                if self.pane_is_agent_pane(sess) {
                    return Some(TeamKind::Agent);
                }
            }
        }
        if has_live {
            Some(TeamKind::Shell)
        } else {
            None
        }
    }

    fn render_teams_sidebar(&self, active_id: Option<&str>, cx: &mut Context<Self>) -> AnyElement {
        let loc = self.locale;
        let mut list = v_flex()
            .flex_1()
            .min_h_0()
            .p_2()
            .pr_3()
            .gap_1()
            .overflow_y_scrollbar();

        if self.snapshot.teams.is_empty() {
            if self.snapshot.status.is_some() {
                list = list.child(
                    div()
                        .px_2()
                        .py_3()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("—"),
                );
            }
        } else {
            for team in &self.snapshot.teams {
                let team_id = team.id.clone();
                let is_active = active_id == Some(team.id.as_str());
                let effective_kind = self.effective_team_kind(team);
                let is_agent_team = effective_kind == Some(TeamKind::Agent);

                // Distinct per-team kind badge (always expresses Agent vs Shell, never Link2)
                let kind_badge = match effective_kind {
                    Some(TeamKind::Agent) => div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(20.0))
                        .flex_shrink_0()
                        .rounded(px(5.0))
                        .bg(cx.theme().primary.opacity(0.16))
                        .border_1()
                        .border_color(cx.theme().primary.opacity(0.42))
                        .child(
                            Icon::new(IconName::Bot)
                                .size(px(12.0))
                                .text_color(cx.theme().primary),
                        ),
                    Some(TeamKind::Shell) => div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(20.0))
                        .flex_shrink_0()
                        .rounded(px(5.0))
                        .bg(cx.theme().secondary)
                        .border_1()
                        .border_color(cx.theme().border)
                        .child(
                            Icon::new(gpui_kit::assets::IconName::Terminal)
                                .size(px(12.0))
                                .text_color(cx.theme().foreground),
                        ),
                    None => div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(20.0))
                        .flex_shrink_0()
                        .rounded(px(5.0))
                        .bg(cx.theme().secondary)
                        .border_1()
                        .border_color(cx.theme().border)
                        .opacity(0.55)
                        .child(
                            Icon::new(gpui_kit::assets::IconName::Terminal)
                                .size(px(12.0))
                                .text_color(cx.theme().muted_foreground),
                        ),
                };

                let ctx_team_id = team_id.clone();
                let add_team_id = team_id.clone();
                let add_btn_id =
                    gpui::SharedString::from(format!("teams-sidebar-add-member-{}", team.id));
                let mut item_col = v_flex().gap_0p5().child(
                    h_flex()
                        .id(gpui::SharedString::from(format!(
                            "teams-sidebar-item-{}",
                            team.id
                        )))
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .items_center()
                        .justify_between()
                        .gap_1p5()
                        .when(is_active, |el| {
                            el.bg(if is_agent_team {
                                cx.theme().primary.opacity(0.14)
                            } else {
                                cx.theme().secondary
                            })
                            .border_1()
                            .border_color(if is_agent_team {
                                cx.theme().primary.opacity(0.45)
                            } else {
                                cx.theme().border
                            })
                        })
                        .hover(|el| el.bg(cx.theme().secondary))
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                this.team_context_menu = Some(crate::TeamContextMenu {
                                    team_id: ctx_team_id.clone(),
                                    position: ev.position,
                                    confirming_delete: false,
                                });
                                cx.notify();
                            }),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_team_chat(team_id.clone(), cx);
                        }))
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .items_center()
                                .gap_1p5()
                                .overflow_hidden()
                                .child(kind_badge)
                                .child(
                                    div()
                                        .text_xs()
                                        .font_medium()
                                        .truncate()
                                        .child(team.name.clone()),
                                ),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1()
                                .flex_shrink_0()
                                .when(team.members.is_empty(), |el| {
                                    el.child(
                                        div()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_full()
                                            .text_xs()
                                            .bg(cx.theme().background)
                                            .text_color(cx.theme().muted_foreground)
                                            .child(t(loc, TextKey::TeamEmptyBadge)),
                                    )
                                })
                                .when(!(is_active && team.members.is_empty()), |el| {
                                    el.child(
                                        Button::new(add_btn_id)
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::Plus)
                                            .tooltip(t(loc, TextKey::TeamAddMember))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.open_team_chat(add_team_id.clone(), cx);
                                                this.open_add_team_member_modal(window, cx);
                                            })),
                                    )
                                }),
                        ),
                );

                // Show member panes under the active team for quick jump-to-pane
                if is_active && !team.members.is_empty() {
                    let mut members_col = v_flex().pl_4().gap_0p5();
                    for member in &team.members {
                        let live_sess = self.member_live_pane(member, team.kind);
                        let is_live = live_sess.is_some();
                        let member_activity = self.member_agent_activity(member);
                        let jump_sess = live_sess
                            .or_else(|| self.member_jump_pane(member))
                            .or_else(|| {
                                self.snapshot
                                    .sessions
                                    .iter()
                                    .find(|s| s.id == member.workspace_id)
                            });
                        let raw_alias = member.alias.trim();
                        let alias_is_internal_id = raw_alias.is_empty()
                            || raw_alias.starts_with("pane-")
                            || raw_alias.starts_with("ws-");
                        let display_name = if !alias_is_internal_id {
                            raw_alias.to_string()
                        } else if let Some(sess) = jump_sess {
                            let detected_agent = self.pane_detected_agent(sess);
                            let clean_title = crate::clean_terminal_tab_title(&sess.title);
                            let short_addr = format!(
                                "{}/{}/{}",
                                sess.workspace_label(),
                                sess.tab_label(),
                                sess.pane_label()
                            );
                            if let Some(agent) = detected_agent {
                                format!("{agent} ({short_addr})")
                            } else if !clean_title.is_empty() {
                                format!("{clean_title} ({short_addr})")
                            } else {
                                short_addr
                            }
                        } else {
                            let ws_name = self
                                .snapshot
                                .sessions
                                .iter()
                                .find(|s| s.workspace_id == member.workspace_id)
                                .map(|s| s.workspace_name.clone())
                                .filter(|n| !n.trim().is_empty());
                            ws_name.unwrap_or_else(|| member.workspace_id.clone())
                        };
                        let label_text = if !alias_is_internal_id && display_name.contains('/') {
                            format!("@{display_name}")
                        } else {
                            let effective_srv_id = jump_sess
                                .map(|s| s.server_id.as_str())
                                .unwrap_or(member.server_id.as_str());
                            let srv_label = self.team_server_label(effective_srv_id);
                            if !alias_is_internal_id {
                                format!("@{display_name} · {srv_label}")
                            } else {
                                format!("{display_name} · {srv_label}")
                            }
                        };
                        let jump_sid = jump_sess.map(|s| s.id.clone());
                        let rm_ws_id = member.workspace_id.clone();
                        let rm_sess_id = member.pane_id.clone();
                        let rm_ws_id_ctx = rm_ws_id.clone();
                        let rm_sess_id_ctx = rm_sess_id.clone();

                        members_col = members_col.child(
                            h_flex()
                                .id(gpui::SharedString::from(format!(
                                    "teams-sidebar-member-{}",
                                    member.id
                                )))
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .items_center()
                                .justify_between()
                                .gap_1()
                                .opacity(if is_live { 1.0 } else { 0.5 })
                                .hover(|el| el.bg(cx.theme().secondary))
                                .on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                        this.team_context_menu = None;
                                        this.row_overflow_menu = Some(crate::RowOverflowMenu {
                                            target: crate::RowOverflowTarget::RemoveTeamMember {
                                                workspace_id: rm_ws_id_ctx.clone(),
                                                pane_id: rm_sess_id_ctx.clone(),
                                            },
                                            position: ev.position,
                                            align_right: false,
                                            confirming: false,
                                        });
                                        cx.stop_propagation();
                                        cx.notify();
                                    }),
                                )
                                .when_some(jump_sid, |el, sid| {
                                    el.on_click(cx.listener(move |this, _, _, cx| {
                                        this.jump_to_pane(sid.clone(), cx);
                                    }))
                                })
                                .child(
                                    h_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .items_center()
                                        .gap_1p5()
                                        // Fixed-width status cell so the label never shifts
                                        // between dot and working glyph.
                                        .child(
                                            div()
                                                .w(px(10.0))
                                                .flex_shrink_0()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .child(match member_activity {
                                                    AgentActivity::Working => {
                                                        crate::views::render_agent_working_glyph(
                                                            gpui::SharedString::from(format!(
                                                                "teams-sidebar-member-working-{}",
                                                                member.id
                                                            )),
                                                            cx.theme().info,
                                                            loc,
                                                        )
                                                    }
                                                    activity => div()
                                                        .size(px(5.0))
                                                        .rounded_full()
                                                        .bg(match activity {
                                                            AgentActivity::NeedsApproval => {
                                                                cx.theme().warning
                                                            }
                                                            _ if is_live => cx.theme().primary,
                                                            _ => cx.theme().muted_foreground,
                                                        })
                                                        .into_any_element(),
                                                }),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_xs()
                                                .truncate()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(label_text),
                                        ),
                                )
                                .child(
                                    Button::new(gpui::SharedString::from(format!(
                                        "teams-sidebar-member-overflow-{}",
                                        member.id
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Ellipsis)
                                    .tooltip(t(loc, TextKey::MoreActionsTooltip))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(cx.listener(
                                        move |this, ev: &gpui::ClickEvent, _, cx| {
                                            cx.stop_propagation();
                                            this.team_context_menu = None;
                                            this.row_overflow_menu = Some(crate::RowOverflowMenu {
                                                target:
                                                    crate::RowOverflowTarget::RemoveTeamMember {
                                                        workspace_id: rm_ws_id.clone(),
                                                        pane_id: rm_sess_id.clone(),
                                                    },
                                                position: ev.position(),
                                                align_right: true,
                                                confirming: false,
                                            });
                                            cx.notify();
                                        },
                                    )),
                                ),
                        );
                    }
                    item_col = item_col.child(members_col);
                }

                list = list.child(item_col);
            }
        }

        v_flex()
            .w_64()
            .min_w_64()
            .flex_shrink_0()
            .h_full()
            .bg(cx.theme().sidebar)
            .border_r_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .flex_shrink_0()
                    .h(px(38.0))
                    .px_3()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(cx.theme().muted_foreground)
                            .child(t(loc, TextKey::TeamsSectionTitle)),
                    )
                    .when(!self.snapshot.teams.is_empty(), |el| {
                        el.child(
                            Button::new("teams-sidebar-new-btn")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Plus)
                                .tooltip(t(loc, TextKey::NewTeam))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_create_team_modal(window, cx);
                                })),
                        )
                    }),
            )
            .child(list)
            .into_any_element()
    }

    pub(crate) fn render_team_context_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.team_context_menu.clone()?;
        let loc = self.locale;
        let add_tid = menu.team_id.clone();
        let del_tid = menu.team_id.clone();
        let confirming = menu.confirming_delete;

        Some(
            div()
                .id("team-ctx-backdrop")
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.team_context_menu = None;
                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, _, cx| {
                        this.team_context_menu = None;
                        cx.notify();
                    }),
                )
                .child(
                    v_flex()
                        .id("team-ctx-menu")
                        .absolute()
                        .left(menu.position.x)
                        .top(menu.position.y)
                        .w(px(184.0))
                        .p_1()
                        .gap(px(2.0))
                        .bg(cx.theme().popover)
                        .text_color(cx.theme().popover_foreground)
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .shadow_md()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_mouse_down(MouseButton::Right, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            h_flex()
                                .id("ctx-team-add-ws")
                                .w_full()
                                .px_2()
                                .py_1()
                                .gap_2()
                                .items_center()
                                .rounded_sm()
                                .text_xs()
                                .text_color(cx.theme().foreground)
                                .hover(|h| h.bg(cx.theme().list_hover))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let is_same = this.effective_team_id().as_deref()
                                        == Some(add_tid.as_str());
                                    if !is_same {
                                        this.open_team_chat(add_tid.clone(), cx);
                                    }
                                    this.team_context_menu = None;
                                    this.open_add_team_member_modal(window, cx);
                                }))
                                .child(
                                    Icon::new(IconName::Plus)
                                        .size(px(13.0))
                                        .text_color(cx.theme().muted_foreground),
                                )
                                .child(t(loc, TextKey::TeamAddMember)),
                        )
                        .child(div().h(px(1.0)).my(px(2.0)).bg(cx.theme().border))
                        .child(
                            h_flex()
                                .id(if confirming {
                                    "ctx-team-confirm-delete"
                                } else {
                                    "ctx-team-delete"
                                })
                                .w_full()
                                .px_2()
                                .py_1()
                                .gap_2()
                                .items_center()
                                .rounded_sm()
                                .text_xs()
                                .text_color(if confirming {
                                    cx.theme().danger_foreground
                                } else {
                                    cx.theme().danger
                                })
                                .when(confirming, |s| s.bg(cx.theme().danger))
                                .when(!confirming, |s| s.hover(|h| h.bg(cx.theme().list_hover)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if confirming {
                                        this.delete_team_by_id(del_tid.clone(), cx);
                                    } else {
                                        if let Some(m) = this.team_context_menu.as_mut() {
                                            m.confirming_delete = true;
                                        }
                                        cx.notify();
                                    }
                                }))
                                .child(Icon::new(IconName::Close).size(px(13.0)).text_color(
                                    if confirming {
                                        cx.theme().danger_foreground
                                    } else {
                                        cx.theme().danger
                                    },
                                ))
                                .child(if confirming {
                                    t(loc, TextKey::TeamConfirmDelete)
                                } else {
                                    t(loc, TextKey::TeamDelete)
                                }),
                        ),
                )
                .into_any_element(),
        )
    }

    pub(crate) fn render_team_chat_view(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let loc = self.locale;
        let team: Option<Team> = self
            .effective_team_id()
            .and_then(|id| self.snapshot.teams.iter().find(|tm| tm.id == id))
            .cloned();

        let sidebar = self.render_teams_sidebar(team.as_ref().map(|t| t.id.as_str()), cx);

        let Some(team) = team else {
            if self.snapshot.status.is_none() {
                return h_flex()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .h_full()
                    .child(sidebar)
                    .child(v_flex().flex_1().h_full().bg(cx.theme().background))
                    .into_any_element();
            }
            return h_flex()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .h_full()
                .child(sidebar)
                .child(
                    v_flex()
                        .flex_1()
                        .h_full()
                        .items_center()
                        .justify_center()
                        .gap_3()
                        .p_6()
                        .bg(cx.theme().background)
                        .child(
                            Icon::new(IconName::Bot)
                                .size(px(28.0))
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(t(loc, TextKey::TeamListEmpty)),
                        )
                        .child(
                            crate::views::empty_state_cta_button("empty-new-team-btn")
                                .label(t(loc, TextKey::NewTeam))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_create_team_modal(window, cx);
                                })),
                        ),
                )
                .into_any_element();
        };

        // Message stream
        let mut stream = v_flex()
            .id("team-chat-message-stream")
            .flex_1()
            .min_h_0()
            .px_4()
            .pr_5()
            .py_3()
            .gap_3()
            .overflow_y_scroll()
            .track_scroll(&self.team_chat_scroll_handle)
            .vertical_scrollbar(&self.team_chat_scroll_handle);

        // Scrolling re-renders this view; near the top, queue the older-page fetch
        // outside render. `loading_older` is re-checked there so repeated frames
        // never issue duplicate requests.
        let history_matches = self.team_chat_history.team_id.as_deref() == Some(team.id.as_str());
        let scroll_top = -f32::from(self.team_chat_scroll_handle.offset().y);
        if history_matches
            && self
                .team_chat_history
                .should_prefetch_older(scroll_top, std::time::Instant::now())
        {
            cx.defer_in(window, |this, window, cx| {
                this.load_older_team_messages(window, cx);
            });
        }
        let messages: &[TeamMessage] = if history_matches {
            &self.team_messages
        } else {
            &[]
        };
        let show_messages =
            !(messages.is_empty() && history_matches && self.team_chat_history.initial_loaded);
        {
            // Snapshot the ids laid out this frame so a later older-page response resolves
            // the scroll handle's top index against what was actually painted.
            let mut rendered = self.team_chat_rendered_ids.borrow_mut();
            let painted = if show_messages { messages } else { &[] };
            if !rendered
                .iter()
                .map(String::as_str)
                .eq(painted.iter().map(|m| m.id.as_str()))
            {
                *rendered = painted.iter().map(|m| m.id.clone()).collect();
            }
        }

        // While the first page is loading the stream stays blank instead of flashing the empty hint.
        let show_empty_hint = !show_messages;
        if show_empty_hint {
            let empty_hint = if team.members.is_empty() {
                t(loc, TextKey::TeamChatEmptyNoMembers)
            } else {
                t(loc, TextKey::TeamChatEmptyNoMessages)
            };
            stream = stream.child(
                v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .py_8()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(empty_hint),
                    )
                    .when(team.members.is_empty(), |el| {
                        el.child(
                            crate::views::empty_state_cta_button("empty-chat-add-member-btn")
                                .label(t(loc, TextKey::TeamAddMember))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_add_team_member_modal(window, cx);
                                })),
                        )
                    }),
            );
        } else {
            for msg in messages {
                stream = stream.child(self.render_team_message_card(msg, cx));
            }
        }

        // Build live inline `@` autocomplete popover when typing `@...`
        let suggestions = self.active_team_mention_suggestions(cx);
        let autocomplete_popover = if suggestions.is_empty() {
            None
        } else {
            let selected_idx = suggestions
                .get(self.team_ac_selected)
                .filter(|(_, _, live)| *live)
                .map(|_| self.team_ac_selected)
                .or_else(|| suggestions.iter().position(|(_, _, live)| *live));
            let mut chips = h_flex().flex_1().flex_wrap().items_center().gap_1();
            for (idx, (tok, desc, is_live)) in suggestions.into_iter().enumerate() {
                let tok_click = tok.clone();
                let is_sel = selected_idx == Some(idx);
                let btn = Button::new(gpui::SharedString::from(format!("mention-ac-{idx}")))
                    .xsmall()
                    .disabled(!is_live)
                    .label(format!("{tok} ({desc})"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.insert_team_mention(&tok_click, window, cx);
                    }));
                let btn = if is_sel { btn.primary() } else { btn.outline() };
                chips = chips.child(btn);
            }
            Some(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px_2()
                    .py_1p5()
                    .rounded_md()
                    .bg(cx.theme().background)
                    .border_1()
                    .border_color(cx.theme().primary)
                    .child(chips)
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("↑↓/Tab · Enter · Esc"),
                    ),
            )
        };

        let effective_kind = self.effective_team_kind(&team);
        let chain_team_id = team.id.clone();
        let chain_enabled = team.require_chain_approval;
        let can_send = !self.team_chat_input.read(cx).value().trim().is_empty();

        h_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .child(sidebar)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .h_full()
                    .bg(cx.theme().background)
                    // Top bar (unified 38px Layout B header via render_page_header)
                    .child(self.render_page_header(
                        crate::views::PageHeaderLeft::Custom(
                            h_flex()
                                .h_full()
                                .px_4()
                                .items_center()
                                .gap_2()
                                .min_w_0()
                                .child(match effective_kind {
                                    Some(TeamKind::Agent) => Icon::new(IconName::Bot)
                                        .size(px(14.0))
                                        .text_color(cx.theme().primary),
                                    Some(TeamKind::Shell) => {
                                        Icon::new(gpui_kit::assets::IconName::Terminal)
                                            .size(px(14.0))
                                            .text_color(cx.theme().foreground)
                                    }
                                    None => Icon::new(gpui_kit::assets::IconName::Terminal)
                                        .size(px(14.0))
                                        .text_color(cx.theme().muted_foreground),
                                })
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .truncate()
                                        .child(team.name.clone()),
                                )
                                .into_any_element(),
                        ),
                        vec![
                            h_flex()
                                .flex_shrink_0()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(t(loc, TextKey::TeamChainApproval)),
                                )
                                .child(
                                    Switch::new("team-chat-chain-approval-switch")
                                        .xsmall()
                                        .checked(chain_enabled)
                                        .tooltip(t(loc, TextKey::TeamChainApprovalTooltip))
                                        .on_click(cx.listener(move |this, next: &bool, _, cx| {
                                            this.toggle_team_chain_approval(
                                                chain_team_id.clone(),
                                                *next,
                                                cx,
                                            );
                                        })),
                                )
                                .into_any_element(),
                        ],
                        cx,
                    ))
                    // Empty-team guidance banner when members were removed but history exists
                    .when(
                        team.members.is_empty() && !self.team_messages.is_empty(),
                        |el| {
                            let del_tid = team.id.clone();
                            el.child(
                                h_flex()
                                    .px_4()
                                    .py_2p5()
                                    .gap_3()
                                    .items_center()
                                    .justify_between()
                                    .bg(cx.theme().secondary)
                                    .border_b_1()
                                    .border_color(cx.theme().border)
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(t(loc, TextKey::TeamEmptyBannerHint)),
                                    )
                                    .child(
                                        h_flex()
                                            .flex_shrink_0()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                crate::views::row_action_button(
                                                    "empty-team-add-member-btn",
                                                )
                                                .primary()
                                                .label(t(loc, TextKey::TeamAddMember))
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.open_add_team_member_modal(window, cx);
                                                })),
                                            )
                                            .child(
                                                Button::new("empty-team-overflow-btn")
                                                    .ghost()
                                                    .xsmall()
                                                    .icon(IconName::Ellipsis)
                                                    .tooltip(t(loc, TextKey::MoreActionsTooltip))
                                                    .on_click(cx.listener(
                                                        move |this, ev: &gpui::ClickEvent, _, cx| {
                                                            this.team_context_menu = None;
                                                            this.row_overflow_menu = Some(
                                                                crate::RowOverflowMenu {
                                                                    target:
                                                                        crate::RowOverflowTarget::DeleteTeam(
                                                                            del_tid.clone(),
                                                                        ),
                                                                    position: ev.position(),
                                                                    align_right: true,
                                                                    confirming: false,
                                                                },
                                                            );
                                                            cx.notify();
                                                        },
                                                    )),
                                            ),
                                    ),
                            )
                        },
                    )
                    // Message stream
                    .child(stream)
                    // Bottom composer
                    .child(
                        v_flex()
                            .px_4()
                            .py_3()
                            .gap_2()
                            .border_t_1()
                            .border_color(cx.theme().border)
                            .bg(cx.theme().sidebar)
                            .children(autocomplete_popover)
                            .when_some(self.team_chat_error.clone(), |el, err_msg| {
                                el.child(
                                    div()
                                        .px_2p5()
                                        .py_1p5()
                                        .rounded_sm()
                                        .border_1()
                                        .border_color(cx.theme().warning.opacity(0.45))
                                        .bg(cx.theme().warning.opacity(0.10))
                                        .text_xs()
                                        .text_color(cx.theme().warning_foreground)
                                        .child(err_msg),
                                )
                            })
                            .child(
                                h_flex()
                                    .items_end()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .child(Textarea::new(&self.team_chat_input).small()),
                                    )
                                    .child(
                                        Button::new("team-chat-send-btn")
                                            .primary()
                                            .small()
                                            .disabled(!can_send)
                                            .label(t(loc, TextKey::TeamSend))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.send_team_chat_message(window, cx);
                                            })),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_team_message_card(
        &self,
        msg: &TeamMessage,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let loc = self.locale;
        let side = team_message_side(&msg.author);
        let is_mine = side == ChatSide::Right;
        // Own messages are identified by side + avatar; only other authors carry a name.
        let author_label = match &msg.author {
            TeamMessageAuthor::User => None,
            TeamMessageAuthor::Member { label, pane_id, .. } => Some(if label.is_empty() {
                pane_id.to_string()
            } else {
                label.clone()
            }),
            TeamMessageAuthor::System => Some(t(loc, TextKey::TeamAuthorSystem).to_string()),
        };
        let is_plain_note = is_mine && msg.dispatches.is_empty();
        // Reports carry a forced hop depth (old-daemon guard) but were never forwarded.
        let is_hop_blocked = matches!(msg.author, TeamMessageAuthor::Member { .. })
            && !msg.is_report()
            && msg.hop_depth >= 3
            && !msg.mentions.is_empty()
            && msg.dispatches.is_empty();
        let time_label = format_local_hms(msg.created_at_ms);

        let meta_chip = |label: String, color: gpui::Hsla, cx: &Context<Self>| {
            div()
                .px_1p5()
                .py_0p5()
                .rounded_sm()
                .bg(cx.theme().secondary)
                .text_xs()
                .text_color(color)
                .child(label)
        };
        let muted = cx.theme().muted_foreground;
        let meta = h_flex()
            .items_center()
            .gap_1p5()
            .min_w_0()
            .when_some(author_label, |el, name| {
                el.child(
                    div()
                        .text_xs()
                        .font_medium()
                        .text_color(cx.theme().foreground)
                        .truncate()
                        .child(name),
                )
            })
            .when(is_plain_note, |el| {
                el.child(meta_chip(
                    t(loc, TextKey::TeamNoteBadge).to_string(),
                    muted,
                    cx,
                ))
            })
            .when(msg.hop_depth > 0, |el| {
                el.child(meta_chip(
                    format!("{} {}/3", t(loc, TextKey::TeamHopLabel), msg.hop_depth),
                    muted,
                    cx,
                ))
            })
            .when(msg.is_report(), |el| {
                let chat_only = msg.report_recipients.is_empty();
                let tip = t(
                    loc,
                    if chat_only {
                        TextKey::TeamReportChatOnlyTooltip
                    } else {
                        TextKey::TeamReportPendingTooltip
                    },
                );
                el.child(
                    meta_chip(t(loc, TextKey::TeamReportBadge).to_string(), muted, cx)
                        .id(gpui::SharedString::from(format!("report-{}", msg.id)))
                        .tooltip(move |window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(tip).build(window, cx)
                        }),
                )
            })
            .when(is_hop_blocked, |el| {
                el.child(meta_chip(
                    t(loc, TextKey::TeamHopLimitReached).to_string(),
                    cx.theme().danger,
                    cx,
                ))
            })
            .when(!time_label.is_empty(), |el| {
                el.child(div().text_xs().text_color(muted).child(time_label))
            });

        let has_dispatches = !msg.dispatches.is_empty();
        let mut bubble = v_flex()
            .min_w_0()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_lg()
            .border_1()
            .border_color(gpui::transparent_black())
            .bg(if is_mine {
                cx.theme().primary.opacity(0.16)
            } else {
                cx.theme().secondary
            })
            .when(has_dispatches, |el| el.w_full())
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().foreground)
                    .child(msg.body.clone()),
            );
        for dispatch in &msg.dispatches {
            bubble = bubble.child(self.render_dispatch_card(dispatch, cx));
        }

        h_flex()
            .w_full()
            .items_start()
            .gap_2()
            .when(is_mine, |el| el.flex_row_reverse())
            .child(self.render_team_avatar(&msg.author, cx))
            .child(
                v_flex()
                    .min_w_0()
                    .max_w(relative(CHAT_BUBBLE_MAX_WIDTH))
                    .gap_1()
                    .when(is_mine, |el| el.items_end())
                    .when(has_dispatches, |el| el.w(relative(CHAT_BUBBLE_MAX_WIDTH)))
                    .child(meta)
                    .child(bubble),
            )
    }

    fn render_team_avatar(
        &self,
        author: &TeamMessageAuthor,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (tint, content): (gpui::Hsla, AnyElement) = match team_message_avatar(author) {
            ChatAvatar::User => (
                cx.theme().primary,
                Icon::new(IconName::User).small().into_any_element(),
            ),
            ChatAvatar::System => (
                cx.theme().muted_foreground,
                Icon::new(IconName::Info).small().into_any_element(),
            ),
            ChatAvatar::Member { initials, palette } => {
                let theme = cx.theme();
                let colors = [
                    theme.chart_1,
                    theme.chart_2,
                    theme.chart_3,
                    theme.chart_4,
                    theme.chart_5,
                ];
                (colors[palette % colors.len()], initials.into_any_element())
            }
        };
        div()
            .flex_shrink_0()
            .size(px(28.0))
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(tint.opacity(0.2))
            .text_color(tint)
            .text_xs()
            .font_semibold()
            .child(content)
    }

    fn render_dispatch_card(
        &self,
        dispatch: &Dispatch,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let loc = self.locale;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let quiet_mins = dispatch
            .last_activity_ms
            .or(dispatch.sent_at_ms)
            .map(|ts| now_ms.saturating_sub(ts).max(0) / 60_000)
            .unwrap_or(0);

        let (status_label, status_color, status_tooltip): (String, gpui::Hsla, Option<String>) =
            match dispatch.status {
                DispatchStatus::Queued => (
                    t(loc, TextKey::TeamDispatchQueued).to_string(),
                    cx.theme().muted_foreground,
                    None,
                ),
                DispatchStatus::Sent => {
                    let lbl = if dispatch.mode == tmate_domain::DispatchMode::Context {
                        t(loc, TextKey::TeamDispatchWaitingNextTurn)
                    } else {
                        t(loc, TextKey::TeamDispatchSent)
                    };
                    (lbl.to_string(), cx.theme().muted_foreground, None)
                }
                DispatchStatus::Running => {
                    let mut parts = vec![t(loc, TextKey::TeamDispatchRunning).to_string()];
                    if dispatch.no_completion_signal {
                        parts.push(t(loc, TextKey::TeamDispatchNoSignal).to_string());
                    } else if quiet_mins >= 1 {
                        parts.push(format!(
                            "{} {}{}",
                            t(loc, TextKey::TeamDispatchQuietPrefix),
                            quiet_mins,
                            t(loc, TextKey::TeamDispatchMinutesUnit),
                        ));
                    }
                    // Quiet > 10 minutes turns text to muted warning (no modal/toast).
                    let color = if quiet_mins > 10 {
                        cx.theme().warning.opacity(0.85)
                    } else {
                        cx.theme().primary
                    };
                    (parts.join(" · "), color, None)
                }
                DispatchStatus::Undelivered => {
                    let reason = dispatch.error_message.clone().unwrap_or_else(|| {
                        t(loc, TextKey::TeamDispatchUndeliveredTooltip).to_string()
                    });
                    (
                        format!("{} ⚠", t(loc, TextKey::TeamDispatchUndelivered)),
                        cx.theme().warning,
                        Some(reason),
                    )
                }
                DispatchStatus::Done => (
                    t(loc, TextKey::TeamDispatchDone).to_string(),
                    cx.theme().success,
                    None,
                ),
                DispatchStatus::Failed => {
                    let reason = dispatch.error_message.clone();
                    let label = match &reason {
                        Some(r) if !r.trim().is_empty() => {
                            format!("{} · {}", t(loc, TextKey::TeamDispatchFailed), r.trim())
                        }
                        _ => t(loc, TextKey::TeamDispatchFailed).to_string(),
                    };
                    (label, cx.theme().danger, reason)
                }
                DispatchStatus::Cancelled => (
                    t(loc, TextKey::TeamDispatchCancelled).to_string(),
                    cx.theme().muted_foreground,
                    None,
                ),
            };

        // Delivery fade-in transition (<= 300ms) when transitioning Sent -> Running.
        let flash_progress: Option<f32> = if !self.reduced_motion {
            self.dispatch_acked_flash.get(&dispatch.id).and_then(|ts| {
                let elapsed_ms = ts.elapsed().as_millis() as f32;
                if elapsed_ms < 300.0 {
                    Some((elapsed_ms / 300.0).clamp(0.0, 1.0))
                } else {
                    None
                }
            })
        } else {
            None
        };
        let rendered_status_color = match flash_progress {
            Some(p) => status_color.opacity(0.25 + 0.75 * p),
            None => status_color,
        };
        let card_bg = match flash_progress {
            Some(p) => cx.theme().primary.opacity(0.14 * (1.0 - p)),
            None => cx.theme().sidebar,
        };

        let target_label = match &dispatch.target {
            tmate_domain::MentionTarget::All => "@all".to_string(),
            tmate_domain::MentionTarget::Workspace { label, .. }
            | tmate_domain::MentionTarget::Tab { label, .. }
            | tmate_domain::MentionTarget::Pane { label, .. } => label.clone(),
        };
        let srv_label = self.team_server_label(&dispatch.resolved_server_id);
        let is_cancellable = !dispatch.status.is_terminal();
        let has_output = !dispatch.output_excerpt.trim().is_empty();
        let is_expanded = self.expanded_dispatch_ids.contains(&dispatch.id);
        let duration_label = dispatch.finished_at_ms.and_then(|fin| {
            let ms = fin - dispatch.started_at_ms;
            if dispatch.started_at_ms > 0 && ms >= 0 {
                if ms >= 60_000 {
                    Some(format!("{}m", ms / 60_000))
                } else {
                    Some(format!("{:.1}s", (ms as f64) / 1000.0))
                }
            } else {
                None
            }
        });

        let d_id_toggle = dispatch.id.clone();
        let d_id_cancel = dispatch.id.clone();
        let open_sid = dispatch.resolved_pane_id.clone();

        let status_el = {
            let mut el = div()
                .id(gpui::SharedString::from(format!(
                    "dsp-status-{}",
                    dispatch.id
                )))
                .text_xs()
                .font_medium()
                .text_color(rendered_status_color)
                .truncate()
                .child(status_label);
            if let Some(tip) = status_tooltip {
                el = el.tooltip(move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                });
            }
            el
        };

        v_flex()
            .p_2()
            .gap_1p5()
            .rounded_md()
            .bg(card_bg)
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .child(
                                div().flex_shrink_0().text_xs().font_semibold().child(
                                    if target_label.to_ascii_lowercase().starts_with(&format!(
                                        "@{}/",
                                        srv_label.to_ascii_lowercase()
                                    )) {
                                        target_label.clone()
                                    } else {
                                        format!("{target_label} · {srv_label}")
                                    },
                                ),
                            )
                            .child(status_el)
                            .when_some(duration_label, |el, dur| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(dur),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_1()
                            .when(has_output, |el| {
                                el.child(
                                    crate::views::row_action_button(gpui::SharedString::from(
                                        format!("dsp-toggle-{}", dispatch.id),
                                    ))
                                    .outline()
                                    .label(if is_expanded {
                                        t(loc, TextKey::TeamHideOutput)
                                    } else {
                                        t(loc, TextKey::TeamShowOutput)
                                    })
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            if !this.expanded_dispatch_ids.remove(&d_id_toggle) {
                                                this.expanded_dispatch_ids
                                                    .insert(d_id_toggle.clone());
                                            }
                                            cx.notify();
                                        },
                                    )),
                                )
                            })
                            .when(is_cancellable, |el| {
                                el.child(
                                    crate::views::row_action_button(gpui::SharedString::from(
                                        format!("dsp-cancel-{}", dispatch.id),
                                    ))
                                    .outline()
                                    .label(t(loc, TextKey::TeamCancelDispatch))
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.cancel_team_dispatch_action(
                                                d_id_cancel.clone(),
                                                false,
                                                cx,
                                            );
                                        },
                                    )),
                                )
                            })
                            .child(
                                crate::views::row_action_button(gpui::SharedString::from(format!(
                                    "dsp-open-{}",
                                    dispatch.id
                                )))
                                .outline()
                                .label(t(loc, TextKey::TeamOpenPane))
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.jump_to_pane(open_sid.clone(), cx);
                                    },
                                )),
                            ),
                    ),
            )
            .when(has_output && is_expanded, |el| {
                el.child(
                    div()
                        .p_2()
                        .rounded_sm()
                        .bg(cx.theme().secondary)
                        .text_xs()
                        .font_family(self.terminal_font.family.clone())
                        .text_color(cx.theme().foreground)
                        .child(dispatch.output_excerpt.clone()),
                )
            })
    }

    pub(crate) fn open_rename_team_member_alias_modal(
        &mut self,
        workspace_id: String,
        pane_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(team_id) = self.effective_team_id() else {
            return;
        };
        let Some(member) = self
            .snapshot
            .teams
            .iter()
            .find(|t| t.id == team_id)
            .and_then(|t| {
                t.members
                    .iter()
                    .find(|m| m.workspace_id == workspace_id && m.pane_id == pane_id)
            })
        else {
            return;
        };
        let server_id = member.server_id.clone();
        let current_alias = member.alias.clone();
        self.rename_team_member_alias_input.update(cx, |input, cx| {
            input.set_value(current_alias, window, cx);
            input.focus(window, cx);
        });
        self.active_modal = Some(ActiveModal::RenameTeamMemberAlias {
            team_id,
            server_id,
            workspace_id,
            pane_id,
        });
        cx.notify();
    }

    pub(crate) fn confirm_rename_team_member_alias(&mut self, cx: &mut Context<Self>) {
        let Some(ActiveModal::RenameTeamMemberAlias {
            team_id,
            server_id,
            workspace_id,
            pane_id,
        }) = self.active_modal.clone()
        else {
            return;
        };
        let raw = self
            .rename_team_member_alias_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if raw.is_empty() {
            return;
        }
        let existing_member = self
            .snapshot
            .teams
            .iter()
            .find(|t| t.id == team_id)
            .and_then(|t| {
                t.members
                    .iter()
                    .find(|m| m.workspace_id == workspace_id && m.pane_id == pane_id)
            })
            .cloned();
        let mut updated_member = existing_member.unwrap_or(TeamMember {
            id: String::new(),
            server_id,
            workspace_id,
            pane_id,
            alias: String::new(),
            role_label: String::new(),
            local_dirty: false,
            extra: Default::default(),
        });
        updated_member.alias = raw;
        self.active_modal = None;
        let client = self.client.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let res = runtime
                .spawn(async move { client.add_team_member(team_id, updated_member).await })
                .await;
            match res {
                Ok(Ok(updated_team)) => {
                    let _ = this.update(cx, |this, cx| {
                        if let Some(slot) = this
                            .snapshot
                            .teams
                            .iter_mut()
                            .find(|t| t.id == updated_team.id)
                        {
                            *slot = updated_team;
                        }
                        this.team_chat_error = None;
                        cx.notify();
                    });
                }
                Ok(Err(err)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.team_chat_error = Some(err.to_string());
                        cx.notify();
                    });
                }
                Err(err) => {
                    let _ = this.update(cx, |this, cx| {
                        this.team_chat_error = Some(format!("Rename alias failed: {err}"));
                        cx.notify();
                    });
                }
            }
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn render_rename_team_member_alias_modal(
        &self,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let loc = self.locale;
        let can_save = !self
            .rename_team_member_alias_input
            .read(cx)
            .value()
            .trim()
            .is_empty();
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(t(loc, TextKey::TeamRenameMemberAlias)),
                    )
                    .child(
                        Button::new("rename-team-member-alias-close")
                            .ghost()
                            .small()
                            .icon(IconName::Close)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_modal = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(Input::new(&self.rename_team_member_alias_input).small())
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("rename-team-member-alias-cancel")
                            .outline()
                            .small()
                            .label(t(loc, TextKey::ActionCancel))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_modal = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("rename-team-member-alias-confirm")
                            .primary()
                            .small()
                            .disabled(!can_save)
                            .label(t(loc, TextKey::ActionSave))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirm_rename_team_member_alias(cx);
                            })),
                    ),
            )
    }
}

/// A post refused for size (over the dispatch limit, too large for one Mesh frame, or too large
/// for the local IPC frame itself) gets an actionable localized hint; any other failure keeps
/// the original message.
fn team_chat_send_error(err: &tmate_client::ClientError, locale: tmate_i18n::Locale) -> String {
    use tmate_client::ClientError;
    let too_large = match err {
        ClientError::Remote { code, message } => {
            code == "payload_too_large" || message.contains("too large to replicate")
        }
        ClientError::Protocol(tmate_protocol::ProtocolError::FrameTooLarge(_)) => true,
        _ => false,
    };
    if too_large {
        return t(locale, TextKey::TeamChatMessageTooLarge).to_string();
    }
    err.to_string()
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_post_refused_for_size_shows_an_actionable_localized_hint() {
        use tmate_client::ClientError;
        use tmate_i18n::{Locale, TextKey, t};
        let frame = ClientError::Remote {
            code: "send_team_message".into(),
            message: "team_message tmsg-1 is too large to replicate (25165824 bytes)".into(),
        };
        let dispatch = ClientError::Remote {
            code: "payload_too_large".into(),
            message: "Dispatch payload exceeds maximum size of 65536 bytes".into(),
        };
        // Larger still: refused by the client before it reaches the daemon.
        let ipc = ClientError::Protocol(tmate_protocol::ProtocolError::FrameTooLarge(
            64 * 1024 * 1024,
        ));
        for err in [&frame, &dispatch, &ipc] {
            assert_eq!(
                super::team_chat_send_error(err, Locale::ZhCn),
                t(Locale::ZhCn, TextKey::TeamChatMessageTooLarge)
            );
            assert_eq!(
                super::team_chat_send_error(err, Locale::En),
                t(Locale::En, TextKey::TeamChatMessageTooLarge)
            );
        }
        let src = include_str!("team_chat.rs");
        let prod = &src[..src.find("#[cfg(test)]\nmod tests").unwrap()];
        assert!(
            prod.contains("this.team_chat_error = Some(team_chat_send_error(&err, this.locale));"),
            "the composer must show the mapped send error"
        );
        for other in [
            ClientError::Remote {
                code: "team_not_found".into(),
                message: "Team 'x' not found".into(),
            },
            ClientError::Protocol(tmate_protocol::ProtocolError::Eof),
        ] {
            assert_eq!(
                super::team_chat_send_error(&other, Locale::En),
                other.to_string()
            );
        }
    }

    use super::{
        AnchorStep, CHAT_AVATAR_PALETTE_LEN, ChatAvatar, ChatSide, TEAM_CHAT_MAX_PAGE,
        TEAM_CHAT_PAGE_SIZE, TeamChatHistory, atomic_mention_backspace_range, avatar_initials,
        avatar_palette_index, merge_latest_team_messages, prepend_older_team_messages,
        team_chat_anchor_index, team_chat_anchor_step, team_chat_near_bottom,
        team_chat_older_request, team_chat_rendered_anchor, team_message_avatar, team_message_side,
    };
    use std::time::{Duration, Instant};
    use tmate_domain::{TeamMessage, TeamMessageAuthor};

    fn msg(id: &str, at: i64) -> TeamMessage {
        TeamMessage {
            id: id.into(),
            team_id: "team-a".into(),
            created_at_ms: at,
            ..Default::default()
        }
    }

    fn ids(msgs: &[TeamMessage]) -> Vec<&str> {
        msgs.iter().map(|m| m.id.as_str()).collect()
    }

    #[test]
    fn switching_team_resets_paging_and_rejects_stale_responses() {
        let mut h = TeamChatHistory::default();
        assert!(h.switch_to(Some("team-a")));
        let gen_a = h.generation;
        h.initial_loaded = true;
        h.has_more = true;
        h.loading_older = true;
        assert!(!h.switch_to(Some("team-a")), "same Team keeps its pages");
        assert!(h.accepts("team-a", gen_a));

        assert!(h.switch_to(Some("team-b")));
        assert!(!h.accepts("team-a", gen_a));
        assert!(!h.initial_loaded && !h.has_more && !h.loading_older);
        // A -> B -> A: a response issued for the first visit of A is still stale.
        assert!(h.switch_to(Some("team-a")));
        assert!(!h.accepts("team-a", gen_a));
        assert!(h.accepts("team-a", h.generation));
    }

    #[test]
    fn older_pages_prefetch_only_near_top_once_and_while_history_remains() {
        let now = Instant::now();
        let mut h = TeamChatHistory::default();
        h.switch_to(Some("team-a"));
        assert!(
            !h.should_prefetch_older(0.0, now),
            "first page not loaded yet"
        );
        h.initial_loaded = true;
        h.has_more = true;
        assert!(h.should_prefetch_older(0.0, now));
        assert!(h.should_prefetch_older(599.0, now));
        assert!(!h.should_prefetch_older(10_000_000.0, now));
        h.loading_older = true;
        assert!(
            !h.should_prefetch_older(0.0, now),
            "never a second request in flight"
        );
        h.loading_older = false;
        h.has_more = false;
        assert!(
            !h.should_prefetch_older(0.0, now),
            "reached the oldest message"
        );
    }

    #[test]
    fn failed_older_page_backs_off_instead_of_retrying_every_frame() {
        let t0 = Instant::now();
        let mut h = TeamChatHistory::default();
        h.switch_to(Some("team-a"));
        h.latest_page_applied(true, false, TEAM_CHAT_PAGE_SIZE);
        h.loading_older = true;
        h.older_page_failed(t0);
        assert!(!h.loading_older && h.has_more);
        assert!(
            !h.should_prefetch_older(0.0, t0),
            "the next frame must not re-send the failed request"
        );
        assert!(!h.should_prefetch_older(0.0, t0 + Duration::from_millis(1_900)));
        assert!(h.should_prefetch_older(0.0, t0 + Duration::from_secs(2)));
        h.older_page_failed(t0);
        assert!(
            !h.should_prefetch_older(0.0, t0 + Duration::from_secs(3)),
            "backoff doubles"
        );
        assert!(h.should_prefetch_older(0.0, t0 + Duration::from_secs(4)));
        for _ in 0..20 {
            h.older_page_failed(t0);
        }
        assert!(
            h.should_prefetch_older(0.0, t0 + Duration::from_secs(60)),
            "capped"
        );
        h.older_page_loaded(true);
        assert!(
            h.should_prefetch_older(0.0, t0),
            "success clears the backoff"
        );
        h.older_page_failed(t0);
        h.switch_to(Some("team-b"));
        h.latest_page_applied(true, false, TEAM_CHAT_PAGE_SIZE);
        assert!(
            h.should_prefetch_older(0.0, t0),
            "another Team starts without backoff"
        );
    }

    /// Teams -> `jump_to_pane` (Sessions) while both pages are in flight: the Team and
    /// generation are unchanged, so the responses are still accepted, but nothing may
    /// surface while Team Chat is hidden.
    #[test]
    fn a_hidden_team_chat_stays_silent_for_late_responses() {
        let now = Instant::now();
        let mut h = TeamChatHistory::default();
        h.switch_to(Some("team-a"));
        h.latest_page_applied(true, false, TEAM_CHAT_PAGE_SIZE);
        h.loading_older = true;
        let before = h.clone();
        assert!(h.accepts_older("team-a", before.generation, before.older_epoch));
        h.older_page_discarded();
        assert!(!h.loading_older, "the in-flight request is settled");
        assert_eq!(
            TeamChatHistory {
                loading_older: true,
                ..h.clone()
            },
            before,
            "has_more, epoch and backoff are untouched by a discarded page"
        );
        assert!(
            h.should_prefetch_older(0.0, now),
            "paging resumes by itself once Team Chat is shown again"
        );

        let src: String = include_str!("team_chat.rs")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let prod = &src[..src.find("#[cfg(test)]modtests").unwrap_or(src.len())];
        let body = |sig: &str| -> &str {
            let start = prod.find(sig).expect("function exists") + sig.len();
            let rest = &prod[start..];
            let end = ["}pub(crate)fn", "}fn", "}///"]
                .iter()
                .filter_map(|k| rest.find(k))
                .min()
                .unwrap_or(rest.len());
            &rest[..end]
        };
        let latest = body("fnrefresh_active_team_messages(");
        let silent = latest
            .find("Ok(Err(_))|Err(_)ifthis.active_view!=ActiveView::TeamChat=>{return;}")
            .expect("a hidden Team Chat never raises the latest-page error banner");
        assert!(silent < latest.find("this.banner_message=").unwrap());
        let older = body("fnload_older_team_messages(");
        let hidden = older
            .find(
                "Ok(Ok(_))ifthis.active_view!=ActiveView::TeamChat=>{\
                 this.team_chat_history.older_page_discarded();return;}",
            )
            .expect("a hidden older page is settled and dropped");
        for side_effect in [
            ".older_page_loaded(",
            "prepend_older_team_messages(",
            ".keep_team_chat_anchor(",
            "cx.notify()",
        ] {
            assert!(
                hidden < older.find(side_effect).unwrap(),
                "no `{side_effect}` before the hidden-view check"
            );
        }
        let failed = body("fnolder_team_page_failed(");
        assert!(
            failed.contains("ifvisible{cx.notify();}") && !failed.contains("}));cx.notify();"),
            "a hidden older-page failure does not redraw"
        );
        let restore = body("fnrestore_team_chat_anchor_delta(");
        let check = restore
            .find("(app.active_view==ActiveView::TeamChat).then(")
            .expect("the pin frame callback checks visibility");
        for side_effect in ["scroll_to_top_of_item(", "set_offset(", "window.refresh()"] {
            assert!(check < restore.find(side_effect).unwrap());
        }
    }

    #[test]
    fn replacing_the_stream_drops_older_pages_in_flight() {
        let mut h = TeamChatHistory::default();
        h.switch_to(Some("team-a"));
        let generation = h.generation;
        h.latest_page_applied(true, false, TEAM_CHAT_PAGE_SIZE);
        let epoch = h.older_epoch;
        h.loading_older = true;
        h.latest_page_applied(false, false, 3);
        assert!(
            h.accepts_older("team-a", generation, epoch),
            "a stitched latest page keeps older pages valid"
        );
        h.latest_page_applied(false, true, TEAM_CHAT_PAGE_SIZE);
        assert!(
            !h.accepts_older("team-a", generation, epoch),
            "an older page of the discarded stream must not be prepended"
        );
        assert!(h.accepts("team-a", generation), "latest pages stay valid");
        assert!(!h.loading_older && h.has_more);
        assert!(h.accepts_older("team-a", generation, h.older_epoch));
    }

    #[test]
    fn latest_page_merges_without_dropping_loaded_older_pages() {
        let mut loaded = vec![msg("m1", 10), msg("m2", 20), msg("m3", 30)];
        let mut edited = msg("m3", 30);
        edited.body = "edited".into();
        let (new_tail, replaced) =
            merge_latest_team_messages(&mut loaded, vec![msg("m2", 20), edited, msg("m4", 40)], 3);
        assert!(new_tail && !replaced);
        assert_eq!(ids(&loaded), ["m1", "m2", "m3", "m4"]);
        assert_eq!(loaded[2].body, "edited");

        let (new_tail, _) = merge_latest_team_messages(&mut loaded, vec![msg("m4", 40)], 3);
        assert!(!new_tail, "nothing new: keep the reader's scroll position");
    }

    #[test]
    fn latest_page_that_cannot_be_stitched_replaces_the_stream() {
        let mut loaded = vec![msg("m1", 10), msg("m2", 20)];
        let page = vec![msg("m7", 70), msg("m8", 80), msg("m9", 90)];
        let (_, replaced) = merge_latest_team_messages(&mut loaded, page, 3);
        assert!(
            replaced,
            "a full page newer than everything loaded leaves a gap"
        );
        assert_eq!(ids(&loaded), ["m7", "m8", "m9"]);
    }

    #[test]
    fn older_page_prepends_dedups_and_reports_more_history() {
        let mut loaded = vec![msg("m3", 30), msg("m4", 40)];
        assert_eq!(
            team_chat_older_request(&loaded),
            Some((31, 1 + TEAM_CHAT_PAGE_SIZE))
        );
        // The inclusive cursor re-fetches the boundary message; it must not duplicate.
        let (added, has_more) = prepend_older_team_messages(
            &mut loaded,
            vec![msg("m1", 10), msg("m2", 20), msg("m3", 30)],
            3,
        );
        assert_eq!((added, has_more), (2, true));
        assert_eq!(ids(&loaded), ["m1", "m2", "m3", "m4"]);

        let (added, has_more) = prepend_older_team_messages(&mut loaded, vec![msg("m0", 5)], 3);
        assert_eq!((added, has_more), (1, false), "short page: reached the top");
        let (added, has_more) = prepend_older_team_messages(
            &mut loaded,
            vec![msg("m0", 5), msg("m1", 10), msg("m2", 20)],
            3,
        );
        assert_eq!((added, has_more), (0, false), "all duplicates: stop paging");
        assert_eq!(ids(&loaded), ["m0", "m1", "m2", "m3", "m4"]);
    }

    /// Mirrors `Store::list_team_messages`: `created_at < before`, newest
    /// `(created_at, id)` first, capped at 500, returned oldest first.
    fn daemon_page(all: &[TeamMessage], before: Option<i64>, limit: usize) -> Vec<TeamMessage> {
        let mut rows: Vec<TeamMessage> = all
            .iter()
            .filter(|m| before.is_none_or(|b| m.created_at_ms < b))
            .cloned()
            .collect();
        rows.sort_by(|a, b| (b.created_at_ms, &b.id).cmp(&(a.created_at_ms, &a.id)));
        rows.truncate(limit.clamp(1, TEAM_CHAT_MAX_PAGE));
        rows.reverse();
        rows
    }

    fn page_to_the_top(all: &[TeamMessage]) -> Vec<TeamMessage> {
        let mut loaded = daemon_page(all, None, TEAM_CHAT_PAGE_SIZE);
        let mut has_more = loaded.len() >= TEAM_CHAT_PAGE_SIZE;
        let mut requests = 0;
        while has_more {
            requests += 1;
            assert!(requests < 100, "paging must terminate");
            let (before, limit) = team_chat_older_request(&loaded).unwrap();
            let page = daemon_page(all, Some(before), limit);
            has_more = prepend_older_team_messages(&mut loaded, page, limit).1;
        }
        loaded
    }

    #[test]
    fn paging_crosses_a_millisecond_holding_more_than_a_page() {
        // 250 messages in one millisecond between older and newer ones.
        let mut all: Vec<TeamMessage> = (0..5).map(|i| msg(&format!("a{i}"), 10 + i)).collect();
        all.extend((0..250).map(|i| msg(&format!("b{i:03}"), 100)));
        all.extend((0..3).map(|i| msg(&format!("c{i}"), 200 + i)));
        let loaded = page_to_the_top(&all);
        assert_eq!(loaded.len(), all.len(), "no message may be skipped");
        let mut want = all.clone();
        want.sort_by(|a, b| (a.created_at_ms, &a.id).cmp(&(b.created_at_ms, &b.id)));
        assert_eq!(ids(&loaded), ids(&want));
    }

    #[test]
    fn paging_steps_past_a_millisecond_beyond_the_daemon_page_cap() {
        let mut all: Vec<TeamMessage> = (0..5).map(|i| msg(&format!("a{i}"), 10 + i)).collect();
        all.extend((0..600).map(|i| msg(&format!("b{i:03}"), 100)));
        let loaded = page_to_the_top(&all);
        assert_eq!(
            ids(&loaded[..5]),
            ["a0", "a1", "a2", "a3", "a4"],
            "earlier milliseconds stay reachable"
        );
        assert_eq!(loaded.len(), 5 + TEAM_CHAT_MAX_PAGE);
    }

    #[test]
    fn backoff_expiry_retries_only_for_the_same_stream_still_at_the_top() {
        let t0 = Instant::now();
        let mut h = TeamChatHistory::default();
        h.switch_to(Some("team-a"));
        h.latest_page_applied(true, false, TEAM_CHAT_PAGE_SIZE);
        let (generation, epoch) = (h.generation, h.older_epoch);
        h.loading_older = true;
        let delay = h.older_page_failed(t0);
        assert_eq!(
            delay,
            Duration::from_secs(2),
            "wake-up fires with the backoff"
        );
        assert!(!h.older_retry_due(true, "team-a", generation, epoch, 0.0, t0));
        assert!(
            h.older_retry_due(true, "team-a", generation, epoch, 0.0, t0 + delay),
            "an idle reader at the top retries once the backoff expires"
        );
        assert!(
            !h.older_retry_due(true, "team-a", generation, epoch, 10_000.0, t0 + delay),
            "the reader scrolled away: wait for the next approach to the top"
        );
        assert!(
            !h.older_retry_due(false, "team-a", generation, epoch, 0.0, t0 + delay),
            "Team Chat hidden (Sessions / Settings): no background older-page request"
        );
        assert!(!h.older_retry_due(true, "team-b", generation, epoch, 0.0, t0 + delay));
        h.loading_older = true;
        assert!(
            !h.older_retry_due(true, "team-a", generation, epoch, 0.0, t0 + delay),
            "a request already in flight is never duplicated"
        );
        h.loading_older = false;
        assert_eq!(h.older_page_failed(t0), Duration::from_secs(4));
        h.latest_page_applied(false, true, TEAM_CHAT_PAGE_SIZE);
        assert!(
            !h.older_retry_due(true, "team-a", generation, epoch, 0.0, t0 + delay * 4),
            "a replaced stream invalidates the armed wake-up"
        );
        h.switch_to(Some("team-b"));
        assert!(!h.older_retry_due(
            true,
            "team-a",
            generation,
            h.older_epoch,
            0.0,
            t0 + delay * 4
        ));
    }

    #[test]
    fn same_millisecond_insertions_keep_the_anchor_by_stable_id() {
        // Loaded `b, d` in one millisecond; the reader's top message is `b`.
        let mut loaded = vec![msg("b", 100), msg("d", 100)];
        let (anchor_ix, anchor_id) = (0, loaded[0].id.clone());
        // The older page (`before = 101`) brings back a late `c` of the same
        // millisecond together with `a`; `c` sorts after the anchor.
        let (added, _) =
            prepend_older_team_messages(&mut loaded, vec![msg("a", 100), msg("c", 100)], 101);
        assert_eq!(ids(&loaded), ["a", "b", "c", "d"]);
        assert_eq!(loaded[anchor_ix + added].id, "c", "index + added drifts");
        let ix = team_chat_anchor_index(&loaded, &anchor_id).unwrap();
        assert_eq!(loaded[ix].id, "b");

        // While the layout settles, a latest page merges `c2` before the old pin.
        let mut loaded = vec![msg("b", 100), msg("d", 100)];
        let anchor_id = "d".to_string();
        prepend_older_team_messages(&mut loaded, vec![msg("a", 90)], 101);
        let pinned = team_chat_anchor_index(&loaded, &anchor_id).unwrap();
        merge_latest_team_messages(&mut loaded, vec![msg("c2", 100), msg("d", 100)], 100);
        assert_eq!(ids(&loaded), ["a", "b", "c2", "d"]);
        let ix = team_chat_anchor_index(&loaded, &anchor_id).unwrap();
        assert_ne!(ix, pinned, "the retry must re-resolve the anchor");
        assert_eq!(loaded[ix].id, "d");
        assert_eq!(team_chat_anchor_index(&loaded, "gone"), None);
    }

    #[test]
    fn anchor_offset_waits_for_the_layout_that_pins_the_anchor_to_the_top() {
        // Frame N+1 runs before prepaint: the handle still has the pre-prepend layout,
        // and the same frame's `scroll_to_top_of_item` would overwrite any offset.
        assert_eq!(
            team_chat_anchor_step(12, 12, (2, -30.0), 0),
            AnchorStep::Wait
        );
        assert_eq!(
            team_chat_anchor_step(12, 12, (12, 0.0), 1),
            AnchorStep::Apply
        );
        assert_eq!(
            team_chat_anchor_step(12, 12, (12, -30.0), 1),
            AnchorStep::Wait
        );
        assert_eq!(
            team_chat_anchor_step(12, 12, (7, 0.0), 4),
            AnchorStep::GiveUp
        );
    }

    #[test]
    fn a_re_sent_pin_waits_for_its_own_prepaint_before_applying() {
        // The anchor moved from 11 to 12 and the pin is re-sent this frame. The handle
        // still reports the old layout (which may coincidentally match), so applying
        // now would be overwritten by the re-sent pin in this frame's prepaint.
        assert_eq!(
            team_chat_anchor_step(12, 11, (12, 0.0), 1),
            AnchorStep::Wait
        );
        assert_eq!(
            team_chat_anchor_step(12, 12, (12, 0.0), 2),
            AnchorStep::Apply
        );
        assert_eq!(
            team_chat_anchor_step(12, 11, (12, 0.0), 4),
            AnchorStep::GiveUp
        );
    }

    #[test]
    fn older_page_anchors_on_the_last_painted_frame_not_the_unpainted_stream() {
        // Last painted frame: `b, d`, the reader's top item is `d` (layout index 1).
        let mut loaded = vec![msg("b", 100), msg("d", 100)];
        let rendered: Vec<String> = loaded.iter().map(|m| m.id.clone()).collect();
        let top_ix = 1;
        // A latest page merges a late `c` before the next paint ...
        merge_latest_team_messages(&mut loaded, vec![msg("c", 100), msg("d", 100)], 100);
        assert_eq!(ids(&loaded), ["b", "c", "d"]);
        assert_eq!(
            loaded[top_ix].id, "c",
            "the unpainted stream would mis-anchor"
        );
        // ... then the older page returns `a`.
        let anchor_id = team_chat_rendered_anchor(&rendered, top_ix).unwrap();
        assert_eq!(anchor_id, "d");
        prepend_older_team_messages(&mut loaded, vec![msg("a", 90)], 101);
        let ix = team_chat_anchor_index(&loaded, &anchor_id).unwrap();
        assert_eq!(loaded[ix].id, "d");
        assert_eq!(team_chat_rendered_anchor(&rendered, 5), None);
    }

    #[test]
    fn new_messages_follow_the_bottom_only_when_the_reader_is_there() {
        assert!(team_chat_near_bottom(-1000.0, 1000.0));
        assert!(team_chat_near_bottom(-950.0, 1000.0));
        assert!(!team_chat_near_bottom(-200.0, 1000.0));
        assert!(
            team_chat_near_bottom(0.0, 0.0),
            "content shorter than the viewport"
        );
    }

    #[test]
    fn team_chat_paging_never_blocks_or_fetches_inside_render() {
        let src: String = include_str!("team_chat.rs")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let prod = &src[..src.find("#[cfg(test)]modtests").unwrap_or(src.len())];
        let body = |sig: &str| -> &str {
            let start = prod.find(sig).expect("function exists") + sig.len();
            let rest = &prod[start..];
            let end = ["}pub(crate)fn", "}fn", "}///"]
                .iter()
                .filter_map(|k| rest.find(k))
                .min()
                .unwrap_or(rest.len());
            &rest[..end]
        };
        let render = body("fnrender_team_chat_view(");
        for banned in [
            "block_on(",
            "list_team_messages(",
            ".spawn(",
            "refresh_sync(",
        ] {
            assert!(
                !render.contains(banned),
                "render_team_chat_view must not call `{banned}`"
            );
        }
        assert!(
            render.contains("cx.defer_in("),
            "older pages are requested outside render"
        );
        assert!(render.contains(".vertical_scrollbar(&self.team_chat_scroll_handle)"));
        let latest = body("fnrefresh_active_team_messages(");
        let guard = latest
            .find(".accepts(&team_id,generation)")
            .expect("latest page checks the Team");
        assert!(
            latest.find("matchres{").is_some_and(|m| guard < m),
            "latest-page errors are also dropped for a stale Team"
        );
        let older = body("fnload_older_team_messages(");
        assert!(older.contains(".accepts_older(&team_id,generation,epoch)"));
        assert!(!older.contains("anchor_ix+added"), "anchor by stable id");
        assert!(older.contains(
            "team_chat_rendered_anchor(&this.team_chat_rendered_ids.borrow(),anchor_ix)"
        ));
        assert!(
            !older.contains("team_messages.get(anchor_ix)"),
            "layout indices refer to the painted frame"
        );
        assert!(
            older.starts_with("&mutself,window:&mutWindow,cx:&mutContext<Self>){ifself.active_view!=ActiveView::TeamChat{return;}"),
            "no older-page request while Team Chat is hidden"
        );
        assert!(render.contains("self.team_chat_rendered_ids.borrow_mut()"));
        assert_eq!(
            older.matches(".older_team_page_failed(").count(),
            2,
            "every older-page failure backs off"
        );
        let failed = body("fnolder_team_page_failed(");
        assert!(failed.contains(".older_page_failed("));
        assert!(
            failed.contains("self.team_chat_older_retry_task=Some(cx.spawn_in(")
                && failed.contains(".timer(delay).await"),
            "the backoff expiry wakes an idle reader (one replaceable timer)"
        );
        assert!(failed.contains(
            ".older_retry_due(this.active_view==ActiveView::TeamChat,&team_id,generation,epoch,"
        ));
        assert!(
            failed.contains("letvisible=self.active_view==ActiveView::TeamChat;")
                && failed.contains("ifvisible{self.banner_message=Some(err);}"),
            "a hidden Team Chat never raises the global error banner"
        );
        let restore = body("fnrestore_team_chat_anchor_delta(");
        assert!(restore.contains("team_chat_anchor_step("));
        assert!(restore.contains("team_chat_anchor_index(&app.team_messages,&anchor_id)"));
        assert!(
            restore.contains("ifix!=pinned_ix{handle.scroll_to_top_of_item(ix);}"),
            "a shifted anchor is re-pinned by id while the layout settles"
        );
        let keep = body("fnkeep_team_chat_anchor(");
        assert!(!keep.contains("on_next_frame("));
        assert!(keep.contains("team_chat_anchor_index(&self.team_messages,&anchor_id)"));
        for f in [
            "fnload_older_team_messages(",
            "fnrefresh_active_team_messages(",
        ] {
            let body = body(f);
            assert!(
                !body.contains("block_on("),
                "{f} must not block the UI thread"
            );
            assert!(
                body.contains("runtime.spawn(asyncmove"),
                "{f} fetches on the runtime"
            );
            assert!(
                body.contains("(&team_id,generation"),
                "{f} drops stale-Team replies"
            );
        }
    }

    #[test]
    fn own_messages_sit_right_and_every_other_author_left() {
        assert_eq!(team_message_side(&TeamMessageAuthor::User), ChatSide::Right);
        assert_eq!(
            team_message_side(&TeamMessageAuthor::System),
            ChatSide::Left
        );
        let member = TeamMessageAuthor::Member {
            server_id: "bmg-dev".into(),
            pane_id: "pane-1".into(),
            label: "dev-win".into(),
        };
        assert_eq!(team_message_side(&member), ChatSide::Left);
    }

    #[test]
    fn member_avatars_are_stable_per_alias() {
        assert_eq!(avatar_initials("dev-win"), "DW");
        assert_eq!(avatar_initials("lead"), "L");
        assert_eq!(avatar_initials("codex_review.bot"), "CR");
        assert_eq!(avatar_initials("中文 成员"), "中成");
        assert_eq!(avatar_initials("--"), "?");

        let member = |server: &str, pane: &str, label: &str| TeamMessageAuthor::Member {
            server_id: server.into(),
            pane_id: pane.into(),
            label: label.into(),
        };
        // The same alias looks the same from any server / pane; an unlabeled member
        // falls back to its pane id.
        assert_eq!(
            team_message_avatar(&member("local", "pane-1", "dev-win")),
            team_message_avatar(&member("bmg-dev", "pane-9", "dev-win")),
        );
        assert_eq!(
            team_message_avatar(&member("local", "pane-abc", "")),
            ChatAvatar::Member {
                initials: "PA".into(),
                palette: avatar_palette_index("pane-abc"),
            }
        );
        assert_eq!(
            team_message_avatar(&TeamMessageAuthor::User),
            ChatAvatar::User
        );
        assert_eq!(
            team_message_avatar(&TeamMessageAuthor::System),
            ChatAvatar::System
        );

        // Pinned slots: colors must not reshuffle between releases.
        let slots: Vec<usize> = ["lead", "dev-win", "dev-linux", "review"]
            .iter()
            .map(|k| avatar_palette_index(k))
            .collect();
        assert!(slots.iter().all(|&i| i < CHAT_AVATAR_PALETTE_LEN));
        assert_eq!(slots, [2, 1, 3, 2]);
    }

    #[test]
    fn dispatch_card_has_no_interrupt_or_ctrl_c_controls() {
        let src = include_str!("team_chat.rs");
        let body = src
            .split("fn render_dispatch_card(")
            .nth(1)
            .and_then(|rest| rest.split("#[cfg(test)]").next())
            .expect("render_dispatch_card body");
        assert!(
            !body.contains("TeamInterruptDispatch") && !body.contains("send_ctrl_c: true"),
            "Dispatch card must not render Interrupt / Ctrl-C controls (users interrupt directly in the target pane)"
        );
    }

    #[test]
    fn atomic_backspace_deletes_completed_mentions() {
        let known = vec!["@all".to_string(), "@local/teammate".to_string()];

        assert_eq!(
            atomic_mention_backspace_range("@all ", 5, &known),
            Some(0..5)
        );
        assert_eq!(
            atomic_mention_backspace_range("@all", 4, &known),
            Some(0..4)
        );
        assert_eq!(
            atomic_mention_backspace_range("hi @local/teammate ", 19, &known),
            Some(3..19)
        );
        assert_eq!(
            atomic_mention_backspace_range("hi @local/teammate check", 19, &known),
            Some(3..19)
        );
        // Partial unknown mention mid-typing should backspace char-by-char.
        assert_eq!(atomic_mention_backspace_range("@loca", 5, &known), None);
        // Bare `@` should backspace normally.
        assert_eq!(atomic_mention_backspace_range("@", 1, &known), None);
        // Email address should not be treated as a mention.
        assert_eq!(atomic_mention_backspace_range("foo@bar ", 8, &known), None);
    }

    #[::core::prelude::v1::test]
    fn running_dispatch_animation_stops_after_10_minutes_quiet() {
        use super::{
            DISPATCH_RUNNING_ANIM_QUIET_CAP_MS, Dispatch, DispatchStatus,
            dispatch_is_actively_animating,
        };
        let now_ms = 1_700_000_000_000i64;
        let mut d = Dispatch {
            id: "dsp-anim-1".into(),
            status: DispatchStatus::Running,
            started_at_ms: now_ms - 60_000,
            last_activity_ms: Some(now_ms - 5 * 60 * 1000),
            ..Default::default()
        };
        assert!(dispatch_is_actively_animating(&d, now_ms));

        // Exactly at 10m boundary: still animating.
        d.last_activity_ms = Some(now_ms - DISPATCH_RUNNING_ANIM_QUIET_CAP_MS);
        assert!(dispatch_is_actively_animating(&d, now_ms));

        // Past 10m quiet: stop 80ms tick (0 idle CPU for zombie/stale Running cards).
        d.last_activity_ms = Some(now_ms - DISPATCH_RUNNING_ANIM_QUIET_CAP_MS - 1);
        assert!(!dispatch_is_actively_animating(&d, now_ms));

        // Non-Running statuses never animate.
        d.status = DispatchStatus::Done;
        d.last_activity_ms = Some(now_ms);
        assert!(!dispatch_is_actively_animating(&d, now_ms));
    }
}
