//! Teams & Team Chat UI:
//! - Team header with clickable `@alias` member pills, inline `+ Add Workspace` picker, and Delete Team
//! - Scrollable message stream with live Dispatch Cards (`Queued` / `Running` / `Done` / `Failed` / `Cancelled`)
//! - Collapsible ANSI-cleaned output excerpts, `Open Pane`, `Cancel`, and `Interrupt & Send`
//! - Composer bar with clickable `@all` / `@member` quick-mention chips (dimmed when offline)

use crate::gpui::prelude::FluentBuilder as _;
use crate::{ActiveModal, ActiveView, TmateApp};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::Input,
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit::*;
use tmate_domain::{
    DispatchStatus, SessionStatus, Team, TeamDispatch, TeamMember, TeamMessage, TeamMessageAuthor,
    new_id,
};
use tmate_i18n::{TextKey, t};

impl TmateApp {
    pub(crate) fn open_team_chat(&mut self, team_id: String, cx: &mut Context<Self>) {
        self.active_team_id = Some(team_id.clone());
        self.active_view = ActiveView::TeamChat;
        self.team_add_member_picker_open = false;
        self.refresh_active_team_messages(cx);
        cx.notify();
    }

    pub(crate) fn refresh_active_team_messages(&mut self, cx: &mut Context<Self>) {
        let Some(team_id) = self.active_team_id.clone() else {
            self.team_messages.clear();
            return;
        };
        let client = self.client.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let res = runtime
                .spawn(async move { client.list_team_messages(team_id, Some(100), None).await })
                .await;
            if let Ok(Ok(msgs)) = res {
                let _ = this.update(cx, |this, cx| {
                    this.team_messages = msgs;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(crate) fn send_team_chat_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(team_id) = self.active_team_id.clone() else {
            return;
        };
        let body = self.team_chat_input.read(cx).value().to_string();
        let trimmed = body.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        self.team_chat_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));

        let client = self.client.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let res = runtime
                .spawn(async move {
                    client
                        .send_team_message(team_id, trimmed, Vec::new(), None, None, 0)
                        .await
                })
                .await;
            if let Ok(Ok(msg)) = res {
                let _ = this.update(cx, |this, cx| {
                    if !this.team_messages.iter().any(|m| m.id == msg.id) {
                        this.team_messages.push(msg);
                    }
                    this.refresh_active_team_messages(cx);
                    cx.notify();
                });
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
        let next = if cur.is_empty() || cur.ends_with(' ') {
            format!("{cur}{token} ")
        } else {
            format!("{cur} {token} ")
        };
        self.team_chat_input
            .update(cx, |inp, cx| inp.set_value(next, window, cx));
        cx.notify();
    }

    pub(crate) fn create_team_from_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.team_new_name_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            return;
        }
        self.team_new_name_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        self.active_modal = None;

        let client = self.client.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let res = runtime
                .spawn(async move { client.create_team(name, String::new(), Vec::new()).await })
                .await;
            if let Ok(Ok(team)) = res {
                let _ = this.update(cx, |this, cx| {
                    let id = team.id.clone();
                    this.snapshot.teams.push(team);
                    this.open_team_chat(id, cx);
                    this.refresh_sync();
                });
            }
        })
        .detach();
    }

    pub(crate) fn add_workspace_to_active_team(
        &mut self,
        server_id: String,
        workspace_id: String,
        alias: String,
        cx: &mut Context<Self>,
    ) {
        let Some(team_id) = self.active_team_id.clone() else {
            return;
        };
        self.team_add_member_picker_open = false;
        let member = TeamMember {
            id: new_id("tm"),
            server_id,
            workspace_id,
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
            if let Ok(Ok(updated)) = res {
                let _ = this.update(cx, |this, cx| {
                    if let Some(slot) = this.snapshot.teams.iter_mut().find(|t| t.id == updated.id)
                    {
                        *slot = updated;
                    }
                    this.refresh_sync();
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(crate) fn remove_workspace_from_active_team(
        &mut self,
        workspace_id: String,
        cx: &mut Context<Self>,
    ) {
        let Some(team_id) = self.active_team_id.clone() else {
            return;
        };
        let client = self.client.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let res = runtime
                .spawn(async move { client.remove_team_member(team_id, workspace_id).await })
                .await;
            if let Ok(Ok(updated)) = res {
                let _ = this.update(cx, |this, cx| {
                    if let Some(slot) = this.snapshot.teams.iter_mut().find(|t| t.id == updated.id)
                    {
                        *slot = updated;
                    }
                    this.refresh_sync();
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(crate) fn delete_active_team(&mut self, cx: &mut Context<Self>) {
        let Some(team_id) = self.active_team_id.clone() else {
            return;
        };
        self.active_team_id = None;
        self.team_messages.clear();
        self.active_view = ActiveView::Sessions;

        let client = self.client.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let _ = runtime
                .spawn(async move { client.delete_team(team_id).await })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.refresh_sync();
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
            let _ = runtime
                .spawn(async move {
                    client
                        .cancel_team_dispatch(dispatch_id, interrupt_and_send)
                        .await
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.refresh_active_team_messages(cx);
            });
        })
        .detach();
    }

    pub(crate) fn jump_to_session_pane(&mut self, session_id: String, cx: &mut Context<Self>) {
        if let Some(sess) = self
            .snapshot
            .sessions
            .iter()
            .find(|s| s.id == session_id)
            .cloned()
        {
            self.selected_session_id = Some(sess.id);
            self.active_view = ActiveView::Sessions;
            self.refresh_workspace_inspector();
            cx.notify();
        }
    }

    pub(crate) fn render_create_team_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_base()
                            .font_semibold()
                            .child(t(loc, TextKey::NewTeam)),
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
            .child(Input::new(&self.team_new_name_input).small())
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel-create-team")
                            .ghost()
                            .small()
                            .label(t(loc, TextKey::TeamCancelDispatch))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_modal = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("confirm-create-team")
                            .primary()
                            .small()
                            .label(t(loc, TextKey::NewTeam))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.create_team_from_modal(window, cx);
                            })),
                    ),
            )
    }

    pub(crate) fn render_team_chat_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let team: Option<Team> = self
            .active_team_id
            .as_ref()
            .and_then(|id| self.snapshot.teams.iter().find(|tm| &tm.id == id))
            .cloned()
            .or_else(|| self.snapshot.teams.first().cloned());

        let Some(team) = team else {
            return v_flex()
                .flex_1()
                .h_full()
                .items_center()
                .justify_center()
                .gap_3()
                .p_6()
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(t(loc, TextKey::TeamChatEmpty)),
                )
                .child(
                    Button::new("empty-new-team-btn")
                        .primary()
                        .small()
                        .icon(IconName::Plus)
                        .label(t(loc, TextKey::NewTeam))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.active_modal = Some(ActiveModal::CreateTeam);
                            cx.notify();
                        })),
                )
                .into_any_element();
        };

        // Header + member pills
        let mut member_pills = h_flex().flex_wrap().items_center().gap_1p5();
        for member in &team.members {
            let live_sess = self
                .snapshot
                .sessions
                .iter()
                .filter(|s| {
                    matches!(s.status, SessionStatus::Running | SessionStatus::Starting)
                        && s.workspace_key() == member.workspace_id
                })
                .max_by_key(|s| s.updated_at);
            let is_live = live_sess.is_some();
            let ws_label = if !member.alias.is_empty() {
                member.alias.clone()
            } else {
                self.snapshot
                    .workspaces
                    .iter()
                    .find(|w| w.id == member.workspace_id)
                    .map(|w| w.name.clone())
                    .unwrap_or_else(|| member.workspace_id.clone())
            };
            let srv_label = self.server_display_label(&member.server_id);
            let jump_sid = live_sess.map(|s| s.id.clone());
            let rm_ws_id = member.workspace_id.clone();

            member_pills = member_pills.child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .bg(cx.theme().secondary)
                    .border_1()
                    .border_color(cx.theme().border)
                    .opacity(if is_live { 1.0 } else { 0.55 })
                    .child(div().size(px(6.0)).rounded_full().bg(if is_live {
                        cx.theme().primary
                    } else {
                        cx.theme().muted_foreground
                    }))
                    .child(
                        div()
                            .id(gpui::SharedString::from(format!(
                                "team-pill-jump-{}",
                                member.id
                            )))
                            .text_xs()
                            .font_medium()
                            .child(format!("@{ws_label} · {srv_label}"))
                            .when_some(jump_sid, |el, sid| {
                                el.on_click(cx.listener(move |this, _, _, cx| {
                                    this.jump_to_session_pane(sid.clone(), cx);
                                }))
                            }),
                    )
                    .child(
                        Button::new(gpui::SharedString::from(format!(
                            "team-pill-rm-{}",
                            member.id
                        )))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.remove_workspace_from_active_team(rm_ws_id.clone(), cx);
                        })),
                    ),
            );
        }

        // Inline "+ Add Workspace" picker when toggled open
        let add_picker = if self.team_add_member_picker_open {
            let mut candidates: Vec<(String, String, String)> = Vec::new();
            let mut seen_ws = std::collections::BTreeSet::new();
            for sess in &self.snapshot.sessions {
                if !matches!(
                    sess.status,
                    SessionStatus::Running | SessionStatus::Starting
                ) {
                    continue;
                }
                let ws_key = sess.workspace_key().to_string();
                if team.members.iter().any(|m| m.workspace_id == ws_key) {
                    continue;
                }
                if seen_ws.insert(ws_key.clone()) {
                    candidates.push((sess.server_id.clone(), ws_key, sess.workspace_name.clone()));
                }
            }
            let mut row = h_flex()
                .flex_wrap()
                .gap_1p5()
                .px_4()
                .py_2()
                .bg(cx.theme().secondary)
                .border_b_1()
                .border_color(cx.theme().border);
            if candidates.is_empty() {
                row = row.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("No additional active workspaces available."),
                );
            } else {
                for (idx, (srv_id, ws_id, ws_name)) in candidates.into_iter().enumerate() {
                    let srv_label = self.server_display_label(&srv_id);
                    let alias = ws_name.clone();
                    row = row.child(
                        Button::new(gpui::SharedString::from(format!("team-add-cand-{idx}")))
                            .outline()
                            .xsmall()
                            .icon(IconName::Plus)
                            .label(format!("{ws_name} ({srv_label})"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.add_workspace_to_active_team(
                                    srv_id.clone(),
                                    ws_id.clone(),
                                    alias.clone(),
                                    cx,
                                );
                            })),
                    );
                }
            }
            Some(row)
        } else {
            None
        };

        // Message stream
        let mut stream = v_flex()
            .flex_1()
            .min_h_0()
            .px_4()
            .pr_5()
            .py_3()
            .gap_3()
            .overflow_y_scrollbar();

        if self.team_messages.is_empty() {
            stream = stream.child(
                div()
                    .py_8()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::TeamChatEmpty)),
            );
        } else {
            for msg in &self.team_messages {
                stream = stream.child(self.render_team_message_card(msg, cx));
            }
        }

        // Quick @mention chips above composer (live = crisp, offline = dimmed)
        let mut mention_chips = h_flex().flex_wrap().items_center().gap_1();
        mention_chips = mention_chips.child(
            Button::new("mention-chip-all")
                .ghost()
                .xsmall()
                .label("@all")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.insert_team_mention("@all", window, cx);
                })),
        );
        for (idx, m) in team.members.iter().enumerate() {
            let is_live = self.snapshot.sessions.iter().any(|s| {
                matches!(s.status, SessionStatus::Running | SessionStatus::Starting)
                    && s.workspace_key() == m.workspace_id
            });
            let alias = if !m.alias.is_empty() {
                m.alias.clone()
            } else {
                self.snapshot
                    .workspaces
                    .iter()
                    .find(|w| w.id == m.workspace_id)
                    .map(|w| w.name.clone())
                    .unwrap_or_else(|| m.workspace_id.clone())
            };
            let tok = format!("@{alias}");
            let tok_click = tok.clone();
            mention_chips = mention_chips.child(
                Button::new(gpui::SharedString::from(format!("mention-chip-{idx}")))
                    .ghost()
                    .xsmall()
                    .disabled(!is_live)
                    .label(tok)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.insert_team_mention(&tok_click, window, cx);
                    })),
            );
        }

        v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .bg(cx.theme().background)
            // Top bar
            .child(
                v_flex()
                    .px_4()
                    .py_3()
                    .gap_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Icon::new(gpui_kit::assets::IconName::Link2)
                                            .size(px(15.0))
                                            .text_color(cx.theme().primary),
                                    )
                                    .child(
                                        div().text_base().font_semibold().child(team.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(format!(
                                                "{} {}",
                                                team.members.len(),
                                                t(loc, TextKey::TeamMembers)
                                            )),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        Button::new("team-add-member-toggle")
                                            .outline()
                                            .xsmall()
                                            .icon(IconName::Plus)
                                            .label(t(loc, TextKey::TeamAddMember))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.team_add_member_picker_open =
                                                    !this.team_add_member_picker_open;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("team-delete-btn")
                                            .ghost()
                                            .xsmall()
                                            .label(t(loc, TextKey::TeamDelete))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.delete_active_team(cx);
                                            })),
                                    ),
                            ),
                    )
                    .child(member_pills),
            )
            .children(add_picker)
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
                    .child(mention_chips)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&self.team_chat_input).small()),
                            )
                            .child(
                                Button::new("team-chat-send-btn")
                                    .primary()
                                    .small()
                                    .label(t(loc, TextKey::TeamSend))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.send_team_chat_message(window, cx);
                                    })),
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
        let author_label = match &msg.author {
            TeamMessageAuthor::User => "You".to_string(),
            TeamMessageAuthor::Member { label, .. } => format!("@{label}"),
            TeamMessageAuthor::System => "System".to_string(),
        };
        let mut card = v_flex()
            .p_3()
            .gap_2()
            .rounded_lg()
            .bg(cx.theme().sidebar)
            .border_1()
            .border_color(cx.theme().border)
            .child(
                h_flex().items_center().justify_between().child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(cx.theme().primary)
                        .child(author_label),
                ),
            )
            .child(div().text_sm().child(msg.body.clone()));

        for dispatch in &msg.dispatches {
            card = card.child(self.render_dispatch_card(dispatch, cx));
        }
        card
    }

    fn render_dispatch_card(
        &self,
        dispatch: &TeamDispatch,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let loc = self.locale;
        let (status_label, status_color) = match dispatch.status {
            DispatchStatus::Queued => (
                t(loc, TextKey::TeamDispatchQueued),
                cx.theme().muted_foreground,
            ),
            DispatchStatus::Running => (t(loc, TextKey::TeamDispatchRunning), cx.theme().primary),
            DispatchStatus::Done => (t(loc, TextKey::TeamDispatchDone), cx.theme().primary),
            DispatchStatus::Failed => (t(loc, TextKey::TeamDispatchFailed), cx.theme().danger),
            DispatchStatus::Cancelled => (
                t(loc, TextKey::TeamDispatchCancelled),
                cx.theme().muted_foreground,
            ),
        };
        let target_label = match &dispatch.target {
            tmate_domain::MentionTarget::All => "@all".to_string(),
            tmate_domain::MentionTarget::Workspace { label, .. }
            | tmate_domain::MentionTarget::Tab { label, .. }
            | tmate_domain::MentionTarget::Pane { label, .. } => label.clone(),
        };
        let srv_label = self.server_display_label(&dispatch.resolved_server_id);
        let is_active = matches!(
            dispatch.status,
            DispatchStatus::Queued | DispatchStatus::Running
        );
        let has_output = !dispatch.output_excerpt.trim().is_empty();
        let is_expanded = self.expanded_dispatch_ids.contains(&dispatch.id);

        let d_id_toggle = dispatch.id.clone();
        let d_id_cancel = dispatch.id.clone();
        let d_id_interrupt = dispatch.id.clone();
        let open_sid = dispatch.resolved_session_id.clone();

        v_flex()
            .p_2()
            .gap_1p5()
            .rounded_md()
            .bg(cx.theme().background)
            .border_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .child(format!("{target_label} · {srv_label}")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_medium()
                                    .text_color(status_color)
                                    .child(status_label),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .when(has_output, |el| {
                                el.child(
                                    Button::new(gpui::SharedString::from(format!(
                                        "dsp-toggle-{}",
                                        dispatch.id
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .label(if is_expanded {
                                        t(loc, TextKey::TeamHideOutput)
                                    } else {
                                        t(loc, TextKey::TeamShowOutput)
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if !this.expanded_dispatch_ids.remove(&d_id_toggle) {
                                            this.expanded_dispatch_ids.insert(d_id_toggle.clone());
                                        }
                                        cx.notify();
                                    })),
                                )
                            })
                            .when(is_active, |el| {
                                el.child(
                                    Button::new(gpui::SharedString::from(format!(
                                        "dsp-cancel-{}",
                                        dispatch.id
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .label(t(loc, TextKey::TeamCancelDispatch))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.cancel_team_dispatch_action(
                                            d_id_cancel.clone(),
                                            false,
                                            cx,
                                        );
                                    })),
                                )
                                .child(
                                    Button::new(gpui::SharedString::from(format!(
                                        "dsp-interrupt-{}",
                                        dispatch.id
                                    )))
                                    .outline()
                                    .xsmall()
                                    .label(t(loc, TextKey::TeamInterruptAndSend))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.cancel_team_dispatch_action(
                                            d_id_interrupt.clone(),
                                            true,
                                            cx,
                                        );
                                    })),
                                )
                            })
                            .child(
                                Button::new(gpui::SharedString::from(format!(
                                    "dsp-open-{}",
                                    dispatch.id
                                )))
                                .outline()
                                .xsmall()
                                .label(t(loc, TextKey::TeamOpenPane))
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.jump_to_session_pane(open_sid.clone(), cx);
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
                        .font_family("Cascadia Mono")
                        .text_color(cx.theme().foreground)
                        .child(dispatch.output_excerpt.clone()),
                )
            })
    }
}
