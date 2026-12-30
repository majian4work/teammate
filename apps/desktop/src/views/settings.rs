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
        let shared_view = self.snapshot.shared_user_settings.clone();
        let local_node_id = self
            .snapshot
            .status
            .as_ref()
            .map(|s| s.node_id.clone())
            .unwrap_or_default();
        let waiting_for_client = shared_view.as_ref().is_some_and(|v| {
            v.availability == tmate_domain::UserSettingsAvailability::WaitingForClient
        });
        let has_local_backup = shared_view.as_ref().is_some_and(|v| v.has_local_backup);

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
                let editor_hint = shared_view
                    .as_ref()
                    .and_then(|v| v.doc.global_vars.get(&row.original_key))
                    .filter(|e| !e.deleted && !e.stamp.editor_label.is_empty())
                    .filter(|e| e.stamp.node_id != local_node_id)
                    .map(|e| {
                        format!(
                            "{} {}",
                            t(loc, TextKey::UserSettingsEditedBy),
                            e.stamp.editor_label
                        )
                    });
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
                        .when_some(editor_hint, |el, hint| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .whitespace_nowrap()
                                    .child(hint),
                            )
                        })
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
            .when(waiting_for_client, |el| {
                el.child(
                    div()
                        .px_2p5()
                        .py_1p5()
                        .rounded(cx.theme().radius)
                        .bg(cx.theme().secondary)
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t(loc, TextKey::UserSettingsWaitingForClient)),
                )
            })
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(div().when(has_local_backup, |el| {
                        el.child(
                            row_action_button("dotenv-import-backup")
                                .outline()
                                .label(t(loc, TextKey::UserSettingsImportBackup))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.import_local_settings_backup(cx);
                                })),
                        )
                    }))
                    .child(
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
                let shared_setting = shared_view
                    .as_ref()
                    .and_then(|v| v.doc.dynamic_cred(kind))
                    .cloned();
                let source_online = shared_view
                    .as_ref()
                    .and_then(|v| v.source_online.get(&kind).copied())
                    .unwrap_or(true);
                let checked = shared_setting
                    .as_ref()
                    .map(|s| s.enabled)
                    .unwrap_or(detected && dyn_cred.enabled);
                let source_is_remote = shared_setting
                    .as_ref()
                    .and_then(|s| s.source_node_id.as_deref())
                    .is_some_and(|src| !local_node_id.is_empty() && src != local_node_id);

                let mut left = v_flex().gap_0p5().child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .child(dyn_cred.display_name.clone()),
                );
                if let Some(setting) = &shared_setting
                    && let Some(src_label) = setting
                        .source_label
                        .as_deref()
                        .or(setting.source_node_id.as_deref())
                {
                    let status_suffix = if source_online {
                        String::new()
                    } else {
                        format!(" ({})", t(loc, TextKey::DynamicCredSourceOffline))
                    };
                    left = left.child(
                        div()
                            .text_xs()
                            .text_color(if source_online {
                                cx.theme().muted_foreground
                            } else {
                                cx.theme().warning
                            })
                            .child(format!(
                                "{}: {src_label}{status_suffix}",
                                t(loc, TextKey::DynamicCredSourceLabel)
                            )),
                    );
                } else if !detected {
                    left = left.child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(t(loc, TextKey::CredentialNotDetected)),
                    );
                }
                let can_switch_here = detected && source_is_remote;
                dyn_rows.push(
                    h_flex()
                        .p_3()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .when(!detected && !checked, |this| this.opacity(0.55))
                        .child(left)
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .when(can_switch_here, |el| {
                                    el.child(
                                        row_action_button(("dyn-cred-use-local", idx))
                                            .outline()
                                            .label(t(loc, TextKey::DynamicCredUseThisMachine))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.switch_dynamic_cred_source_to_local(kind, cx);
                                            })),
                                    )
                                })
                                .child(
                                    Switch::new(("dyn-cred-sw", idx))
                                        .checked(checked)
                                        .disabled(!detected && !checked)
                                        .on_click(cx.listener(move |this, next: &bool, _, cx| {
                                            if detected || !*next {
                                                this.toggle_dynamic_cred(kind, *next, cx);
                                            }
                                        })),
                                ),
                        )
                        .into_any_element(),
                );
            }

            col = col.child(Self::section_group(dyn_rows, cx));
        }

        col
    }

    pub(crate) fn persist_keymap_async(&self, cx: &mut Context<Self>) {
        let Some(path) = crate::keymap::keymap_path() else {
            return;
        };
        if self.keymap_saver.enqueue(path, self.keymap.clone()) {
            let saver = std::sync::Arc::clone(&self.keymap_saver);
            cx.background_executor()
                .spawn(async move {
                    saver.drain_blocking();
                })
                .detach();
        }
    }

    pub(crate) fn render_settings_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let is_general = self.settings_sub_tab == crate::SettingsSubTab::General;
        let is_shortcuts = self.settings_sub_tab == crate::SettingsSubTab::Shortcuts;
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
                    this.recording_shortcut_action = None;
                    this.pending_shortcut_conflict = None;
                    this.confirming_reset_all_shortcuts = false;
                    cx.notify();
                }),
            )
            .child(t(loc, TextKey::TabSettingsGeneral))
            .into_any_element();

        let shortcuts_tab = h_flex()
            .id("settings-tab-shortcuts")
            .h_full()
            .px_4()
            .items_center()
            .text_xs()
            .border_b_2()
            .when(is_shortcuts, |el| {
                el.bg(cx.theme().background)
                    .border_color(cx.theme().primary)
                    .text_color(cx.theme().foreground)
                    .font_semibold()
            })
            .when(!is_shortcuts, |el| {
                el.border_color(gpui::transparent_black())
                    .text_color(cx.theme().muted_foreground)
                    .hover(|s| s.bg(cx.theme().secondary).text_color(cx.theme().foreground))
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.settings_sub_tab = crate::SettingsSubTab::Shortcuts;
                    cx.notify();
                }),
            )
            .child(t(loc, TextKey::TabSettingsShortcuts))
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
                    this.recording_shortcut_action = None;
                    this.pending_shortcut_conflict = None;
                    this.confirming_reset_all_shortcuts = false;
                    cx.notify();
                }),
            )
            .child(t(loc, TextKey::LabsSection))
            .into_any_element();

        let header = self.render_page_header(
            PageHeaderLeft::Tabs(vec![general_tab, shortcuts_tab, labs_tab]),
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

            let scrollback_ctrl = h_flex()
                .gap_1p5()
                .items_center()
                .child(
                    div()
                        .w(px(80.0))
                        .child(Input::new(&self.terminal_scrollback_lines_input).small()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t(loc, TextKey::TerminalScrollbackLinesUnit)),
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
                    settings_row(
                        t(loc, TextKey::TerminalScrollbackLinesSetting).to_string(),
                        t(loc, TextKey::TerminalScrollbackLinesNote).to_string(),
                        scrollback_ctrl,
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

            let mut about_rows = vec![settings_row(
                t(loc, TextKey::SettingsAboutTitle).to_string(),
                version_line,
                releases_link,
                cx,
            )];
            if let Some((running_dir, current_dir)) = detect_duplicate_install_dirs(
                self.snapshot
                    .status
                    .as_ref()
                    .and_then(|s| s.executable_path.as_deref()),
                current_desktop_install_dir(),
            ) {
                let notice = t(loc, TextKey::DuplicateInstallNotice)
                    .replace("{running}", &running_dir)
                    .replace("{current}", &current_dir);
                about_rows.push(
                    div()
                        .w_full()
                        .px_4()
                        .py_2p5()
                        .text_xs()
                        .text_color(cx.theme().warning)
                        .child(notice)
                        .into_any_element(),
                );
            }
            col = col.child(Self::section_group(about_rows, cx));
        } else if is_shortcuts {
            let query = self
                .shortcuts_search_input
                .read(cx)
                .value()
                .trim()
                .to_ascii_lowercase();
            let os = self.keymap.os();

            // Top bar: search input on the left, Reset all (with two-step confirm) on the right
            // only when at least one override exists.
            let mut top_bar = h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_3()
                .child(div().flex_1().max_w(px(360.0)).child(
                    gpui_kit::component::input::Input::new(&self.shortcuts_search_input).small(),
                ));
            if self.keymap.has_any_overrides() {
                if self.confirming_reset_all_shortcuts {
                    top_bar = top_bar.child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .flex_shrink_0()
                            .child(
                                Button::new("shortcuts-reset-all-confirm")
                                    .danger()
                                    .small()
                                    .label(t(loc, TextKey::ShortcutsConfirmResetAll))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.keymap.reset_all();
                                        this.recording_shortcut_action = None;
                                        this.pending_shortcut_conflict = None;
                                        this.confirming_reset_all_shortcuts = false;
                                        this.persist_keymap_async(cx);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("shortcuts-reset-all-cancel")
                                    .outline()
                                    .small()
                                    .label(t(loc, TextKey::ActionCancel))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirming_reset_all_shortcuts = false;
                                        cx.notify();
                                    })),
                            ),
                    );
                } else {
                    top_bar = top_bar.child(
                        div().flex_shrink_0().child(
                            Button::new("shortcuts-reset-all")
                                .outline()
                                .small()
                                .label(t(loc, TextKey::ShortcutsResetAll))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirming_reset_all_shortcuts = true;
                                    this.recording_shortcut_action = None;
                                    cx.notify();
                                })),
                        ),
                    );
                }
            }
            col = col.child(top_bar);

            let mut matched_any = false;
            for category in crate::keymap::ActionCategory::ALL {
                let mut rows: Vec<AnyElement> = Vec::new();
                for spec in crate::keymap::ACTION_SPECS {
                    if spec.category != category {
                        continue;
                    }
                    let label = t(loc, spec.label_key);
                    let chord = self.keymap.chord_for(spec.id);
                    let chord_display = chord
                        .as_ref()
                        .map(|c| c.format_display(os))
                        .unwrap_or_else(|| t(loc, TextKey::ShortcutsUnbound).to_string());

                    if !query.is_empty() {
                        let hay = format!(
                            "{} {} {}",
                            label.to_ascii_lowercase(),
                            spec.stable_id,
                            chord_display.to_ascii_lowercase()
                        );
                        if !hay.contains(&query) {
                            continue;
                        }
                    }

                    matched_any = true;
                    let action_id = spec.id;
                    let is_recording = self.recording_shortcut_action == Some(action_id);
                    let is_modified = self.keymap.is_modified(action_id);
                    // Only surface terminal-reserved warnings on user-customized bindings so
                    // default rows stay visually calm (built-in trade-offs live in USER_GUIDE).
                    let reserved_warn = if is_modified {
                        chord.as_ref().and_then(|c| c.terminal_reserved_warning())
                    } else {
                        None
                    };
                    let conflict_for_row = self
                        .pending_shortcut_conflict
                        .as_ref()
                        .filter(|(target, _, _)| *target == action_id)
                        .cloned();

                    let mut left_col = v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(div().text_sm().font_medium().child(label));

                    if let Some(warn_key) = reserved_warn {
                        left_col =
                            left_col.child(div().text_xs().text_color(cx.theme().warning).child(
                                format!(
                                    "{} {}",
                                    t(loc, TextKey::ShortcutsTerminalReservedWarn),
                                    warn_key
                                ),
                            ));
                    }

                    if let Some((target_action, new_chord, conflicting_action)) = conflict_for_row {
                        let conflict_label = t(loc, conflicting_action.spec().label_key);
                        let new_chord_str = new_chord.format_display(os);
                        let replace_chord = new_chord.clone();
                        left_col = left_col.child(
                            h_flex()
                                .items_center()
                                .flex_wrap()
                                .gap_2()
                                .pt_1()
                                .child(div().text_xs().text_color(cx.theme().warning).child(
                                    format!(
                                        "{new_chord_str}: {} {conflict_label}",
                                        t(loc, TextKey::ShortcutsConflictPrefix)
                                    ),
                                ))
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "shortcut-conflict-replace-{}",
                                        spec.stable_id
                                    )))
                                    .primary()
                                    .small()
                                    .label(t(loc, TextKey::ShortcutsConflictReplace))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.keymap.set_binding(conflicting_action, None);
                                        this.keymap.set_binding(
                                            target_action,
                                            Some(replace_chord.clone()),
                                        );
                                        this.pending_shortcut_conflict = None;
                                        this.persist_keymap_async(cx);
                                        cx.notify();
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "shortcut-conflict-cancel-{}",
                                        spec.stable_id
                                    )))
                                    .outline()
                                    .small()
                                    .label(t(loc, TextKey::ActionCancel))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pending_shortcut_conflict = None;
                                        cx.notify();
                                    })),
                                ),
                        );
                    }

                    let key_btn_id =
                        SharedString::from(format!("shortcut-bind-{}", spec.stable_id));
                    let key_btn = if is_recording {
                        Button::new(key_btn_id)
                            .primary()
                            .small()
                            .min_w(px(148.0))
                            .label(t(loc, TextKey::ShortcutsPressKeys))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.recording_shortcut_action = None;
                                cx.notify();
                            }))
                    } else {
                        Button::new(key_btn_id)
                            .outline()
                            .small()
                            .min_w(px(148.0))
                            .label(chord_display)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.recording_shortcut_action = Some(action_id);
                                this.pending_shortcut_conflict = None;
                                this.confirming_reset_all_shortcuts = false;
                                cx.notify();
                            }))
                    };

                    // Always-present binding button anchored on the right edge; optional
                    // Reset icon button sits to its left so the right column never jitters.
                    let mut right_controls = h_flex().items_center().gap_2().flex_shrink_0();
                    if is_modified {
                        right_controls = right_controls.child(
                            Button::new(SharedString::from(format!(
                                "shortcut-reset-{}",
                                spec.stable_id
                            )))
                            .ghost()
                            .small()
                            .icon(gpui_kit::assets::IconName::RotateCcw)
                            .tooltip(t(loc, TextKey::ShortcutsResetRowTooltip))
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.keymap.reset_action(action_id);
                                    if this.recording_shortcut_action == Some(action_id) {
                                        this.recording_shortcut_action = None;
                                    }
                                    if this
                                        .pending_shortcut_conflict
                                        .as_ref()
                                        .is_some_and(|(a, _, _)| *a == action_id)
                                    {
                                        this.pending_shortcut_conflict = None;
                                    }
                                    this.persist_keymap_async(cx);
                                    cx.notify();
                                },
                            )),
                        );
                    }
                    right_controls = right_controls.child(key_btn);

                    rows.push(
                        h_flex()
                            .px_3()
                            .py_2()
                            .justify_between()
                            .items_center()
                            .gap_3()
                            .child(left_col)
                            .child(right_controls)
                            .into_any_element(),
                    );
                }

                if !rows.is_empty() {
                    col = col
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(cx.theme().muted_foreground)
                                .pt_1()
                                .child(t(loc, category.label_key())),
                        )
                        .child(Self::section_group(rows, cx));
                }
            }

            if !matched_any {
                col = col.child(
                    div()
                        .py_6()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t(loc, TextKey::ShortcutsNoMatches)),
                );
            }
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

