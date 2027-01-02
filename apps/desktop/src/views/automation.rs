use super::*;

impl TmateApp {
    pub(crate) fn render_bots_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let header_actions = if self.on_demand.bot_rules.is_empty() {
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

        if self
            .on_demand
            .slot(crate::app::on_demand::OnDemandPanel::Automation)
            .loading()
        {
            col = col.child(
                div()
                    .py_8()
                    .text_xs()
                    .text_center()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::PanelLoading)),
            );
        } else if self.on_demand.bot_rules.is_empty() {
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
            let mut rows: Vec<AnyElement> = Vec::with_capacity(self.on_demand.bot_rules.len());
            for (idx, rule) in self.on_demand.bot_rules.iter().enumerate() {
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

        if !self.on_demand.bot_runs.is_empty() {
            col = col.child(
                div()
                    .pt_1()
                    .text_xs()
                    .font_semibold()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::RecentRunsTitle)),
            );
            let run_rows: Vec<AnyElement> = self
                .on_demand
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
