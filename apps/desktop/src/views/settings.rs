use super::*;

impl TmateApp {
    pub(crate) fn render_credentials_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        self.sync_global_env_row_inputs(window, cx);
        let loc = self.locale;
        let dotenv_enabled = self.snapshot.dotenv_config.enabled;

        let mut env_body = v_flex().gap_2().child(
            h_flex()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .w(px(260.))
                        .child(Input::new(&self.env_key_input).small()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(&self.env_val_input).small()),
                )
                .child(
                    row_action_button("global-env-add")
                        .primary()
                        .w(px(80.))
                        .label(t(loc, TextKey::ActionAdd))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.upsert_global_env_var(window, cx);
                        })),
                ),
        );

        if !self.env_row_inputs.is_empty() {
            let mut list = v_flex().gap_1p5();
            for (idx, row) in self.env_row_inputs.iter().enumerate() {
                let rm_key = row.original_key.clone();
                let rm_key_ctx = row.original_key.clone();
                list = list.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                this.row_overflow_menu = Some(crate::RowOverflowMenu {
                                    target: crate::RowOverflowTarget::RemoveGlobalEnv(
                                        rm_key_ctx.clone(),
                                    ),
                                    position: ev.position,
                                    align_right: false,
                                    confirming: false,
                                });
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        )
                        .child(div().w(px(260.)).child(Input::new(&row.key_input).small()))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&row.val_input).small()),
                        )
                        .child(
                            Button::new(("global-env-overflow", idx))
                                .ghost()
                                .small()
                                .icon(IconName::Ellipsis)
                                .tooltip(t(loc, TextKey::MoreActionsTooltip))
                                .on_click(cx.listener(
                                    move |this, ev: &gpui::ClickEvent, _, cx| {
                                        this.row_overflow_menu = Some(crate::RowOverflowMenu {
                                            target: crate::RowOverflowTarget::RemoveGlobalEnv(
                                                rm_key.clone(),
                                            ),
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
            env_body = env_body.child(list);
        }

        let env_body_wrapped = div()
            .relative()
            .child(env_body.when(!dotenv_enabled, |this| this.opacity(0.45)))
            .when(!dotenv_enabled, |this| {
                this.child(
                    div()
                        .id("global-env-disabled-mask")
                        .occlude()
                        .absolute()
                        .inset_0()
                        .rounded(cx.theme().radius)
                        .bg(cx.theme().overlay.opacity(0.35)),
                )
            });

        let dotenv_card = v_flex()
            .p_3()
            .gap_2p5()
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius)
            .child(
                h_flex().justify_end().items_center().child(
                    Switch::new("dotenv-global-toggle")
                        .checked(dotenv_enabled)
                        .label(if dotenv_enabled {
                            t(loc, TextKey::DotenvEnabledAll)
                        } else {
                            t(loc, TextKey::DotenvDisabledAll)
                        })
                        .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                            this.toggle_dotenv_global(*checked, cx);
                        })),
                ),
            )
            .child(env_body_wrapped);

        let mut col = v_flex()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .pr_3()
            .gap_3()
            .overflow_y_scrollbar()
            .child(dotenv_card);

        if let Some(catalog) = &self.snapshot.credentials {
            let mut dyn_rows: Vec<AnyElement> = Vec::with_capacity(catalog.dynamic.len() + 1);
            dyn_rows.push(
                h_flex()
                    .p_3()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .child(t(loc, TextKey::DynamicCredentialsTitle)),
                    )
                    .child(
                        row_action_button("dyn-cred-reprobe")
                            .outline()
                            .icon(Icon::new(IconName::RefreshCw).xsmall())
                            .label(t(loc, TextKey::ActionRefresh))
                            .disabled(self.dynamic_creds_probing)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.reprobe_dynamic_credentials(cx);
                            })),
                    )
                    .into_any_element(),
            );

            for (idx, dyn_cred) in catalog.dynamic.iter().enumerate() {
                let kind = dyn_cred.kind;
                let detected = dyn_cred.detected_locally;
                let checked = detected && dyn_cred.enabled;
                let mut left = v_flex().gap_0p5().child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .child(dyn_cred.display_name.clone()),
                );
                if !detected {
                    left = left.child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(t(loc, TextKey::CredentialNotDetected)),
                    );
                }
                dyn_rows.push(
                    h_flex()
                        .p_3()
                        .justify_between()
                        .items_center()
                        .when(!detected, |this| this.opacity(0.55))
                        .child(left)
                        .child(
                            Switch::new(("dyn-cred-sw", idx))
                                .checked(checked)
                                .disabled(!detected)
                                .on_click(cx.listener(move |this, next: &bool, _, cx| {
                                    if detected {
                                        this.toggle_dynamic_cred(kind, *next, cx);
                                    }
                                })),
                        )
                        .into_any_element(),
                );
            }

            col = col.child(Self::section_group(dyn_rows, cx));
        }

        col
    }

    pub(crate) fn render_settings_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let is_general = self.settings_sub_tab == crate::SettingsSubTab::General;
        let is_labs = self.settings_sub_tab == crate::SettingsSubTab::Labs;

        let general_tab = h_flex()
            .id("settings-tab-general")
            .h_full()
            .px_4()
            .items_center()
            .text_xs()
            .border_b_2()
            .when(is_general, |el| {
                el.bg(cx.theme().background)
                    .border_color(cx.theme().primary)
                    .text_color(cx.theme().foreground)
                    .font_semibold()
            })
            .when(!is_general, |el| {
                el.border_color(gpui::transparent_black())
                    .text_color(cx.theme().muted_foreground)
                    .hover(|s| s.bg(cx.theme().secondary).text_color(cx.theme().foreground))
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.settings_sub_tab = crate::SettingsSubTab::General;
                    cx.notify();
                }),
            )
            .child(t(loc, TextKey::TabSettingsGeneral))
            .into_any_element();

        let labs_tab = h_flex()
            .id("settings-tab-labs")
            .h_full()
            .px_4()
            .items_center()
            .text_xs()
            .border_b_2()
            .when(is_labs, |el| {
                el.bg(cx.theme().background)
                    .border_color(cx.theme().primary)
                    .text_color(cx.theme().foreground)
                    .font_semibold()
            })
            .when(!is_labs, |el| {
                el.border_color(gpui::transparent_black())
                    .text_color(cx.theme().muted_foreground)
                    .hover(|s| s.bg(cx.theme().secondary).text_color(cx.theme().foreground))
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.settings_sub_tab = crate::SettingsSubTab::Labs;
                    cx.notify();
                }),
            )
            .child(t(loc, TextKey::LabsSection))
            .into_any_element();

        let header = self.render_page_header(
            PageHeaderLeft::Tabs(vec![general_tab, labs_tab]),
            vec![],
            cx,
        );

        let settings_row =
            |title: String, desc: String, control: AnyElement, cx: &Context<Self>| {
                h_flex()
                    .p_3()
                    .justify_between()
                    .items_center()
                    .gap_3()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().text_sm().font_semibold().child(title))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(desc),
                            ),
                    )
                    .child(div().flex_shrink_0().child(control))
                    .into_any_element()
            };

        let mut col = v_flex()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .pr_3()
            .gap_3()
            .overflow_y_scrollbar();

        if is_general {
            let lang_switcher = h_flex()
                .gap_1()
                .p_0p5()
                .rounded_md()
                .bg(cx.theme().secondary)
                .border_1()
                .border_color(cx.theme().border)
                .child(
                    if loc == Locale::En {
                        Button::new("settings-locale-en").primary()
                    } else {
                        Button::new("settings-locale-en").outline()
                    }
                    .xsmall()
                    .label(Locale::En.display_name())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.set_locale(Locale::En, window, cx);
                    })),
                )
                .child(
                    if loc == Locale::ZhCn {
                        Button::new("settings-locale-zh").primary()
                    } else {
                        Button::new("settings-locale-zh").outline()
                    }
                    .xsmall()
                    .label(Locale::ZhCn.display_name())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.set_locale(Locale::ZhCn, window, cx);
                    })),
                )
                .into_any_element();

            let font_ctrl = h_flex()
                .gap_1p5()
                .items_center()
                .child(
                    div()
                        .w(px(64.0))
                        .child(Input::new(&self.terminal_font_size_input).small()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("px"),
                )
                .into_any_element();

            col = col.child(Self::section_group(
                vec![
                    settings_row(
                        t(loc, TextKey::LanguageSetting).to_string(),
                        t(loc, TextKey::LanguageSettingDesc).to_string(),
                        lang_switcher,
                        cx,
                    ),
                    settings_row(
                        t(loc, TextKey::TerminalFontSizeSetting).to_string(),
                        format!(
                            "{} · {}",
                            t(loc, TextKey::TerminalFontSizeNote),
                            self.terminal_font.family
                        ),
                        font_ctrl,
                        cx,
                    ),
                ],
                cx,
            ));

            // About card (reads cached status only — never blocks the UI thread).
            let app_ver = env!("CARGO_PKG_VERSION");
            let version_line = if let Some(st) = self.snapshot.status.as_ref() {
                format!(
                    "v{app_ver} · tmated v{} · {} v{}",
                    format_version_for_display(&st.daemon_version),
                    t(loc, TextKey::ProtocolLabel),
                    st.protocol_version
                )
            } else {
                format!("v{app_ver} · {}", t(loc, TextKey::DaemonNotConnected))
            };
            let releases_url = format!(
                "https://github.com/{}/releases",
                tmate_domain::DEFAULT_GITHUB_REPO
            );
            let releases_link = div()
                .id("settings-about-releases-link")
                .text_xs()
                .text_color(cx.theme().primary)
                .underline()
                .cursor_pointer()
                .on_click(move |_, _, _| {
                    crate::open_external_url(&releases_url);
                })
                .child(t(loc, TextKey::SettingsAboutReleases))
                .into_any_element();

            col = col.child(Self::section_group(
                vec![settings_row(
                    t(loc, TextKey::SettingsAboutTitle).to_string(),
                    version_line,
                    releases_link,
                    cx,
                )],
                cx,
            ));
        } else {
            col = col.child(Self::section_group(
                vec![
                    settings_row(
                        t(loc, TextKey::NavPullRequests).to_string(),
                        t(loc, TextKey::LabsPrsDesc).to_string(),
                        Switch::new("labs-prs-sw")
                            .small()
                            .checked(self.labs_prs_enabled)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.labs_prs_enabled = *checked;
                                this.persist_ui_prefs();
                                cx.notify();
                            }))
                            .into_any_element(),
                        cx,
                    ),
                    settings_row(
                        t(loc, TextKey::NavBots).to_string(),
                        t(loc, TextKey::LabsBotsDesc).to_string(),
                        Switch::new("labs-bots-sw")
                            .small()
                            .checked(self.labs_bots_enabled)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.labs_bots_enabled = *checked;
                                this.persist_ui_prefs();
                                cx.notify();
                            }))
                            .into_any_element(),
                        cx,
                    ),
                    settings_row(
                        t(loc, TextKey::NavSync).to_string(),
                        t(loc, TextKey::LabsSyncDesc).to_string(),
                        Switch::new("labs-sync-sw")
                            .small()
                            .checked(self.labs_memory_enabled)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.labs_memory_enabled = *checked;
                                if !*checked && this.active_view == ActiveView::Memory {
                                    this.active_view = ActiveView::Settings;
                                }
                                this.persist_ui_prefs();
                                cx.notify();
                            }))
                            .into_any_element(),
                        cx,
                    ),
                    settings_row(
                        t(loc, TextKey::LabsAgentDiagnostics).to_string(),
                        t(loc, TextKey::LabsAgentDiagnosticsDesc).to_string(),
                        Switch::new("labs-agent-diagnostics-sw")
                            .small()
                            .checked(self.labs_agent_diagnostics_enabled)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.labs_agent_diagnostics_enabled = *checked;
                                if !*checked {
                                    this.agent_diagnostics = None;
                                }
                                this.persist_ui_prefs();
                                cx.notify();
                            }))
                            .into_any_element(),
                        cx,
                    ),
                ],
                cx,
            ));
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

    pub(crate) fn render_memory_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let (hs_enabled, local_mem_count) = self
            .snapshot
            .memory_config
            .as_ref()
            .map(|c| (c.hindsight.enabled, c.local_entries_count))
            .unwrap_or((false, 0));

        let header = self.render_page_header(
            PageHeaderLeft::Title(t(loc, TextKey::TabMemory).into()),
            vec![],
            cx,
        );

        let col = v_flex()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .p_4()
            .pr_3()
            .gap_3()
            .overflow_y_scrollbar()
            .child(Self::section_group(
                vec![
                    v_flex()
                        .p_3()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(t(loc, TextKey::MemorySettingNote)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(
                                    t(loc, TextKey::MemoryLocalStatusActive)
                                        .replace("{n}", &local_mem_count.to_string()),
                                ),
                        )
                        .into_any_element(),
                    v_flex()
                        .p_3()
                        .gap_2()
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .child(t(loc, TextKey::HindsightSettingTitle)),
                                )
                                .child(
                                    Switch::new("sync-hindsight-sw")
                                        .checked(hs_enabled)
                                        .on_click(cx.listener(|this, next: &bool, _, cx| {
                                            this.toggle_hindsight_enabled(*next, cx);
                                        })),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(Input::new(&self.hindsight_url_input).xsmall()),
                                )
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .text_xs()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(t(loc, TextKey::HindsightPrefixLabel)),
                                        )
                                        .child(div().w_32().child(
                                            Input::new(&self.hindsight_prefix_input).xsmall(),
                                        )),
                                )
                                .child(
                                    row_action_button("sync-hindsight-save")
                                        .primary()
                                        .label(t(loc, TextKey::ActionSave))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.save_hindsight_settings(cx);
                                        })),
                                ),
                        )
                        .into_any_element(),
                ],
                cx,
            ));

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