/// Strip Windows extended-length verbatim path prefixes (`\\?\` and `\\?\UNC\`) so canonicalized
/// paths match regular drive/UNC paths across daemon and desktop.
fn strip_windows_verbatim_prefix(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.to_string()
    }
}

/// Process-lifetime cached directory containing the running `tmate-desktop` executable.
/// Cached via `OnceLock` so `render()` never performs filesystem syscalls.
fn current_desktop_install_dir() -> Option<&'static std::path::Path> {
    static DIR: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let exe = std::env::current_exe().ok()?;
        let parent = exe.parent()?;
        let canon = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        Some(std::path::PathBuf::from(strip_windows_verbatim_prefix(
            &canon.to_string_lossy(),
        )))
    })
    .as_deref()
}

fn normalize_install_dir_for_compare(p: &std::path::Path) -> String {
    let raw = p.to_string_lossy();
    let stripped = strip_windows_verbatim_prefix(&raw);
    let trimmed = stripped.trim_end_matches(['/', '\\']);
    #[cfg(windows)]
    {
        trimmed.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        trimmed.to_string()
    }
}

/// Compares the running `tmated` executable directory against `tmate-desktop`'s directory.
/// Returns `Some((running_dir, current_dir))` only when both exist and differ.
pub(crate) fn detect_duplicate_install_dirs(
    daemon_exe_path: Option<&str>,
    desktop_dir: Option<&std::path::Path>,
) -> Option<(String, String)> {
    let daemon_exe = daemon_exe_path?.trim();
    if daemon_exe.is_empty() {
        return None;
    }
    let daemon_dir = std::path::Path::new(daemon_exe).parent()?;
    let desktop_dir = desktop_dir?;
    let a = normalize_install_dir_for_compare(daemon_dir);
    let b = normalize_install_dir_for_compare(desktop_dir);
    if a.is_empty() || b.is_empty() || a == b {
        None
    } else {
        Some((
            strip_windows_verbatim_prefix(&daemon_dir.to_string_lossy()),
            strip_windows_verbatim_prefix(&desktop_dir.to_string_lossy()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[::core::prelude::v1::test]
    fn detect_duplicate_install_dirs_matches_same_and_flags_different() {
        assert_eq!(
            detect_duplicate_install_dirs(
                Some("/home/alice/.local/bin/tmated"),
                Some(Path::new("/home/alice/.local/bin")),
            ),
            None
        );
        assert_eq!(
            detect_duplicate_install_dirs(
                Some("/usr/bin/tmated"),
                Some(Path::new("/home/alice/.local/bin")),
            ),
            Some(("/usr/bin".to_string(), "/home/alice/.local/bin".to_string(),))
        );
        assert_eq!(
            detect_duplicate_install_dirs(None, Some(Path::new("/home/alice/.local/bin"))),
            None
        );
        // M-e: Windows canonicalize() produces `\\?\C:\...` verbatim prefix while raw
        // `current_exe()` produces `C:\...`; both must normalize to the same directory.
        assert_eq!(
            detect_duplicate_install_dirs(
                Some(r"C:\Users\alice\.local\bin\tmated.exe"),
                Some(Path::new(r"\\?\C:\Users\alice\.local\bin")),
            ),
            None
        );
        assert_eq!(
            detect_duplicate_install_dirs(
                Some(r"\\?\C:\Users\alice\.local\bin\tmated.exe"),
                Some(Path::new(r"C:\Users\alice\.local\bin")),
            ),
            None
        );
        assert_eq!(
            detect_duplicate_install_dirs(
                Some(r"\\?\UNC\fileserver\share\bin\tmated.exe"),
                Some(Path::new(r"\\fileserver\share\bin")),
            ),
            None
        );
    }
}
