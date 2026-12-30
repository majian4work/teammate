use super::*;

impl TmateApp {
    pub(crate) fn render_prs_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let mut grouped: BTreeMap<&str, Vec<&PrRecord>> = BTreeMap::new();
        for pr in &self.snapshot.prs {
            if self.hide_draft_prs && pr.state == PrState::Draft {
                continue;
            }
            grouped.entry(pr.repo.as_str()).or_default().push(pr);
        }

        let mut header_actions = Vec::with_capacity(2);
        if !grouped.is_empty() {
            header_actions.push(
                header_action_button("pr-open-link-modal")
                    .outline()
                    .label(t(loc, TextKey::ActionLinkPr))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.active_modal = Some(crate::ActiveModal::LinkPr);
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }
        header_actions.push(
            header_action_button("pr-sync-gh")
                .outline()
                .icon(IconName::RefreshCw)
                .label(t(loc, TextKey::ActionSyncPrs))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.sync_github_prs(cx);
                }))
                .into_any_element(),
        );
        let header = self.render_page_header(
            PageHeaderLeft::Title(t(loc, TextKey::NavPullRequests).into()),
            header_actions,
            cx,
        );

        let mut col = v_flex()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .pr_3()
            .gap_3()
            .overflow_y_scrollbar();

        if !self.snapshot.prs.is_empty() {
            col = col.child(
                h_flex().justify_end().items_center().child(
                    row_action_button("pr-hide-drafts")
                        .outline()
                        .selected(self.hide_draft_prs)
                        .label(t(loc, TextKey::HideDraftPrs))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.hide_draft_prs = !this.hide_draft_prs;
                            cx.notify();
                        })),
                ),
            );
        }

        if grouped.is_empty() {
            col = col.child(
                v_flex()
                    .py_8()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(t(loc, TextKey::EmptyNoPrs)),
                    )
                    .child(
                        empty_state_cta_button("pr-empty-link-cta")
                            .label(t(loc, TextKey::ActionLinkPr))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_modal = Some(crate::ActiveModal::LinkPr);
                                cx.notify();
                            })),
                    ),
            );
        } else {
            for (repo, list) in grouped {
                col = col.child(
                    div()
                        .pt_1()
                        .text_xs()
                        .font_semibold()
                        .text_color(cx.theme().muted_foreground)
                        .child(format!("{repo} ({})", list.len())),
                );
                let mut rows: Vec<AnyElement> = Vec::with_capacity(list.len());
                for (pr_idx, pr) in list.into_iter().enumerate() {
                    let ci_color = match pr.ci_status {
                        CiStatus::Passing => cx.theme().green,
                        CiStatus::Failing => cx.theme().red,
                        CiStatus::Pending => cx.theme().yellow,
                        CiStatus::Unknown => cx.theme().muted_foreground,
                    };
                    let mut badges = h_flex().gap_2().items_center().flex_shrink_0();
                    if pr.has_conflicts {
                        badges = badges.child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(cx.theme().red)
                                .child(t(loc, TextKey::PrConflicts)),
                        );
                    }
                    badges = badges
                        .child(
                            div()
                                .text_xs()
                                .text_color(ci_color)
                                .child(crate::format_pr_ci_label(pr.ci_status, loc)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(crate::format_pr_status_label(
                                    pr.state,
                                    pr.review_decision,
                                    loc,
                                )),
                        );

                    let (display_title, source_tooltip) =
                        crate::format_pr_display_title(pr.number, &pr.title);
                    let title_el = if let Some(tip) = source_tooltip {
                        div()
                            .id(SharedString::from(format!("pr-title-{repo}-{pr_idx}")))
                            .text_xs()
                            .font_semibold()
                            .tooltip(move |window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new(tip.clone())
                                    .build(window, cx)
                            })
                            .child(display_title)
                            .into_any_element()
                    } else {
                        div()
                            .text_xs()
                            .font_semibold()
                            .child(display_title)
                            .into_any_element()
                    };

                    let subtitle =
                        if pr.branch.is_empty() || pr.branch.eq_ignore_ascii_case("detected") {
                            pr.workspace_name
                                .clone()
                                .unwrap_or_else(|| t(loc, TextKey::PrAutoLinked).to_string())
                        } else {
                            format!(
                                "{} · {}",
                                pr.branch,
                                pr.workspace_name.as_deref().unwrap_or("-")
                            )
                        };

                    rows.push(
                        h_flex()
                            .p_2p5()
                            .justify_between()
                            .items_center()
                            .gap_3()
                            .child(
                                v_flex().min_w_0().gap_0p5().child(title_el).child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(subtitle),
                                ),
                            )
                            .child(badges)
                            .into_any_element(),
                    );
                }
                col = col.child(Self::section_group(rows, cx));
            }
        }

        v_flex()
            .flex_1()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(cx.theme().background)
            .child(header)
            .child(col)
    }

    pub(crate) fn render_bots_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let header_actions = if self.snapshot.bot_rules.is_empty() {
            Vec::new()
        } else {
            vec![
                header_action_button("bot-open-add-modal")
                    .outline()
                    .label(t(loc, TextKey::ActionAddBot))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.active_modal = Some(crate::ActiveModal::AddBotRule);
                        cx.notify();
                    }))
                    .into_any_element(),
            ]
        };
        let header = self.render_page_header(
            PageHeaderLeft::Title(t(loc, TextKey::NavBots).into()),
            header_actions,
            cx,
        );
        let mut col = v_flex()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .pr_3()
            .gap_3()
            .overflow_y_scrollbar();

        if self.snapshot.bot_rules.is_empty() {
            col = col.child(
                v_flex()
                    .py_8()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(t(loc, TextKey::EmptyNoBots)),
                    )
                    .child(
                        empty_state_cta_button("bot-empty-add-cta")
                            .label(t(loc, TextKey::ActionAddBot))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_modal = Some(crate::ActiveModal::AddBotRule);
                                cx.notify();
                            })),
                    ),
            );
        } else {
            let mut rows: Vec<AnyElement> = Vec::with_capacity(self.snapshot.bot_rules.len());
            for (idx, rule) in self.snapshot.bot_rules.iter().enumerate() {
                let rid = rule.id.clone();
                let rid_del = rule.id.clone();
                let rule_toggle = rule.clone();
                let enabled = rule.enabled;
                let trigger_label = match &rule.trigger {
                    tmate_domain::BotTrigger::Schedule { cron } => {
                        format!("{}: {cron}", t(loc, TextKey::BotTriggerSchedulePrefix))
                    }
                    tmate_domain::BotTrigger::Event { event_type } => {
                        format!("{}: {event_type}", t(loc, TextKey::BotTriggerEventPrefix))
                    }
                    tmate_domain::BotTrigger::Manual => {
                        t(loc, TextKey::BotTriggerManual).to_string()
                    }
                };
                let rid_ctx = rid_del.clone();
                rows.push(
                    h_flex()
                        .p_3()
                        .justify_between()
                        .items_center()
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                this.row_overflow_menu = Some(crate::RowOverflowMenu {
                                    target: crate::RowOverflowTarget::DeleteBotRule(
                                        rid_ctx.clone(),
                                    ),
                                    position: ev.position,
                                    align_right: false,
                                    confirming: false,
                                });
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        )
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(div().text_sm().font_semibold().child(format!(
                                    "{}  [{}]",
                                    rule.name,
                                    if rule.enabled {
                                        t(loc, TextKey::BotStatusActive)
                                    } else {
                                        t(loc, TextKey::BotStatusPaused)
                                    }
                                )))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(format!(
                                            "{trigger_label} · {}: {} · {}: {}",
                                            t(loc, TextKey::ServerLabel),
                                            rule.target_server_id,
                                            t(loc, TextKey::BotPrecheckLabel),
                                            rule.precheck_command.as_deref().unwrap_or("-")
                                        )),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    Switch::new(("bot-enabled-sw", idx))
                                        .checked(enabled)
                                        .on_click(cx.listener(move |this, next: &bool, _, cx| {
                                            this.toggle_bot_rule_enabled(
                                                rule_toggle.clone(),
                                                *next,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    row_action_button(("bot-run", idx))
                                        .outline()
                                        .icon(IconName::Play)
                                        .label(t(loc, TextKey::ActionRunNow))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.trigger_bot_rule_now(rid.clone(), cx);
                                        })),
                                )
                                .child(
                                    Button::new(("bot-overflow", idx))
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Ellipsis)
                                        .tooltip(t(loc, TextKey::MoreActionsTooltip))
                                        .on_click(cx.listener(
                                            move |this, ev: &gpui::ClickEvent, _, cx| {
                                                this.row_overflow_menu =
                                                    Some(crate::RowOverflowMenu {
                                                        target:
                                                            crate::RowOverflowTarget::DeleteBotRule(
                                                                rid_del.clone(),
                                                            ),
                                                        position: ev.position(),
                                                        align_right: true,
                                                        confirming: false,
                                                    });
                                                cx.notify();
                                            },
                                        )),
                                ),
                        )
                        .into_any_element(),
                );
            }
            col = col.child(Self::section_group(rows, cx));
        }

        if !self.snapshot.bot_runs.is_empty() {
            col = col.child(
                div()
                    .pt_1()
                    .text_xs()
                    .font_semibold()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::RecentRunsTitle)),
            );
            let run_rows: Vec<AnyElement> = self
                .snapshot
                .bot_runs
                .iter()
                .take(15)
                .map(|run| {
                    div()
                        .p_2()
                        .text_xs()
                        .child(format!(
                            "[{:?}] {} — {}",
                            run.status, run.rule_id, run.summary
                        ))
                        .into_any_element()
                })
                .collect();
            col = col.child(Self::section_group(run_rows, cx));
        }

        v_flex()
            .flex_1()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(cx.theme().background)
            .child(header)
            .child(col)
    }
}
