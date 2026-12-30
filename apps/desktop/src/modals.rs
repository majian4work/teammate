//! Interactive modal overlays for Teammate Desktop:
//! - Causal `+ New session` (Target Server -> Folder -> Live-Probed Runtime -> Local Aliases)
//! - `+ Add server…` (saved strictly to Teammate `servers.toml`, never modifying `~/.ssh/config`)
//! - `Setup / Connect…` (GitHub Releases bootstrap + copyable Manual Fallback commands)
//! - `Switch server…` (Handoff) & `Remote verify…` (Read-Only Borrowed GPU Slot)
//! - `Improve Teammate…` (Built-in Self-Evolve planner)

use crate::{ActiveModal, PairMeshTab, QuickSwitcherKind, TmateApp};
use gpui::prelude::FluentBuilder as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _,
    StyledExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::Input,
    menu::{DropdownMenu as _, PopupMenuItem},
    scroll::ScrollableElement as _,
    switch::Switch,
    v_flex,
};
use gpui_kit::*;
use tmate_domain::{ServerSource, ServerStatus};
use tmate_i18n::{TextKey, t};

/// Standard minimum width for modal action buttons so short labels (e.g. "Join", "Save")
/// keep consistent visual weight while longer labels expand naturally.
const MODAL_ACTION_MIN_W: f32 = 88.0;

