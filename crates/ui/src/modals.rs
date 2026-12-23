//! Interactive modal overlays for Teammate Desktop:
//! - Causal `+ New session` (Target Server -> Folder -> Live-Probed Runtime -> Local Aliases)
//! - `+ Add server…` (saved strictly to Teammate `servers.toml`, never modifying `~/.ssh/config`)
//! - `Setup / Connect…` (GitHub Releases bootstrap + copyable Manual Fallback commands)
//! - `Switch server…` (Handoff) & `Remote verify…` (Read-Only Borrowed GPU Slot)
//! - `Improve Teammate…` (Built-in Self-Evolve planner)

use crate::{ActiveModal, SwitchMode, TeammateApp};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Selectable as _, Sizable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::Input,
    menu::{DropdownMenu as _, PopupMenuItem},
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit::*;
use teammate_domain::{RuntimeKind, ServerStatus};
use teammate_i18n::{TextKey, t};

impl TeammateApp {
    pub(crate) fn render_active_modal(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let modal = self.active_modal.clone()?;
        let body = match modal {
            ActiveModal::NewSession => self.render_new_session_modal(cx).into_any_element(),
            ActiveModal::AddServer => self.render_add_server_modal(cx).into_any_element(),
            ActiveModal::SetupServer { server_id } => self
                .render_setup_server_modal(&server_id, cx)
                .into_any_element(),
            ActiveModal::PairMesh => self.render_pair_mesh_modal(cx).into_any_element(),
            ActiveModal::SwitchServer { mode } => {
                self.render_switch_server_modal(mode, cx).into_any_element()
            }
            ActiveModal::SelfEvolve => self.render_self_evolve_modal(cx).into_any_element(),
        };

        Some(
            div()
                .id("modal-backdrop")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(cx.theme().overlay)
                .child(
                    v_flex()
                        .w(px(640.0))
                        .max_h(px(680.0))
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
        subtitle: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        h_flex()
            .px_4()
            .py_3()
            .justify_between()
            .items_center()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                v_flex()
                    .gap_0p5()
                    .child(div().text_sm().font_semibold().child(title.into()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(subtitle.into()),
                    ),
            )
            .child(
                Button::new("modal-close-x")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Close)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.active_modal = None;
                        cx.notify();
                    })),
            )
    }

    fn render_new_session_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let selected_srv = self
            .snapshot
            .servers
            .iter()
            .find(|s| s.id == self.ns_server_id)
            .or_else(|| self.snapshot.servers.first());

        let is_online = selected_srv
            .map(|s| s.status == ServerStatus::Online)
            .unwrap_or(false);
        let caps = selected_srv.map(|s| &s.capabilities);
        let copilot_ok = caps.map(|c| c.copilot_cli.installed).unwrap_or(false);
        let opencode_ok = caps.map(|c| c.opencode.installed).unwrap_or(false);
        let container_ok = caps.map(|c| c.container_engine_ready()).unwrap_or(false);

        let mut servers_sorted: Vec<teammate_domain::ServerRecord> = self.snapshot.servers.clone();
        servers_sorted.sort_by(|a, b| {
            let a_online = a.status == ServerStatus::Online;
            let b_online = b.status == ServerStatus::Online;
            b_online.cmp(&a_online).then_with(|| a.id.cmp(&b.id))
        });

        fn server_label(loc: teammate_i18n::Locale, srv: &teammate_domain::ServerRecord) -> String {
            let dot = if srv.status == ServerStatus::Online {
                "●"
            } else {
                "○"
            };
            if srv.is_local_alias {
                format!(
                    "{dot} {} {}",
                    srv.id,
                    t(loc, TextKey::ServerLocalAliasSuffix)
                )
            } else {
                format!("{dot} {}", srv.id)
            }
        }

        let trigger_label = selected_srv
            .map(|s| server_label(loc, s))
            .unwrap_or_else(|| self.ns_server_id.clone());
        let weak = cx.weak_entity();
        let current_server_id = self.ns_server_id.clone();
        let server_picker = Button::new("ns-srv-picker")
            .outline()
            .small()
            .w_full()
            .justify_between()
            .label(trigger_label)
            .icon(IconName::ChevronDown)
            .dropdown_menu(move |mut menu, _window, _cx| {
                let mut last_was_online: Option<bool> = None;
                for srv in &servers_sorted {
                    let is_online = srv.status == ServerStatus::Online;
                    if last_was_online != Some(is_online) {
                        if last_was_online.is_some() {
                            menu = menu.separator();
                        }
                        menu = menu.label(if is_online {
                            t(loc, TextKey::ServerGroupOnline)
                        } else {
                            t(loc, TextKey::ServerGroupOther)
                        });
                    }
                    last_was_online = Some(is_online);

                    let sid = srv.id.clone();
                    let weak = weak.clone();
                    menu = menu.item(
                        PopupMenuItem::new(server_label(loc, srv))
                            .checked(sid == current_server_id)
                            .on_click(move |_, window, cx| {
                                let sid = sid.clone();
                                _ = weak.update(cx, |this, cx| {
                                    this.select_new_session_server(sid, window, cx);
                                });
                            }),
                    );
                }
                menu
            });

        let mut content = v_flex()
            .flex_1()
            .min_h_0()
            .p_4()
            .gap_3()
            .overflow_y_scrollbar()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .child("1. Target Server (Local, ~/.ssh/config & Custom)"),
                    )
                    .child(server_picker),
            );

        if !is_online {
            let target_id = self.ns_server_id.clone();
            content = content.child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .bg(cx.theme().secondary)
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius)
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(cx.theme().yellow)
                            .child(format!(
                                "Server '{}' is not initialized with teammated yet.",
                                target_id
                            )),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("Bootstrap via GitHub Releases (with automatic manual SCP/curl fallback if blocked)."),
                    )
                    .child(
                        Button::new("ns-open-setup")
                            .primary()
                            .small()
                            .label(t(loc, TextKey::SetupServer))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_setup_server_modal(target_id.clone(), cx);
                            })),
                    ),
            );
        } else {
            let copilot_label = if copilot_ok {
                format!(
                    "copilot-cli ({})",
                    caps.and_then(|c| c.copilot_cli.version.as_deref())
                        .unwrap_or("installed")
                )
            } else {
                "copilot-cli (not installed)".to_string()
            };
            let opencode_label = if opencode_ok {
                format!(
                    "opencode ({})",
                    caps.and_then(|c| c.opencode.version.as_deref())
                        .unwrap_or("installed")
                )
            } else {
                "opencode (not installed)".to_string()
            };

            let mut alias_row = h_flex().flex_wrap().gap_1();
            if let Some(srv) = selected_srv {
                if srv.path_aliases.is_empty() {
                    alias_row = alias_row.child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("No server-local Path Aliases configured yet (add them under Servers -> Path Aliases & Local Venvs)."),
                    );
                } else {
                    for (idx, alias) in srv.path_aliases.iter().enumerate() {
                        let aname = alias.name.clone();
                        let picked = self.ns_selected_aliases.contains(&aname);
                        alias_row = alias_row.child(
                            Button::new(("ns-alias", idx))
                                .ghost()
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
                }
            }

            let is_local_server = self.ns_server_id == "local"
                || selected_srv.map(|s| s.is_local_alias).unwrap_or(false);
            let recent_dirs = self.recent_dirs_for_server(&self.ns_server_id);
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

            let mut recent_row = h_flex().flex_wrap().gap_1();
            for (idx, dir) in recent_dirs.into_iter().enumerate() {
                let pick = dir.clone();
                let label = crate::shorten_path_display(&dir);
                recent_row = recent_row.child(
                    Button::new(("ns-recent-dir", idx))
                        .ghost()
                        .xsmall()
                        .label(label)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.ns_cwd_input
                                .update(cx, |s, cx| s.set_value(pick.clone(), window, cx));
                            cx.notify();
                        })),
                );
            }

            content = content
                .child(
                    v_flex()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .child("2. Workspace / Working Directory on Target Server"),
                        )
                        .child(cwd_row)
                        .child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(format!("{}:", t(loc, TextKey::RecentDirectories))),
                                )
                                .child(recent_row),
                        )
                        .child(Input::new(&self.ns_title_input).small()),
                )
                .child(
                    v_flex()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .child("3. Live-Probed Runtime (never silently installs third-party CLIs)"),
                        )
                        .child(
                            h_flex()
                                .flex_wrap()
                                .gap_1()
                                .child(
                                    Button::new("ns-rt-shell")
                                        .ghost()
                                        .xsmall()
                                        .selected(self.ns_runtime == RuntimeKind::LoginShell)
                                        .label("Login Shell (always ready)")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.ns_runtime = RuntimeKind::LoginShell;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("ns-rt-copilot")
                                        .ghost()
                                        .xsmall()
                                        .disabled(!copilot_ok)
                                        .selected(self.ns_runtime == RuntimeKind::CopilotCli)
                                        .label(copilot_label)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.ns_runtime = RuntimeKind::CopilotCli;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("ns-rt-opencode")
                                        .ghost()
                                        .xsmall()
                                        .disabled(!opencode_ok)
                                        .selected(self.ns_runtime == RuntimeKind::OpenCode)
                                        .label(opencode_label)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.ns_runtime = RuntimeKind::OpenCode;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .pt_1()
                                .child(
                                    Button::new("ns-devcontainer-toggle")
                                        .ghost()
                                        .xsmall()
                                        .disabled(!container_ok)
                                        .selected(self.ns_use_devcontainer)
                                        .label(if container_ok {
                                            "Isolate inside Dev Container (RW workspace + RO /tm/<alias>)"
                                        } else {
                                            "Dev Container unavailable (Docker/Podman daemon not running)"
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.ns_use_devcontainer = !this.ns_use_devcontainer;
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
                .child(
                    v_flex()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .child("4. Server-Local Path Aliases (optional · never synced)"),
                        )
                        .child(alias_row),
                );
        }

        v_flex()
            .size_full()
            .child(self.render_modal_header(
                t(loc, TextKey::NewSession),
                "Causal flow: Server -> Folder -> Live-Probed Runtime -> Local Aliases",
                cx,
            ))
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
                            .ghost()
                            .small()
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
                            .disabled(!is_online)
                            .label(t(loc, TextKey::ActionStartSession))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_new_session(window, cx);
                            })),
                    ),
            )
    }

    fn render_add_server_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        v_flex()
            .size_full()
            .child(self.render_modal_header(
                t(loc, TextKey::AddServer),
                "Saved strictly to Teammate servers.toml — ~/.ssh/config is never modified.",
                cx,
            ))
            .child(
                v_flex()
                    .p_4()
                    .gap_2()
                    .child(div().text_xs().font_semibold().child("Server ID (alias)"))
                    .child(Input::new(&self.add_srv_id_input).small())
                    .child(div().text_xs().font_semibold().child("Hostname or IP"))
                    .child(Input::new(&self.add_srv_host_input).small())
                    .child(div().text_xs().font_semibold().child("SSH User (optional)"))
                    .child(Input::new(&self.add_srv_user_input).small())
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .child("Default Workspace Root (optional)"),
                    )
                    .child(Input::new(&self.add_srv_root_input).small()),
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
                        Button::new("add-srv-cancel")
                            .ghost()
                            .small()
                            .label(t(loc, TextKey::ActionCancel))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_modal = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("add-srv-save")
                            .primary()
                            .small()
                            .label("Save to servers.toml")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_add_custom_server(window, cx);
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

        let mut body = v_flex()
            .flex_1()
            .min_h_0()
            .p_4()
            .gap_3()
            .overflow_y_scrollbar()
            .child(
                h_flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .child(div().text_xs().font_semibold().child("Target OS/Arch:"))
                            .child(
                                Button::new("setup-lin-x64")
                                    .ghost()
                                    .xsmall()
                                    .selected(
                                        self.bootstrap_os == "linux"
                                            && self.bootstrap_arch == "x86_64",
                                    )
                                    .label("Linux x86_64")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.bootstrap_os = "linux".into();
                                        this.bootstrap_arch = "x86_64".into();
                                        this.refresh_bootstrap_plan(&sid_lin64);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("setup-lin-arm64")
                                    .ghost()
                                    .xsmall()
                                    .selected(
                                        self.bootstrap_os == "linux"
                                            && self.bootstrap_arch == "aarch64",
                                    )
                                    .label("Linux aarch64")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.bootstrap_os = "linux".into();
                                        this.bootstrap_arch = "aarch64".into();
                                        this.refresh_bootstrap_plan(&sid_arm64);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("setup-win-x64")
                                    .ghost()
                                    .xsmall()
                                    .selected(self.bootstrap_os == "windows")
                                    .label("Windows x86_64")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.bootstrap_os = "windows".into();
                                        this.bootstrap_arch = "x86_64".into();
                                        this.refresh_bootstrap_plan(&sid_win64);
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new("setup-ssh-probe")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::RefreshCw)
                                    .label("Probe over SSH")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.run_remote_ssh_probe(sid_probe.clone(), cx);
                                    })),
                            )
                            .child(
                                Button::new("setup-auto-exec")
                                    .primary()
                                    .xsmall()
                                    .label("Auto-Install from GitHub Releases")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.run_remote_github_bootstrap(sid_exec.clone(), cx);
                                    })),
                            ),
                    ),
            );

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
            let auto_cmd = plan.auto_ssh_command.clone();
            let scp_block = plan.manual_desktop_scp_commands.join("\n");
            let direct_block = plan.manual_direct_commands.join("\n");
            let scp_copy = scp_block.clone();
            let direct_copy = direct_block.clone();

            body = body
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
                                        .ghost()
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
                        .child(
                            div()
                                .text_xs()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_color(cx.theme().muted_foreground)
                                .child(plan.auto_ssh_command.clone()),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(cx.theme().yellow)
                        .child(t(loc, TextKey::ManualFallbackTitle)),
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
                                        .child("Fallback Option A — Download on Desktop & SCP"),
                                )
                                .child(
                                    Button::new("copy-scp-fallback")
                                        .ghost()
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
                        .child(
                            div()
                                .text_xs()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_color(cx.theme().muted_foreground)
                                .child(scp_block),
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
                                        .child("Fallback Option B — Run Directly on Server"),
                                )
                                .child(
                                    Button::new("copy-direct-fallback")
                                        .ghost()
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
                        .child(
                            div()
                                .text_xs()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_color(cx.theme().muted_foreground)
                                .child(direct_block),
                        ),
                );
        }

        v_flex()
            .size_full()
            .child(self.render_modal_header(
                format!("Setup / Connect: {server_id}"),
                "Downloads verified teammated, teammate-runner, supervisor & tmate from GitHub Releases.",
                cx,
            ))
            .child(body)
            .child(
                h_flex()
                    .px_4()
                    .py_3()
                    .justify_end()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        Button::new("setup-close")
                            .primary()
                            .small()
                            .label(t(loc, TextKey::ActionClose))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_modal = None;
                                cx.notify();
                            })),
                    ),
            )
    }

    fn render_switch_server_modal(
        &self,
        mode: SwitchMode,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let loc = self.locale;
        let (title, subtitle, cta) = match mode {
            SwitchMode::Handoff => (
                t(loc, TextKey::SwitchServer),
                "Packages modified Git refs, uncommitted patches & root files; marks source Read-Only Archive.",
                "Run Handoff",
            ),
            SwitchMode::RemoteVerify => (
                t(loc, TextKey::RemoteVerify),
                "Pushes a one-way read-only delta slot to borrow another server/GPU without moving ownership.",
                "Prepare Remote Verify Slot",
            ),
        };

        let mut target_row = h_flex().flex_wrap().gap_1();
        for (idx, srv) in self.snapshot.servers.iter().take(12).enumerate() {
            let sid = srv.id.clone();
            target_row = target_row.child(
                Button::new(("sw-target", idx))
                    .ghost()
                    .xsmall()
                    .selected(self.switch_target_server == srv.id)
                    .label(srv.id.clone())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.switch_target_server = sid.clone();
                        cx.notify();
                    })),
            );
        }

        let mut body = v_flex()
            .flex_1()
            .min_h_0()
            .p_4()
            .gap_3()
            .overflow_y_scrollbar()
            .child(div().text_xs().font_semibold().child("Target Server"))
            .child(target_row);

        if mode == SwitchMode::RemoteVerify {
            body = body
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .child("Verification Command"),
                )
                .child(Input::new(&self.verify_cmd_input).small());
        }

        if let Some(report) = &self.last_handoff_report {
            body = body.child(
                v_flex()
                    .p_3()
                    .gap_1()
                    .bg(cx.theme().secondary)
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius)
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(cx.theme().green)
                            .child(format!(
                                "Delta packaged: {} -> {} ({} repos, {} patches, {} bytes)",
                                report.from_server_id,
                                report.to_server_id,
                                report.repos_packaged,
                                report.patches_packaged,
                                report.delta_bytes
                            )),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(cx.theme().muted_foreground)
                            .child(format!(
                                "Target path: {} (source RO archive: {})",
                                report.target_path, report.source_marked_read_only
                            )),
                    ),
            );
        }

        v_flex()
            .size_full()
            .child(self.render_modal_header(title, subtitle, cx))
            .child(body)
            .child(
                h_flex()
                    .px_4()
                    .py_3()
                    .justify_end()
                    .gap_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        Button::new("sw-cancel")
                            .ghost()
                            .small()
                            .label(t(loc, TextKey::ActionClose))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_modal = None;
                                cx.notify();
                            })),
                    )
                    .child(Button::new("sw-run").primary().small().label(cta).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.execute_server_switch(mode, cx);
                        }),
                    )),
            )
    }

    fn render_self_evolve_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let mut body = v_flex()
            .flex_1()
            .min_h_0()
            .p_4()
            .gap_3()
            .overflow_y_scrollbar()
            .child(
                div()
                    .text_xs()
                    .font_semibold()
                    .child("Describe how you want to improve Teammate"),
            )
            .child(Input::new(&self.evolve_idea_input).small())
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("Loads AGENTS.md + .agents/skills/self-evolve/SKILL.md inside an isolated self-evolve/<slug> worktree. UI-only changes trial as a Preview Build; protocol/daemon changes trial inside an isolated --sandbox teammated."),
            );

        if let Some(plan) = &self.last_evolve_plan {
            body = body.child(
                v_flex()
                    .p_3()
                    .gap_1()
                    .bg(cx.theme().secondary)
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius)
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(cx.theme().green)
                            .child(format!(
                                "Branch: {} · Trial mode: {}",
                                plan.branch, plan.trial_mode
                            )),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(cx.theme().muted_foreground)
                            .child(format!("Worktree: {}", plan.worktree_path)),
                    ),
            );
        }

        v_flex()
            .size_full()
            .child(self.render_modal_header(
                t(loc, TextKey::ImproveTeammate),
                "In-app Self-Evolve loop: clone/worktree -> compile -> safe trial -> PR (never auto-merges).",
                cx,
            ))
            .child(body)
            .child(
                h_flex()
                    .px_4()
                    .py_3()
                    .justify_end()
                    .gap_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        Button::new("evolve-cancel")
                            .ghost()
                            .small()
                            .label(t(loc, TextKey::ActionClose))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_modal = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("evolve-plan")
                            .ghost()
                            .small()
                            .label(t(loc, TextKey::ActionGeneratePlan))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.submit_self_evolve_plan(cx);
                            })),
                    )
                    .child(
                        Button::new("evolve-launch")
                            .primary()
                            .small()
                            .icon(IconName::Play)
                            .label(t(loc, TextKey::ActionLaunchSelfEvolve))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.submit_launch_self_evolve(cx);
                            })),
                    ),
            )
    }

    fn render_pair_mesh_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let mut body = v_flex()
            .flex_1()
            .min_h_0()
            .p_4()
            .gap_3()
            .overflow_y_scrollbar()
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(
                        "All peer-to-peer Mesh traffic uses Mutual TLS (TLS 1.3 + X.509 NodeId fingerprint pinning). Pair any two online nodes once and gossip spreads membership automatically.",
                    ),
            )
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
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
                                    .child("1. Invite Another Machine to Join This Node"),
                            )
                            .child(
                                Button::new("pair-gen-token")
                                    .ghost()
                                    .xsmall()
                                    .label(t(loc, TextKey::ActionGenerateJoinToken))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.generate_mesh_join_token(cx);
                                    })),
                            ),
                    )
                    .children(self.mesh_generated_token.as_ref().map(|(tok, addr)| {
                        let cmd = format!("tmate join {addr} --token {tok}");
                        let cmd_copy = cmd.clone();
                        v_flex()
                            .gap_1()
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
                                            .child(format!("Peer addr: {addr} · Token: {tok}")),
                                    )
                                    .child(
                                        Button::new("pair-copy-cmd")
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::Copy)
                                            .label(t(loc, TextKey::ActionCopy))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    cmd_copy.clone(),
                                                ));
                                                this.banner_message =
                                                    Some("Copied Mesh join command.".into());
                                                cx.notify();
                                            })),
                                    ),
                            )
                    })),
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
                            .font_semibold()
                            .child("2. Join an Existing Peer Node"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("Peer Mesh Address (host:port)"),
                    )
                    .child(Input::new(&self.mesh_peer_addr_input).small())
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("One-time Join Token"),
                    )
                    .child(Input::new(&self.mesh_peer_token_input).small()),
            );

        if let Some(st) = &self.snapshot.status {
            body = body.child(
                div()
                    .text_xs()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_color(cx.theme().muted_foreground)
                    .child(format!(
                        "This node: {} · mTLS listener: {}",
                        st.node_id,
                        st.mesh_listen_addr.as_deref().unwrap_or("disabled")
                    )),
            );
        }

        v_flex()
            .size_full()
            .child(self.render_modal_header(
                t(loc, TextKey::ActionPairMesh),
                "Generate a one-time pairing token or connect this node to an online Mesh peer.",
                cx,
            ))
            .child(body)
            .child(
                h_flex()
                    .px_4()
                    .py_3()
                    .justify_end()
                    .gap_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        Button::new("pair-close")
                            .ghost()
                            .small()
                            .label(t(loc, TextKey::ActionClose))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_modal = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("pair-join-btn")
                            .primary()
                            .small()
                            .label(t(loc, TextKey::ActionJoinPeer))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_join_mesh_peer(window, cx);
                            })),
                    ),
            )
    }
}