impl TmateApp {
    pub(crate) fn render_active_modal(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let modal = self.active_modal.clone()?;
        let modal_width = match modal {
            ActiveModal::NewSession => px(480.0),
            ActiveModal::CreateTeam
            | ActiveModal::AddTeamMember
            | ActiveModal::LinkPr
            | ActiveModal::AddBotRule => px(440.0),
            ActiveModal::RenamePane { .. } | ActiveModal::RenameServer { .. } => px(420.0),
            ActiveModal::IncompatibleEntities => px(520.0),
            ActiveModal::QuickSwitcher { .. } => px(560.0),
            ActiveModal::ServerEnv { .. } => px(600.0),
            _ => px(640.0),
        };
        let body = match modal {
            ActiveModal::NewSession => self.render_new_pane_modal(cx).into_any_element(),
            ActiveModal::CreateTeam => self.render_create_team_modal(cx).into_any_element(),
            ActiveModal::AddTeamMember => self.render_add_team_member_modal(cx).into_any_element(),
            ActiveModal::AddServer => self.render_add_server_modal(cx).into_any_element(),
            ActiveModal::SetupServer { server_id } => self
                .render_setup_server_modal(&server_id, cx)
                .into_any_element(),
            ActiveModal::PairMesh => self.render_pair_mesh_modal(cx).into_any_element(),
            ActiveModal::RenamePane { .. } => self.render_rename_pane_modal(cx).into_any_element(),
            ActiveModal::RenameServer { server_id } => self
                .render_rename_server_modal(&server_id, cx)
                .into_any_element(),
            ActiveModal::ServerEnv {
                server_id,
                display_name,
            } => self
                .render_server_env_modal(&server_id, &display_name, cx)
                .into_any_element(),
            ActiveModal::IncompatibleEntities => self
                .render_incompatible_entities_modal(cx)
                .into_any_element(),
            ActiveModal::LinkPr => self.render_link_pr_modal(cx).into_any_element(),
            ActiveModal::AddBotRule => self.render_add_bot_rule_modal(cx).into_any_element(),
            ActiveModal::QuickSwitcher { .. } => {
                self.render_quick_switcher_modal(cx).into_any_element()
            }
        };

        Some(
            div()
                .id("modal-backdrop")
                .occlude()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(cx.theme().overlay)
                .child(
                    v_flex()
                        .w(modal_width)
                        .max_h(px(620.0))
                        .overflow_hidden()
                        .bg(cx.theme().popover)
                        .text_color(cx.theme().popover_foreground)
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius_lg)
                        .shadow_lg()
                        .child(body),
                )
                .into_any_element(),
        )
    }

    fn render_modal_header(
        &self,
        title: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        h_flex()
            .px_4()
            .py_2p5()
            .justify_between()
            .items_center()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(div().text_sm().font_semibold().child(title.into()))
            .child(
                Button::new("modal-close-x")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Close)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close_active_modal(cx);
                    })),
            )
    }

    fn render_new_pane_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let mut online_servers: Vec<tmate_domain::ServerRecord> = self
            .snapshot
            .servers
            .iter()
            .filter(|s| s.status == ServerStatus::Online)
            .cloned()
            .collect();
        online_servers.sort_by(crate::views::cmp_servers_stable);

        let selected_srv = online_servers
            .iter()
            .find(|s| s.id == self.ns_server_id)
            .or_else(|| online_servers.first())
            .cloned();

        let is_online = selected_srv.is_some();
        let container_ok = selected_srv
            .as_ref()
            .map(|s| s.capabilities.container_engine_ready())
            .unwrap_or(false);

        fn server_short_name(loc: tmate_i18n::Locale, srv: &tmate_domain::ServerRecord) -> String {
            let name = crate::views::canonical_server_name(srv, &srv.id);
            if srv.is_local_alias {
                format!("{name} {}", t(loc, TextKey::ServerLocalAliasSuffix))
            } else if srv.id == "local" {
                t(loc, TextKey::LocalServerLabel).to_string()
            } else {
                name.to_string()
            }
        }

        let selected_name = selected_srv
            .as_ref()
            .map(|s| server_short_name(loc, s))
            .unwrap_or_else(|| self.ns_server_id.clone());
        let trigger_label = format!("● {selected_name}");
        let weak = cx.weak_entity();
        let current_server_id = selected_srv
            .as_ref()
            .map(|s| s.id.clone())
            .unwrap_or_else(|| self.ns_server_id.clone());
        let picker_server_id = current_server_id.clone();

        let server_picker =
            Button::new("ns-srv-picker")
                .outline()
                .small()
                .w_full()
                .justify_between()
                .label(trigger_label)
                .icon(IconName::ChevronDown)
                .dropdown_menu(move |mut menu, _window, _cx| {
                    for srv in &online_servers {
                        let sid = srv.id.clone();
                        let weak = weak.clone();
                        menu = menu.item(
                            PopupMenuItem::new(format!("● {}", server_short_name(loc, srv)))
                                .checked(sid == picker_server_id)
                                .on_click(move |_, window, cx| {
                                    let sid = sid.clone();
                                    _ = weak.update(cx, |this, cx| {
                                        this.select_new_pane_server(sid, window, cx);
                                    });
                                }),
                        );
                    }
                    let weak_add = weak.clone();
                    menu = menu.separator().item(
                        PopupMenuItem::new(t(loc, TextKey::AddServer)).on_click(move |_, _, cx| {
                            _ = weak_add.update(cx, |this, cx| {
                                this.open_add_machine_modal(cx);
                            });
                        }),
                    );
                    menu
                });

        let is_local_server = selected_srv
            .as_ref()
            .map(|s| s.id == "local" || s.is_local_alias)
            .unwrap_or(self.ns_server_id == "local");
        let recent_dirs = self.recent_dirs_for_server(&self.ns_server_id);
        let raw_cwd = self.ns_cwd_input.read(cx).value().to_string();
        let cwd_trimmed = raw_cwd.trim();
        let existing_ws = self.existing_workspace_for_dir(&current_server_id, cwd_trimmed);
        let can_submit = is_online && !cwd_trimmed.is_empty();
        let mut cwd_row = h_flex().gap_2().items_center().child(
            div()
                .flex_1()
                .min_w_0()
                .child(Input::new(&self.ns_cwd_input).small()),
        );
        if is_local_server {
            cwd_row = cwd_row.child(
                Button::new("ns-browse-folder")
                    .outline()
                    .small()
                    .icon(IconName::Folder)
                    .label(t(loc, TextKey::BrowseFolder))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.browse_local_folder(window, cx);
                    })),
            );
        }

        let mut dir_section = v_flex()
            .gap_1p5()
            .child(
                div()
                    .text_xs()
                    .font_medium()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::WorkingDirectory)),
            )
            .child(cwd_row);

        if let Some(ws) = existing_ws {
            let hint = t(loc, TextKey::NewWorkspaceExistingDirHint)
                .replace("{name}", &ws.name)
                .replace("{addr}", &ws.short_label());
            dir_section = dir_section.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(hint),
            );
        }

        if !recent_dirs.is_empty() {
            let mut recent_row = h_flex().flex_wrap().gap_1();
            for (idx, dir) in recent_dirs.into_iter().enumerate() {
                let pick = dir.clone();
                let label = crate::shorten_path_display(&dir);
                recent_row = recent_row.child(
                    Button::new(("ns-recent-dir", idx))
                        .outline()
                        .xsmall()
                        .label(label)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.ns_cwd_input
                                .update(cx, |s, cx| s.set_value(pick.clone(), window, cx));
                            cx.notify();
                        })),
                );
            }
            dir_section = dir_section.child(recent_row);
        }

        let adv_expanded = self.ns_advanced_expanded;
        let mut adv_body = v_flex().gap_2().pt_1().child(
            v_flex()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t(loc, TextKey::WorkspaceNameOptionalLabel)),
                )
                .child(Input::new(&self.ns_title_input).small()),
        );

        if container_ok {
            adv_body = adv_body.child(
                Button::new("ns-devcontainer-toggle")
                    .outline()
                    .xsmall()
                    .selected(self.ns_use_devcontainer)
                    .label(t(loc, TextKey::IsolateDevContainerLabel))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.ns_use_devcontainer = !this.ns_use_devcontainer;
                        cx.notify();
                    })),
            );
        }

        if let Some(srv) = &selected_srv
            && !srv.path_aliases.is_empty()
        {
            let mut alias_row = h_flex().flex_wrap().gap_1();
            for (idx, alias) in srv.path_aliases.iter().enumerate() {
                let aname = alias.name.clone();
                let picked = self.ns_selected_aliases.contains(&aname);
                alias_row = alias_row.child(
                    Button::new(("ns-alias", idx))
                        .outline()
                        .xsmall()
                        .selected(picked)
                        .label(format!(".tm/{} -> {}", alias.name, alias.local_path))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(pos) =
                                this.ns_selected_aliases.iter().position(|x| x == &aname)
                            {
                                this.ns_selected_aliases.remove(pos);
                            } else {
                                this.ns_selected_aliases.push(aname.clone());
                            }
                            cx.notify();
                        })),
                );
            }
            adv_body = adv_body.child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(t(loc, TextKey::ServerLocalPathAliasesLabel)),
                    )
                    .child(alias_row),
            );
        }

        let content = v_flex()
            .w_full()
            .p_4()
            .gap_3()
            .child(
                v_flex()
                    .gap_1p5()
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(cx.theme().muted_foreground)
                            .child(t(loc, TextKey::ServerLabel)),
                    )
                    .child(server_picker),
            )
            .child(dir_section)
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex().items_center().child(
                            Button::new("ns-toggle-advanced")
                                .ghost()
                                .xsmall()
                                .icon(if adv_expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .label(t(loc, TextKey::AdvancedLabel))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.ns_advanced_expanded = !this.ns_advanced_expanded;
                                    cx.notify();
                                })),
                        ),
                    )
                    .when(adv_expanded, |this| this.child(adv_body)),
            );

        v_flex()
            .w_full()
            .overflow_hidden()
            .child(self.render_modal_header(t(loc, TextKey::NewWorkspace), cx))
            .child(content)
            .child(
                h_flex()
                    .px_4()
                    .py_3()
                    .justify_end()
                    .gap_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        Button::new("ns-cancel")
                            .outline()
                            .small()
                            .min_w(px(MODAL_ACTION_MIN_W))
                            .label(t(loc, TextKey::ActionCancel))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_modal = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("ns-submit")
                            .primary()
                            .small()
                            .min_w(px(MODAL_ACTION_MIN_W))
                            .disabled(!can_submit)
                            .label(if existing_ws.is_some() {
                                t(loc, TextKey::ActionOpenTab)
                            } else {
                                t(loc, TextKey::ActionStartPane)
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_new_pane(window, cx);
                            })),
                    ),
            )
    }

    fn render_add_server_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let raw_ssh = self.add_srv_ssh_cmd_input.read(cx).value().to_string();
        let parsed_preview = crate::parse_ssh_command(&raw_ssh).map(|p| {
            let mut parts = Vec::new();
            if let Some(u) = &p.user {
                parts.push(format!("{u}@{}", p.hostname));
            } else {
                parts.push(p.hostname.clone());
            }
            if let Some(port) = p.port {
                parts.push(format!("port {port}"));
            }
            if let Some(key) = &p.identity_file {
                parts.push(format!("key {key}"));
            }
            format!("→ {}", parts.join(" · "))
        });

        let all_offline: Vec<(usize, &tmate_domain::ServerRecord)> = self
            .snapshot
            .servers
            .iter()
            .enumerate()
            .filter(|(_, s)| s.status != ServerStatus::Online)
            .collect();
        let total_offline = all_offline.len();

        let search_query = self.add_srv_search_input.read(cx).value().to_string();
        let search_trimmed = search_query.trim();
        let offline_servers: Vec<(usize, &tmate_domain::ServerRecord)> =
            if search_trimmed.is_empty() {
                all_offline
            } else {
                let mut scored: Vec<(i32, usize, &tmate_domain::ServerRecord)> = all_offline
                    .into_iter()
                    .filter_map(|(idx, srv)| {
                        let haystack = if let Some(ssh) = &srv.ssh {
                            format!(
                                "{} {} {} {} {}",
                                srv.display_name,
                                srv.id,
                                ssh.host_alias,
                                ssh.hostname,
                                ssh.user.as_deref().unwrap_or("")
                            )
                        } else {
                            format!("{} {}", srv.display_name, srv.id)
                        };
                        crate::fuzzy_match_score(search_trimmed, &haystack)
                            .map(|score| (score, idx, srv))
                    })
                    .collect();
                scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                scored.into_iter().map(|(_, idx, srv)| (idx, srv)).collect()
            };

        const ROW_H: f32 = 48.0;
        const ROW_GAP: f32 = 6.0;
        const ROW_STEP: f32 = ROW_H + ROW_GAP;
        const MAX_VISIBLE_ROWS: usize = 5;

        let mut offline_list = v_flex().w_full().pr_3().gap(px(ROW_GAP));

        if offline_servers.is_empty() {
            offline_list = offline_list.child(
                div()
                    .py_3()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(if search_trimmed.is_empty() {
                        "No unconnected machines found in ~/.ssh/config."
                    } else {
                        t(loc, TextKey::NoMatchingSshServers)
                    }),
            );
        } else {
            for (idx, srv) in &offline_servers {
                let sid_setup = srv.id.clone();
                let sid_rm = srv.id.clone();
                let ssh_detail = if let Some(ssh) = &srv.ssh {
                    let user_prefix = ssh
                        .user
                        .as_deref()
                        .map(|u| format!("{u}@"))
                        .unwrap_or_default();
                    let port_suffix = ssh.port.map(|p| format!(" -p {p}")).unwrap_or_default();
                    format!("ssh {user_prefix}{}{port_suffix}", ssh.hostname)
                } else {
                    srv.id.clone()
                };

                let mut actions = h_flex().items_center().gap_1().flex_shrink_0();
                if srv.source == ServerSource::Custom {
                    actions = actions.child(
                        Button::new(("add-m-rm", *idx))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip(t(loc, TextKey::ActionRemoveServer))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove_server(sid_rm.clone(), cx);
                            })),
                    );
                }
                actions = actions.child(
                    Button::new(("add-m-setup", *idx))
                        .primary()
                        .small()
                        .min_w(px(MODAL_ACTION_MIN_W))
                        .label(t(loc, TextKey::SetupServer))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.connect_server(sid_setup.clone(), cx);
                        })),
                );

                offline_list = offline_list.child(
                    h_flex()
                        .h(px(ROW_H))
                        .flex_shrink_0()
                        .px_2p5()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .items_center()
                                .gap_2()
                                .child(
                                    Icon::new(gpui_kit::assets::IconName::Server)
                                        .size(px(13.0))
                                        .text_color(cx.theme().muted_foreground),
                                )
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_semibold()
                                                .truncate()
                                                .child(srv.display_name.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .truncate()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(ssh_detail),
                                        ),
                                ),
                        )
                        .child(actions),
                );
            }
        }

        let fixed_visible_rows = total_offline.min(MAX_VISIBLE_ROWS);
        let viewport_h = (fixed_visible_rows as f32) * ROW_H
            + ((fixed_visible_rows.saturating_sub(1)) as f32) * ROW_GAP;
        let offline_scroll = if offline_servers.is_empty() {
            div()
                .w_full()
                .when(total_offline > 0, |el| el.h(px(viewport_h)))
                .child(offline_list)
                .into_any_element()
        } else {
            let total_rows = offline_servers.len();
            let max_row = total_rows.saturating_sub(fixed_visible_rows);
            let scroll_handle = self.add_srv_scroll_handle.clone();
            div()
                .id("add-srv-offline-scroll")
                .w_full()
                .h(px(viewport_h))
                .overflow_y_scroll()
                .track_scroll(&self.add_srv_scroll_handle)
                .vertical_scrollbar(&self.add_srv_scroll_handle)
                .on_scroll(move |ev: &ScrollEvent, _, cx| {
                    let dy = match ev.delta {
                        ScrollDelta::Lines(p) => p.y,
                        ScrollDelta::Pixels(p) => f32::from(p.y),
                    };
                    if dy == 0.0 || max_row == 0 {
                        return;
                    }
                    let cur_y = -f32::from(scroll_handle.offset().y);
                    let cur_row = (cur_y / ROW_STEP).round().max(0.0) as usize;
                    let next_row = if dy < 0.0 {
                        (cur_row + 1).min(max_row)
                    } else {
                        cur_row.saturating_sub(1)
                    };
                    scroll_handle.set_offset(point(px(0.0), px(-(next_row as f32) * ROW_STEP)));
                    cx.stop_propagation();
                })
                .child(offline_list)
                .into_any_element()
        };

        let is_verifying = matches!(
            self.add_srv_verify_state,
            crate::AddServerVerifyState::Verifying
        );
        let verify_error = match &self.add_srv_verify_state {
            crate::AddServerVerifyState::Failed {
                friendly_error,
                raw_detail,
                details_expanded,
                copied,
            } => Some((
                friendly_error.clone(),
                raw_detail.clone(),
                *details_expanded,
                *copied,
            )),
            _ => None,
        };

        v_flex()
            .w_full()
            .overflow_hidden()
            .child(self.render_modal_header(t(loc, TextKey::AddServer), cx))
            .child(
                v_flex()
                    .p_4()
                    .gap_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        h_flex()
                            .w_full()
                            .pr(px(23.0))
                            .items_center()
                            .gap_2()
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.add_srv_ssh_cmd_input)
                                        .small()
                                        .disabled(is_verifying),
                                ),
                            )
                            .child(
                                Button::new("add-srv-setup")
                                    .primary()
                                    .small()
                                    .min_w(px(MODAL_ACTION_MIN_W))
                                    .loading(is_verifying)
                                    .disabled(is_verifying)
                                    .label(if is_verifying {
                                        t(loc, TextKey::ConnectingStatus)
                                    } else {
                                        t(loc, TextKey::SetupServer)
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_add_custom_server(true, window, cx);
                                    })),
                            ),
                    )
                    .children(parsed_preview.map(|preview| {
                        div()
                            .text_xs()
                            .text_color(cx.theme().primary)
                            .child(preview)
                    }))
                    .children(verify_error.map(
                        |(friendly_error, raw_detail, details_expanded, copied)| {
                            let has_raw = !raw_detail.trim().is_empty();
                            let raw_for_copy = raw_detail.clone();
                            let mut err_row = h_flex()
                                .w_full()
                                .pr(px(23.0))
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(cx.theme().red)
                                        .child(friendly_error),
                                );
                            if has_raw {
                                let mut btns = h_flex().gap_1().items_center().flex_shrink_0();
                                btns = btns.child(
                                    Button::new("add-srv-err-toggle")
                                        .outline()
                                        .xsmall()
                                        .label(if details_expanded {
                                            t(loc, TextKey::HideDetails)
                                        } else {
                                            t(loc, TextKey::ShowDetails)
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let crate::AddServerVerifyState::Failed {
                                                details_expanded,
                                                ..
                                            } = &mut this.add_srv_verify_state
                                            {
                                                *details_expanded = !*details_expanded;
                                                cx.notify();
                                            }
                                        })),
                                );
                                if details_expanded {
                                    btns = btns.child(
                                        Button::new("add-srv-err-copy")
                                            .outline()
                                            .xsmall()
                                            .label(if copied {
                                                t(loc, TextKey::CopiedDetails)
                                            } else {
                                                t(loc, TextKey::CopyDetails)
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.write_to_clipboard(
                                                    gpui::ClipboardItem::new_string(
                                                        raw_for_copy.clone(),
                                                    ),
                                                );
                                                if let crate::AddServerVerifyState::Failed {
                                                    copied,
                                                    ..
                                                } = &mut this.add_srv_verify_state
                                                {
                                                    *copied = true;
                                                    cx.notify();
                                                }
                                            })),
                                    );
                                }
                                err_row = err_row.child(btns);
                            }
                            let mut box_el = v_flex().w_full().gap_1p5().pt_1().child(err_row);
                            if has_raw && details_expanded {
                                box_el = box_el.child(
                                    div()
                                        .mr(px(23.0))
                                        .px_2()
                                        .py_1p5()
                                        .rounded(cx.theme().radius)
                                        .bg(cx.theme().muted)
                                        .border_1()
                                        .border_color(cx.theme().border)
                                        .text_xs()
                                        .font_family(cx.theme().mono_font_family.clone())
                                        .text_color(cx.theme().muted_foreground)
                                        .child(raw_detail),
                                );
                            }
                            box_el
                        },
                    )),
            )
            .when(total_offline > 0, |el| {
                let count_label = if search_trimmed.is_empty() {
                    format!(
                        "{} ({})",
                        t(loc, TextKey::OfflineAndSshMachines),
                        total_offline
                    )
                } else {
                    format!(
                        "{} ({}/{})",
                        t(loc, TextKey::OfflineAndSshMachines),
                        offline_servers.len(),
                        total_offline
                    )
                };
                el.child(
                    v_flex()
                        .w_full()
                        .p_4()
                        .gap_2()
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(count_label),
                                )
                                .child(
                                    Button::new("add-m-rescan")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::RefreshCw)
                                        .tooltip(t(loc, TextKey::RescanSshConfig))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.refresh_async(cx);
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .pr_3()
                                .child(Input::new(&self.add_srv_search_input).small()),
                        )
                        .child(offline_scroll),
                )
            })
            .child(
                h_flex()
                    .w_full()
                    .px_4()
                    .py_2p5()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .justify_end()
                    .items_center()
                    .child(
                        Button::new("add-srv-pair-mesh")
                            .outline()
                            .xsmall()
                            .label(t(loc, TextKey::ActionPairMesh))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_modal = Some(ActiveModal::PairMesh);
                                cx.notify();
                            })),
                    ),
            )
    }

    fn render_setup_server_modal(
        &self,
        server_id: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let loc = self.locale;
        let sid_lin64 = server_id.to_string();
        let sid_arm64 = server_id.to_string();
        let sid_win64 = server_id.to_string();
        let sid_probe = server_id.to_string();

        let sid_exec = server_id.to_string();

        let is_lin64 = self.bootstrap_os == "linux" && self.bootstrap_arch == "x86_64";
        let is_arm64 = self.bootstrap_os == "linux" && self.bootstrap_arch == "aarch64";
        let is_win64 = self.bootstrap_os == "windows";

        let os_tab_bar = h_flex()
            .w_full()
            .px_4()
            .pt_2()
            .items_center()
            .justify_between()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .id("setup-lin-x64")
                            .px_3()
                            .py_1p5()
                            .text_xs()
                            .font_medium()
                            .border_b_2()
                            .border_color(if is_lin64 {
                                cx.theme().primary
                            } else {
                                cx.theme().transparent
                            })
                            .text_color(if is_lin64 {
                                cx.theme().foreground
                            } else {
                                cx.theme().muted_foreground
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.bootstrap_os = "linux".into();
                                this.bootstrap_arch = "x86_64".into();
                                this.refresh_bootstrap_plan(&sid_lin64, cx);
                                cx.notify();
                            }))
                            .child("Linux x86_64"),
                    )
                    .child(
                        div()
                            .id("setup-lin-arm64")
                            .px_3()
                            .py_1p5()
                            .text_xs()
                            .font_medium()
                            .border_b_2()
                            .border_color(if is_arm64 {
                                cx.theme().primary
                            } else {
                                cx.theme().transparent
                            })
                            .text_color(if is_arm64 {
                                cx.theme().foreground
                            } else {
                                cx.theme().muted_foreground
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.bootstrap_os = "linux".into();
                                this.bootstrap_arch = "aarch64".into();
                                this.refresh_bootstrap_plan(&sid_arm64, cx);
                                cx.notify();
                            }))
                            .child("Linux aarch64"),
                    )
                    .child(
                        div()
                            .id("setup-win-x64")
                            .px_3()
                            .py_1p5()
                            .text_xs()
                            .font_medium()
                            .border_b_2()
                            .border_color(if is_win64 {
                                cx.theme().primary
                            } else {
                                cx.theme().transparent
                            })
                            .text_color(if is_win64 {
                                cx.theme().foreground
                            } else {
                                cx.theme().muted_foreground
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.bootstrap_os = "windows".into();
                                this.bootstrap_arch = "x86_64".into();
                                this.refresh_bootstrap_plan(&sid_win64, cx);
                                cx.notify();
                            }))
                            .child("Windows x86_64"),
                    ),
            )
            .child(
                h_flex()
                    .pb_1()
                    .gap_1()
                    .child(
                        Button::new("setup-ssh-probe")
                            .outline()
                            .xsmall()
                            .disabled(self.bootstrap_busy.is_some())
                            .icon(IconName::RefreshCw)
                            .label(t(loc, TextKey::ProbeOverSshLabel))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.run_remote_ssh_probe(sid_probe.clone(), cx);
                            })),
                    )
                    .child(
                        Button::new("setup-auto-exec")
                            .primary()
                            .xsmall()
                            .disabled(self.bootstrap_busy.is_some())
                            .label(if self.bootstrap_busy.is_some() {
                                "Connecting"
                            } else {
                                "Connect"
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.run_remote_github_bootstrap(sid_exec.clone(), cx);
                            })),
                    ),
            );

        let mut body = v_flex().w_full().p_4().gap_3();

        if let Some(busy_msg) = &self.bootstrap_busy {
            body = body.child(
                div()
                    .p_2()
                    .text_xs()
                    .text_color(cx.theme().primary)
                    .bg(cx.theme().secondary)
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius)
                    .child(busy_msg.clone()),
            );
        }

        if let Some(probe) = &self.bootstrap_probe {
            let color = if probe.reachable {
                cx.theme().green
            } else {
                cx.theme().yellow
            };
            body = body.child(
                div()
                    .p_2()
                    .text_xs()
                    .text_color(color)
                    .bg(cx.theme().secondary)
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius)
                    .child(probe.detail.clone()),
            );
        }

        if let Some(outcome) = &self.bootstrap_outcome {
            let msg = if outcome.succeeded {
                format!("Auto-install succeeded!\n{}", outcome.stdout)
            } else {
                format!(
                    "Automatic GitHub Releases download failed (manual fallback commands shown below):\n{}",
                    outcome.stderr
                )
            };
            body = body.child(
                div()
                    .p_2()
                    .text_xs()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_color(if outcome.succeeded {
                        cx.theme().green
                    } else {
                        cx.theme().red
                    })
                    .bg(cx.theme().secondary)
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius)
                    .child(msg),
            );
        }

        if let Some(plan) = &self.bootstrap_plan {
            let expanded = self.bootstrap_commands_expanded;
            let auto_cmd = plan.auto_ssh_command.clone();
            let scp_block = plan.manual_desktop_scp_commands.join("\n");
            let direct_block = plan.manual_direct_commands.join("\n");
            let scp_copy = scp_block.clone();
            let direct_copy = direct_block.clone();

            body = body
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(cx.theme().muted_foreground)
                                .child(t(loc, TextKey::ManualFallbackTitle)),
                        )
                        .child(
                            Button::new("toggle-setup-commands")
                                .ghost()
                                .xsmall()
                                .icon(if expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .label(if expanded {
                                    "Hide commands"
                                } else {
                                    "Show commands"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.bootstrap_commands_expanded =
                                        !this.bootstrap_commands_expanded;
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    v_flex()
                        .gap_1()
                        .p_2()
                        .bg(cx.theme().secondary)
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .child("1. Auto SSH Download from GitHub Releases"),
                                )
                                .child(
                                    Button::new("copy-auto-ssh")
                                        .outline()
                                        .xsmall()
                                        .icon(IconName::Copy)
                                        .label(t(loc, TextKey::ActionCopy))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                auto_cmd.clone(),
                                            ));
                                            this.banner_message =
                                                Some("Copied auto SSH install command.".into());
                                            cx.notify();
                                        })),
                                ),
                        )
                        .when(expanded, |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_color(cx.theme().muted_foreground)
                                    .child(plan.auto_ssh_command.clone()),
                            )
                        }),
                )
                .child(
                    v_flex()
                        .gap_1()
                        .p_2()
                        .bg(cx.theme().secondary)
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .child(t(loc, TextKey::BootstrapFallbackOptionA)),
                                )
                                .child(
                                    Button::new("copy-scp-fallback")
                                        .outline()
                                        .xsmall()
                                        .icon(IconName::Copy)
                                        .label(t(loc, TextKey::ActionCopy))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                scp_copy.clone(),
                                            ));
                                            this.banner_message = Some(
                                                "Copied Option A (Desktop + SCP) commands.".into(),
                                            );
                                            cx.notify();
                                        })),
                                ),
                        )
                        .when(expanded, |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_color(cx.theme().muted_foreground)
                                    .child(scp_block),
                            )
                        }),
                )
                .child(
                    v_flex()
                        .gap_1()
                        .p_2()
                        .bg(cx.theme().secondary)
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .child(t(loc, TextKey::BootstrapFallbackOptionB)),
                                )
                                .child(
                                    Button::new("copy-direct-fallback")
                                        .outline()
                                        .xsmall()
                                        .icon(IconName::Copy)
                                        .label(t(loc, TextKey::ActionCopy))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                direct_copy.clone(),
                                            ));
                                            this.banner_message =
                                                Some("Copied Option B (Direct) commands.".into());
                                            cx.notify();
                                        })),
                                ),
                        )
                        .when(expanded, |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_color(cx.theme().muted_foreground)
                                    .child(direct_block),
                            )
                        }),
                );
        }

        let server_label = self.server_display_label(server_id);
        v_flex()
            .w_full()
            .overflow_hidden()
            .child(self.render_modal_header(
                format!("{}: {server_label}", t(loc, TextKey::ManualSetupModalTitle)),
                cx,
            ))
            .child(os_tab_bar)
            .child(
                div()
                    .w_full()
                    .h(px(440.0))
                    .overflow_y_scrollbar()
                    .child(body),
            )
    }

    fn render_server_env_modal(
        &self,
        server_id: &str,
        display_name: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let loc = self.locale;
        let title = format!("{display_name} — {}", t(loc, TextKey::ServerCustomEnvTitle));

        let dotenv = &self.snapshot.dotenv_config;
        let global_vars = tmate_domain::parse_dotenv(&dotenv.raw_dotenv);
        let override_vars = dotenv
            .server_overrides
            .get(server_id)
            .map(|r| tmate_domain::parse_dotenv(r))
            .unwrap_or_default();
        let disabled_set: std::collections::BTreeSet<&str> = dotenv
            .server_disabled_keys
            .get(server_id)
            .map(|v| v.iter().map(String::as_str).collect())
            .unwrap_or_default();

        let mut all_keys = std::collections::BTreeSet::new();
        for k in global_vars.keys() {
            all_keys.insert(k.clone());
        }
        for k in override_vars.keys() {
            all_keys.insert(k.clone());
        }

        let mut active_count = 0usize;
        let mut disabled_count = 0usize;
        let mut list = v_flex().w_full().gap_1p5();

        for (idx, key) in all_keys.iter().enumerate() {
            let in_global = global_vars.contains_key(key);
            let in_override = override_vars.contains_key(key);
            let value = override_vars
                .get(key)
                .or_else(|| global_vars.get(key))
                .cloned()
                .unwrap_or_default();
            let is_disabled = disabled_set.contains(key.as_str());
            if is_disabled {
                disabled_count += 1;
            } else {
                active_count += 1;
            }

            let (source_label, source_color) = match (in_global, in_override) {
                (true, true) => (t(loc, TextKey::EnvSourceOverride), cx.theme().primary),
                (false, true) => (t(loc, TextKey::EnvSourceCustom), cx.theme().green),
                _ => (
                    t(loc, TextKey::EnvSourceGlobal),
                    cx.theme().muted_foreground,
                ),
            };

            let sid_toggle = server_id.to_string();
            let key_toggle = key.clone();
            let key_edit = key.clone();
            let val_edit = value.clone();
            let sid_rm = server_id.to_string();
            let key_rm = key.clone();

            let mut actions = h_flex().flex_shrink_0().items_center().gap_1().child(
                Button::new(("srv-env-row-edit", idx))
                    .outline()
                    .xsmall()
                    .label(t(loc, TextKey::ActionEdit))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.prefill_server_env_edit(
                            key_edit.clone(),
                            val_edit.clone(),
                            window,
                            cx,
                        );
                    })),
            );
            if in_override {
                actions = actions.child(
                    Button::new(("srv-env-row-rm", idx))
                        .when(in_global, |b| {
                            b.outline().label(t(loc, TextKey::ActionReset))
                        })
                        .when(!in_global, |b| b.ghost().icon(IconName::Close))
                        .xsmall()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.remove_server_env_override(sid_rm.clone(), key_rm.clone(), cx);
                        })),
                );
            }

            list = list.child(
                h_flex()
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius)
                    .when(is_disabled, |el| el.bg(cx.theme().secondary))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .child(
                                Switch::new(("srv-env-row-sw", idx))
                                    .xsmall()
                                    .checked(!is_disabled)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_server_env_key_enabled(
                                            sid_toggle.clone(),
                                            key_toggle.clone(),
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .font_semibold()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_color(if is_disabled {
                                        cx.theme().muted_foreground
                                    } else {
                                        cx.theme().foreground
                                    })
                                    .child(key.clone()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .text_xs()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_color(cx.theme().muted_foreground)
                                    .child(value),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(source_color)
                                    .child(source_label),
                            ),
                    )
                    .child(actions),
            );
        }

        if all_keys.is_empty() {
            list = list.child(
                div()
                    .py_6()
                    .text_center()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("—"),
            );
        }

        let sid_upsert = server_id.to_string();
        let sid_hook = server_id.to_string();
        let dotenv_global_on = dotenv.enabled;
        let env_hook_on =
            dotenv_global_on && !dotenv.disabled_servers.iter().any(|d| d == server_id);
        let header_title = if disabled_count > 0 {
            format!("{title} ({active_count} active · {disabled_count} disabled)")
        } else {
            format!("{title} ({active_count} active)")
        };

        v_flex()
            .w_full()
            .child(self.render_modal_header(&header_title, cx))
            .child(
                v_flex()
                    .p_3()
                    .gap_2p5()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .px_2p5()
                            .py_1p5()
                            .bg(cx.theme().secondary)
                            .border_1()
                            .border_color(cx.theme().border)
                            .rounded(cx.theme().radius)
                            .child(
                                div()
                                    .text_xs()
                                    .font_medium()
                                    .child(t(loc, TextKey::DotenvHookLabel)),
                            )
                            .child(
                                Switch::new("srv-env-modal-hook")
                                    .xsmall()
                                    .checked(env_hook_on)
                                    .disabled(!dotenv_global_on)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_dotenv_server(sid_hook.clone(), cx);
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .child(
                                v_flex()
                                    .w_full()
                                    .gap_2p5()
                                    .when(!env_hook_on, |el| el.opacity(0.45))
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .child(div().w(px(180.0)).flex_shrink_0().child(
                                                Input::new(&self.server_env_key_input).xsmall(),
                                            ))
                                            .child(div().flex_1().min_w_0().child(
                                                Input::new(&self.server_env_val_input).xsmall(),
                                            ))
                                            .child(
                                                Button::new("srv-env-upsert")
                                                    .primary()
                                                    .xsmall()
                                                    .min_w(px(MODAL_ACTION_MIN_W))
                                                    .label(t(loc, TextKey::ActionSave))
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.upsert_server_env_var(
                                                                sid_upsert.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .h(px(340.0))
                                            .overflow_y_scrollbar()
                                            .child(list),
                                    ),
                            )
                            .when(!env_hook_on, |el| {
                                el.child(
                                    div()
                                        .id("srv-env-disabled-mask")
                                        .occlude()
                                        .absolute()
                                        .inset_0()
                                        .rounded(cx.theme().radius)
                                        .bg(cx.theme().overlay),
                                )
                            }),
                    ),
            )
    }

    fn render_link_pr_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        v_flex()
            .size_full()
            .child(self.render_modal_header(t(loc, TextKey::ActionLinkPr), cx))
            .child(
                v_flex()
                    .p_4()
                    .gap_3()
                    .child(Input::new(&self.pr_repo_input).small())
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .w_24()
                                    .child(Input::new(&self.pr_number_input).small()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .child(Input::new(&self.pr_title_input).small()),
                            ),
                    )
                    .child(
                        h_flex()
                            .pt_1()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("modal-link-pr-cancel")
                                    .outline()
                                    .small()
                                    .min_w(px(MODAL_ACTION_MIN_W))
                                    .label(t(loc, TextKey::ActionCancel))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.active_modal = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("modal-link-pr-submit")
                                    .primary()
                                    .small()
                                    .min_w(px(MODAL_ACTION_MIN_W))
                                    .label(t(loc, TextKey::ActionLinkPr))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_link_pr(window, cx);
                                    })),
                            ),
                    ),
            )
    }

    fn render_add_bot_rule_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        v_flex()
            .size_full()
            .child(self.render_modal_header(t(loc, TextKey::ActionAddBot), cx))
            .child(
                v_flex()
                    .p_4()
                    .gap_3()
                    .child(Input::new(&self.bot_name_input).small())
                    .child(Input::new(&self.bot_cron_input).small())
                    .child(Input::new(&self.bot_precheck_input).small())
                    .child(
                        h_flex()
                            .pt_1()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("modal-add-bot-cancel")
                                    .outline()
                                    .small()
                                    .min_w(px(MODAL_ACTION_MIN_W))
                                    .label(t(loc, TextKey::ActionCancel))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.active_modal = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("modal-add-bot-submit")
                                    .primary()
                                    .small()
                                    .min_w(px(MODAL_ACTION_MIN_W))
                                    .label(t(loc, TextKey::ActionAddBot))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_add_bot_rule(window, cx);
                                    })),
                            ),
                    ),
            )
    }

    fn render_rename_pane_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        v_flex()
            .size_full()
            .child(self.render_modal_header(t(loc, TextKey::RenamePane), cx))
            .child(
                v_flex()
                    .p_4()
                    .gap_2()
                    .child(Input::new(&self.rename_session_input).small()),
            )
            .child(
                h_flex()
                    .px_4()
                    .py_3()
                    .justify_end()
                    .gap_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        Button::new("rename-pane-cancel")
                            .outline()
                            .small()
                            .min_w(px(MODAL_ACTION_MIN_W))
                            .label(t(loc, TextKey::ActionCancel))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_modal = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("rename-pane-save")
                            .primary()
                            .small()
                            .min_w(px(MODAL_ACTION_MIN_W))
                            .label(t(loc, TextKey::ActionSave))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirm_rename_pane(cx);
                            })),
                    ),
            )
    }

    fn render_rename_server_modal(
        &self,
        server_id: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let loc = self.locale;
        let current_input = self.rename_server_input.read(cx).value().to_string();
        let validation = self.validate_rename_server_input(server_id, &current_input);
        let (hint_text, is_err) = match &validation {
            Ok(_) => (t(loc, TextKey::ServerNameRuleHint), false),
            Err(key) => (t(loc, *key), true),
        };
        let hint_color = if is_err {
            cx.theme().red
        } else {
            cx.theme().muted_foreground
        };

        v_flex()
            .size_full()
            .child(self.render_modal_header(t(loc, TextKey::RenameServer), cx))
            .child(
                v_flex()
                    .p_4()
                    .gap_2()
                    .child(Input::new(&self.rename_server_input).small())
                    .child(div().text_xs().text_color(hint_color).child(hint_text)),
            )
            .child(
                h_flex()
                    .px_4()
                    .py_3()
                    .justify_end()
                    .gap_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        Button::new("rename-server-cancel")
                            .outline()
                            .small()
                            .min_w(px(MODAL_ACTION_MIN_W))
                            .label(t(loc, TextKey::ActionCancel))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_modal = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("rename-server-save")
                            .primary()
                            .small()
                            .disabled(is_err)
                            .min_w(px(MODAL_ACTION_MIN_W))
                            .label(t(loc, TextKey::ActionSave))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirm_rename_server(cx);
                            })),
                    ),
            )
    }

    fn render_incompatible_entities_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let report = &self.snapshot.incompatible;
        let proto_ver = if report.local_protocol_version > 0 {
            report.local_protocol_version
        } else {
            tmate_protocol::PROTOCOL_VERSION
        };
        let min_proto = if report.min_supported_protocol > 0 {
            report.min_supported_protocol
        } else {
            tmate_protocol::MIN_COMPAT_PROTOCOL_VERSION
        };

        let mut list = v_flex()
            .gap_1p5()
            .max_h(px(260.))
            .pr_3()
            .overflow_y_scrollbar();
        for (idx, peer) in report.peers.iter().enumerate() {
            let title = super::views::format_incompatible_peer_title(peer);
            let summary =
                super::views::format_incompatible_peer_summary(peer, min_proto, proto_ver, loc);
            let raw_reason = (!peer.reason.trim().is_empty()).then(|| peer.reason.clone());
            list = list.child(
                v_flex()
                    .id(("compat-modal-peer", idx))
                    .p_2()
                    .gap_0p5()
                    .rounded(cx.theme().radius)
                    .bg(cx.theme().secondary)
                    .when_some(raw_reason, |el, tip| {
                        el.tooltip(move |window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(tip.clone())
                                .build(window, cx)
                        })
                    })
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(cx.theme().foreground)
                            .child(title),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(summary),
                    ),
            );
        }
        for runner in &report.runners {
            list = list.child(
                v_flex()
                    .p_2()
                    .gap_0p5()
                    .rounded(cx.theme().radius)
                    .bg(cx.theme().secondary)
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(cx.theme().foreground)
                            .child(format!(
                                "{} {} (PID {}, {} v{})",
                                t(loc, TextKey::CompatRunnerLabel),
                                runner.runner_id,
                                runner.pid,
                                t(loc, TextKey::ProtocolLabel),
                                runner.protocol_version
                            )),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(runner.reason.clone()),
                    ),
            );
        }
        if report.peers.is_empty() && report.runners.is_empty() {
            list = list.child(
                div()
                    .p_3()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::CompatModalDesc)),
            );
        }

        v_flex()
            .child(
                h_flex()
                    .px_4()
                    .py_3()
                    .justify_between()
                    .items_center()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::new(IconName::TriangleAlert)
                                    .size(px(15.))
                                    .text_color(cx.theme().yellow),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .child(t(loc, TextKey::CompatModalTitle)),
                            ),
                    )
                    .child(
                        Button::new("compat-modal-close")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.ignore_incompatible_and_continue(cx);
                            })),
                    ),
            )
            .child(
                v_flex().p_4().gap_3().child(list).child(
                    h_flex().justify_end().gap_2().pt_1().child(
                        Button::new("compat-modal-go-servers")
                            .primary()
                            .small()
                            .label(t(loc, TextKey::CompatActionGoToServersUpdate))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.go_to_servers_to_update_incompatible(cx);
                            })),
                    ),
                ),
            )
    }

    fn render_quick_switcher_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let commands_mode = self.quick_switcher_effective_commands_mode(cx);
        let has_query = !self.quick_switcher_input.read(cx).value().trim().is_empty();
        let items = self.quick_switcher_items(cx);
        let selected = if items.is_empty() {
            0
        } else {
            self.quick_switcher_selected.min(items.len() - 1)
        };
        let modal_title = if commands_mode {
            t(loc, TextKey::CommandPaletteTitle)
        } else {
            t(loc, TextKey::QuickSwitcherTitle)
        };
        let empty_text = if commands_mode {
            t(loc, TextKey::CommandPaletteEmpty)
        } else {
            t(loc, TextKey::QuickSwitcherEmpty)
        };

        let mut list = v_flex().w_full().pr_3();
        if items.is_empty() {
            list = list.child(
                div()
                    .px_3()
                    .py_6()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(empty_text),
            );
        } else {
            let mut last_group: Option<String> = None;
            for (idx, item) in items.into_iter().enumerate() {
                if !commands_mode
                    && !has_query
                    && !item.group_label.is_empty()
                    && last_group.as_deref() != Some(item.group_label.as_str())
                {
                    list = list.child(
                        div()
                            .h(px(crate::QUICK_SWITCHER_GROUP_HEADER_HEIGHT))
                            .flex()
                            .items_end()
                            .px_2p5()
                            .pb(px(4.0))
                            .text_xs()
                            .font_medium()
                            .text_color(cx.theme().muted_foreground)
                            .child(item.group_label.clone()),
                    );
                    last_group = Some(item.group_label.clone());
                }

                let is_selected = idx == selected;
                let action = item.action.clone();
                let icon_name = match item.kind {
                    QuickSwitcherKind::Pane if item.is_agent => IconName::Bot,
                    QuickSwitcherKind::Pane => IconName::SquareTerminal,
                    QuickSwitcherKind::Action => IconName::ArrowRight,
                };

                let row = h_flex()
                    .id(SharedString::from(item.id))
                    .h(px(crate::QUICK_SWITCHER_ROW_HEIGHT))
                    .px_2p5()
                    .gap_2p5()
                    .items_center()
                    .rounded(cx.theme().radius)
                    .when(is_selected, |el| el.bg(cx.theme().secondary))
                    .hover(|s| s.bg(cx.theme().secondary))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.execute_quick_switcher_action(action.clone(), window, cx);
                    }))
                    .child(
                        div()
                            .w(px(16.0))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_color(if item.is_active {
                                cx.theme().primary
                            } else {
                                cx.theme().muted_foreground
                            })
                            .child(Icon::new(icon_name).size(px(14.0))),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .items_baseline()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .max_w(px(260.0))
                                    .text_xs()
                                    .font_medium()
                                    .text_color(cx.theme().foreground)
                                    .truncate()
                                    .child(item.title),
                            )
                            .when(!item.meta.is_empty(), |el| {
                                el.child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .truncate()
                                        .child(item.meta),
                                )
                            }),
                    )
                    .when(!item.right_label.is_empty(), |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .max_w(px(140.0))
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .truncate()
                                .child(item.right_label),
                        )
                    });

                list = list.child(row);
            }
        }

        v_flex()
            .w_full()
            .child(self.render_modal_header(modal_title, cx))
            .child(
                v_flex()
                    .p_4()
                    .gap_2p5()
                    .child(Input::new(&self.quick_switcher_input).small())
                    .child(
                        div()
                            .id("quick-switcher-list")
                            .max_h(px(crate::QUICK_SWITCHER_VIEWPORT_HEIGHT))
                            .overflow_y_scroll()
                            .track_scroll(&self.quick_switcher_scroll_handle)
                            .vertical_scrollbar(&self.quick_switcher_scroll_handle)
                            .child(list),
                    ),
            )
    }

    fn render_pair_mesh_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let is_invite = self.pair_mesh_tab == PairMeshTab::Invite;

        let tab_bar = h_flex()
            .px_4()
            .pt_3()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .id("pair-tab-invite")
                    .px_3()
                    .py_1p5()
                    .text_xs()
                    .font_medium()
                    .border_b_2()
                    .border_color(if is_invite {
                        cx.theme().primary
                    } else {
                        cx.theme().transparent
                    })
                    .text_color(if is_invite {
                        cx.theme().foreground
                    } else {
                        cx.theme().muted_foreground
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.pair_mesh_tab = PairMeshTab::Invite;
                        cx.notify();
                    }))
                    .child(t(loc, TextKey::PairMeshTabInvite)),
            )
            .child(
                div()
                    .id("pair-tab-join")
                    .px_3()
                    .py_1p5()
                    .text_xs()
                    .font_medium()
                    .border_b_2()
                    .border_color(if !is_invite {
                        cx.theme().primary
                    } else {
                        cx.theme().transparent
                    })
                    .text_color(if !is_invite {
                        cx.theme().foreground
                    } else {
                        cx.theme().muted_foreground
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.pair_mesh_tab = PairMeshTab::Join;
                        cx.notify();
                    }))
                    .child(t(loc, TextKey::PairMeshTabJoin)),
            );

        let mut body = v_flex()
            .flex_1()
            .min_h_0()
            .p_4()
            .gap_3()
            .overflow_y_scrollbar();

        if is_invite {
            let invite_action = match self.mesh_generated_token.as_ref() {
                None => h_flex()
                    .justify_start()
                    .items_center()
                    .child(
                        Button::new("pair-gen-token")
                            .primary()
                            .small()
                            .min_w(px(MODAL_ACTION_MIN_W))
                            .label(t(loc, TextKey::ActionGenerateJoinToken))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.generate_mesh_join_token(cx);
                            })),
                    )
                    .into_any_element(),
                Some((tok, addr)) => {
                    let cmd = format!("tmate join {addr} --token {tok}");
                    let cmd_copy = cmd.clone();
                    v_flex()
                        .p_3()
                        .gap_1p5()
                        .bg(cx.theme().secondary)
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .child(
                            div()
                                .text_xs()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_color(cx.theme().green)
                                .child(cmd),
                        )
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(format!(
                                            "{}: {addr} · {}: {tok}",
                                            t(loc, TextKey::PairMeshServerAddrLabel),
                                            t(loc, TextKey::PairMeshTokenLabel)
                                        )),
                                )
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .child(
                                            Button::new("pair-regen-token")
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::RefreshCw)
                                                .tooltip(t(loc, TextKey::ActionGenerateJoinToken))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.generate_mesh_join_token(cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("pair-copy-cmd")
                                                .outline()
                                                .xsmall()
                                                .icon(IconName::Copy)
                                                .label(t(loc, TextKey::ActionCopy))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.banner_message = Some(
                                                        t(loc, TextKey::CopiedMeshJoinCommand)
                                                            .to_string(),
                                                    );
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(cmd_copy.clone()),
                                                    );
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                        .into_any_element()
                }
            };

            body = body
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t(loc, TextKey::PairMeshInviteHint)),
                )
                .child(invite_action);

            if let Some(st) = &self.snapshot.status {
                body = body.child(
                    div()
                        .text_xs()
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_color(cx.theme().muted_foreground)
                        .child(format!(
                            "{}: {} · {}: {}",
                            t(loc, TextKey::PairMeshThisServerLabel),
                            self.local_server_slug(),
                            t(loc, TextKey::PairMeshMtlsListenerLabel),
                            st.mesh_listen_addr.as_deref().unwrap_or("disabled")
                        )),
                );
            }
        } else {
            body = body
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t(loc, TextKey::PairMeshJoinHint)),
                )
                .child(
                    v_flex()
                        .p_3()
                        .gap_2()
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(t(loc, TextKey::PairMeshPeerAddrLabel)),
                        )
                        .child(Input::new(&self.mesh_peer_addr_input).small())
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(t(loc, TextKey::PairMeshTokenLabel)),
                        )
                        .child(Input::new(&self.mesh_peer_token_input).small())
                        .child(
                            h_flex().pt_1().justify_end().child(
                                Button::new("pair-join-btn")
                                    .primary()
                                    .small()
                                    .min_w(px(MODAL_ACTION_MIN_W))
                                    .label(t(loc, TextKey::ActionJoinPeer))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_join_mesh_peer(window, cx);
                                    })),
                            ),
                        ),
                );
        }

        v_flex()
            .size_full()
            .child(self.render_modal_header(t(loc, TextKey::ActionPairMesh), cx))
            .child(tab_bar)
            .child(body)
    }
}
