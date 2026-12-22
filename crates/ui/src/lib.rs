//! Dark-first GPUI + `gpui-kit` desktop workbench UI for Teammate.
//!
//! Strictly follows `gpui-kit-design-guides`:
//! - All colors, borders, and radii read from `cx.theme()` (zero raw hex/RGB literals).
//! - Single session list ownership in the left sidebar (no duplicate top session tab bar).
//! - Native Markdown / HTML / Diff preview via `gpui-kit::component::text` (zero WebView/Chromium).
//! - Communicates exclusively through `teammate-client` (zero dependency on `server-core`/`storage`).

extern crate gpui_kit as gpui;

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, StyledExt as _, TitleBar,
    button::{Button, ButtonVariants as _},
    h_flex,
    switch::Switch,
    text::{html, markdown},
    theme::{Theme, ThemeMode},
    v_flex,
};
use gpui_kit::*;
use std::collections::BTreeMap;
use std::sync::Arc;
use teammate_client::TeammateClient;
use teammate_domain::{
    ApprovalItem, BotRule, BotRun, DynamicCredentialKind, PrRecord, RuntimeKind, ServerRecord,
    ServerStatus, SessionRecord, WorkspaceRecord,
};
use teammate_i18n::{Locale, TextKey, t};
use teammate_protocol::{CredentialCatalogView, DaemonStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveView {
    Sessions,
    NeedsYou,
    PullRequests,
    Bots,
    Servers,
    Credentials,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupMode {
    ByWorkspace,
    ByServer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RightInspectorTab {
    Files,
    Changes,
    Env,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewKind {
    None,
    Markdown,
    Html,
    Diff,
}

#[derive(Debug, Clone, Default)]
pub struct WorkbenchSnapshot {
    pub status: Option<DaemonStatus>,
    pub servers: Vec<ServerRecord>,
    pub workspaces: Vec<WorkspaceRecord>,
    pub sessions: Vec<SessionRecord>,
    pub prs: Vec<PrRecord>,
    pub credentials: Option<CredentialCatalogView>,
    pub bot_rules: Vec<BotRule>,
    pub bot_runs: Vec<BotRun>,
    pub approvals: Vec<ApprovalItem>,
    pub last_error: Option<String>,
}

pub struct TeammateApp {
    client: Arc<TeammateClient>,
    runtime: Arc<tokio::runtime::Runtime>,
    locale: Locale,
    active_view: ActiveView,
    group_mode: GroupMode,
    right_tab: RightInspectorTab,
    terminal_drawer_open: bool,
    preview_kind: PreviewKind,
    selected_session_id: Option<String>,
    terminal_output: String,
    snapshot: WorkbenchSnapshot,
    banner_message: Option<String>,
}

impl TeammateApp {
    pub fn new(client: TeammateClient, cx: &mut Context<Self>) -> Self {
        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("tokio runtime for teammate-client"),
        );

        // Enforce dark-first developer theme on launch.
        Theme::change(ThemeMode::Dark, None, cx);

        let mut app = Self {
            client: Arc::new(client),
            runtime,
            locale: Locale::En,
            active_view: ActiveView::Sessions,
            group_mode: GroupMode::ByWorkspace,
            right_tab: RightInspectorTab::Files,
            terminal_drawer_open: true,
            preview_kind: PreviewKind::Markdown,
            selected_session_id: None,
            terminal_output: String::new(),
            snapshot: WorkbenchSnapshot::default(),
            banner_message: None,
        };
        app.refresh_sync();
        app
    }

    /// Construct a `TeammateApp` from a pre-populated snapshot without hitting local IPC
    /// (ideal for deterministic headless GPUI UI tests and preview stories).
    pub fn from_snapshot(
        client: TeammateClient,
        snapshot: WorkbenchSnapshot,
        cx: &mut Context<Self>,
    ) -> Self {
        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("tokio runtime for teammate-client"),
        );
        Theme::change(ThemeMode::Dark, None, cx);
        let selected_session_id = snapshot.sessions.first().map(|s| s.id.clone());
        Self {
            client: Arc::new(client),
            runtime,
            locale: Locale::En,
            active_view: ActiveView::Sessions,
            group_mode: GroupMode::ByWorkspace,
            right_tab: RightInspectorTab::Files,
            terminal_drawer_open: true,
            preview_kind: PreviewKind::Markdown,
            selected_session_id,
            terminal_output: String::new(),
            snapshot,
            banner_message: None,
        }
    }

    fn refresh_sync(&mut self) {
        let client = Arc::clone(&self.client);
        let res = self.runtime.block_on(async move {
            let status = client.status().await?;
            let servers = client.list_servers().await.unwrap_or_default();
            let workspaces = client.list_workspaces().await.unwrap_or_default();
            let sessions = client.list_sessions().await.unwrap_or_default();
            let prs = client.list_prs().await.unwrap_or_default();
            let credentials = client.list_credentials().await.ok();
            let (bot_rules, bot_runs) = client.list_bots().await.unwrap_or_default();
            let approvals = client.list_approvals().await.unwrap_or_default();
            Ok::<WorkbenchSnapshot, teammate_client::ClientError>(WorkbenchSnapshot {
                status: Some(status),
                servers,
                workspaces,
                sessions,
                prs,
                credentials,
                bot_rules,
                bot_runs,
                approvals,
                last_error: None,
            })
        });

        match res {
            Ok(snap) => {
                if self.selected_session_id.is_none() {
                    self.selected_session_id = snap.sessions.first().map(|s| s.id.clone());
                }
                self.snapshot = snap;
            }
            Err(err) => {
                self.snapshot.last_error = Some(err.to_string());
            }
        }
    }

    fn launch_local_login_shell(&mut self, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| ".".to_string());
        let res = self.runtime.block_on(async move {
            client
                .create_session(
                    "local".to_string(),
                    cwd,
                    None,
                    None,
                    RuntimeKind::LoginShell,
                    false,
                    Vec::new(),
                    None,
                    Vec::new(),
                )
                .await
        });
        match res {
            Ok(sess) => {
                self.selected_session_id = Some(sess.id.clone());
                self.banner_message = Some(format!("Started {}", sess.title));
                self.refresh_sync();
            }
            Err(e) => {
                self.banner_message = Some(format!("Error: {e}"));
            }
        }
        cx.notify();
    }

    fn trigger_self_evolve_preview(&mut self, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let res = self.runtime.block_on(async move {
            client
                .plan_self_evolve(
                    "Improve PR panel filters and status density".to_string(),
                    RuntimeKind::CopilotCli,
                    "local".to_string(),
                )
                .await
        });
        match res {
            Ok(plan) => {
                self.banner_message = Some(format!(
                    "Self-Evolve ready: branch {} (trial mode: {})",
                    plan.branch, plan.trial_mode
                ));
            }
            Err(e) => {
                self.banner_message = Some(format!("Self-Evolve error: {e}"));
            }
        }
        cx.notify();
    }

    fn toggle_dynamic_cred(&mut self, kind: DynamicCredentialKind, enabled: bool, cx: &mut Context<Self>) {
        let client = Arc::clone(&self.client);
        let _ = self
            .runtime
            .block_on(async move { client.toggle_dynamic_credential(kind, enabled, None).await });
        self.refresh_sync();
        cx.notify();
    }

    fn render_title_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let mesh_label = self
            .snapshot
            .status
            .as_ref()
            .map(|s| format!("Mesh {}/{} online", s.online_servers, s.total_servers))
            .unwrap_or_else(|| "Connecting to teammated…".to_string());

        TitleBar::new().child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .px_3()
                .child(
                    h_flex()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .text_color(cx.theme().foreground)
                                .child(t(loc, TextKey::AppTitle)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(mesh_label),
                        ),
                )
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Button::new("improve-teammate")
                                .ghost()
                                .xsmall()
                                .label(t(loc, TextKey::ImproveTeammate))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.trigger_self_evolve_preview(cx);
                                })),
                        )
                        .child(
                            Button::new("toggle-locale")
                                .ghost()
                                .xsmall()
                                .label(loc.display_name())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.locale = this.locale.toggle();
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("refresh-all")
                                .ghost()
                                .xsmall()
                                .icon(IconName::RefreshCw)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.refresh_sync();
                                    cx.notify();
                                })),
                        ),
                ),
        )
    }

    fn render_activity_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let items = [
            (ActiveView::Sessions, IconName::SquareTerminal, t(loc, TextKey::NavSessions)),
            (ActiveView::NeedsYou, IconName::Bell, t(loc, TextKey::NavNeedsYou)),
            (ActiveView::PullRequests, IconName::Github, t(loc, TextKey::NavPullRequests)),
            (ActiveView::Bots, IconName::Bot, t(loc, TextKey::NavBots)),
            (ActiveView::Servers, IconName::Network, t(loc, TextKey::NavServers)),
            (ActiveView::Credentials, IconName::EyeOff, t(loc, TextKey::NavCredentials)),
            (ActiveView::Settings, IconName::Settings, t(loc, TextKey::NavSettings)),
        ];

        let mut bar = v_flex()
            .w_12()
            .h_full()
            .py_2()
            .gap_2()
            .items_center()
            .bg(cx.theme().sidebar)
            .border_r_1()
            .border_color(cx.theme().border);

        for (idx, (view, icon, label)) in items.into_iter().enumerate() {
            let active = self.active_view == view;
            let btn = Button::new(("nav", idx))
                .ghost()
                .small()
                .icon(Icon::new(icon))
                .tooltip(label)
                .selected(active)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.active_view = view;
                    cx.notify();
                }));
            bar = bar.child(btn);
        }

        bar
    }

    fn render_sessions_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;

        // Left Sidebar — single owner of the session list (zero duplicate top tabs).
        let mut sidebar = v_flex()
            .w_64()
            .h_full()
            .p_2()
            .gap_2()
            .bg(cx.theme().sidebar)
            .border_r_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(cx.theme().muted_foreground)
                            .child(t(loc, TextKey::NavSessions)),
                    )
                    .child(
                        Button::new("new-session-btn")
                            .primary()
                            .xsmall()
                            .icon(IconName::Plus)
                            .label(t(loc, TextKey::NewSession))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.launch_local_login_shell(cx);
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("grp-ws")
                            .ghost()
                            .xsmall()
                            .selected(self.group_mode == GroupMode::ByWorkspace)
                            .label(t(loc, TextKey::ByWorkspace))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.group_mode = GroupMode::ByWorkspace;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("grp-srv")
                            .ghost()
                            .xsmall()
                            .selected(self.group_mode == GroupMode::ByServer)
                            .label(t(loc, TextKey::ByServer))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.group_mode = GroupMode::ByServer;
                                cx.notify();
                            })),
                    ),
            );

        if self.snapshot.sessions.is_empty() {
            sidebar = sidebar.child(
                div()
                    .p_3()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("No active sessions yet. Click New session to launch a persistent Login Shell or probed Agent."),
            );
        } else {
            for (idx, sess) in self.snapshot.sessions.iter().enumerate() {
                let sid = sess.id.clone();
                let selected = self.selected_session_id.as_deref() == Some(sess.id.as_str());
                sidebar = sidebar.child(
                    Button::new(("sess-row", idx))
                        .ghost()
                        .small()
                        .selected(selected)
                        .label(format!("{} · {}", sess.title, sess.server_id))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.selected_session_id = Some(sid.clone());
                            cx.notify();
                        })),
                );
            }
        }

        // Center Workbench + Preview Split + Bottom Terminal Drawer
        let active_session = self.selected_session_id.as_deref().and_then(|id| {
            self.snapshot
                .sessions
                .iter()
                .find(|s| s.id == id)
        });

        let header_title = active_session
            .map(|s| format!("{}  —  {} ({})", s.title, s.server_id, s.working_dir))
            .unwrap_or_else(|| "Select or start a session".to_string());

        let preview_pane = match self.preview_kind {
            PreviewKind::None => div().into_any_element(),
            PreviewKind::Markdown => div()
                .flex_1()
                .p_3()
                .border_l_1()
                .border_color(cx.theme().border)
                .child(markdown(
                    "# Workspace README Preview\n\nRendered **natively** via `gpui-kit` `TextView::markdown` with zero Electron/WebView overhead.\n\n- Server-local aliases: `.tm/models` / `$TM_MODELS`\n- On-demand Handoff & Remote Verify",
                ))
                .into_any_element(),
            PreviewKind::Html => div()
                .flex_1()
                .p_3()
                .border_l_1()
                .border_color(cx.theme().border)
                .child(html(
                    "<h3>Benchmark Report (Native HTML)</h3><p>Rendered natively in <code>gpui-kit</code> without Chromium.</p>",
                ))
                .into_any_element(),
            PreviewKind::Diff => v_flex()
                .flex_1()
                .p_3()
                .gap_1()
                .border_l_1()
                .border_color(cx.theme().border)
                .child(div().text_xs().font_semibold().child("Multi-Repo Diff Preview"))
                .child(div().text_xs().text_color(cx.theme().green).child("+ pub fn fast_switch_workspace()"))
                .child(div().text_xs().text_color(cx.theme().red).child("- // old vfs mount"))
                .into_any_element(),
        };

        let mut center = v_flex()
            .flex_1()
            .h_full()
            .bg(cx.theme().background)
            .child(
                h_flex()
                    .px_3()
                    .py_2()
                    .justify_between()
                    .items_center()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(div().text_xs().font_semibold().child(header_title))
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new("toggle-term")
                                    .ghost()
                                    .xsmall()
                                    .selected(self.terminal_drawer_open)
                                    .label(t(loc, TextKey::TerminalDrawer))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.terminal_drawer_open = !this.terminal_drawer_open;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("btn-remote-verify")
                                    .ghost()
                                    .xsmall()
                                    .label(t(loc, TextKey::RemoteVerify)),
                            )
                            .child(
                                Button::new("btn-switch-srv")
                                    .ghost()
                                    .xsmall()
                                    .label(t(loc, TextKey::SwitchServer)),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .child(
                        v_flex()
                            .flex_1()
                            .p_3()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(cx.theme().foreground)
                                    .child("Agent Conversation / Session Stream"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child("Persistent sessions run inside detached teammate-runner processes and survive disconnects and online teammated upgrades."),
                            ),
                    )
                    .child(preview_pane),
            );

        if self.terminal_drawer_open {
            center = center.child(
                v_flex()
                    .h_40()
                    .p_2()
                    .gap_1()
                    .bg(cx.theme().secondary)
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(cx.theme().muted_foreground)
                            .child(t(loc, TextKey::TerminalDrawer)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().foreground)
                            .child(if self.terminal_output.is_empty() {
                                "$ ready (attached to detached teammate-runner PTY)".to_string()
                            } else {
                                self.terminal_output.clone()
                            }),
                    ),
            );
        }

        // Right Unified Workspace Panel (`Files` / `Changes` / `Env`)
        let right_body = match self.right_tab {
            RightInspectorTab::Files => v_flex()
                .gap_1()
                .child(
                    Button::new("preview-md")
                        .ghost()
                        .xsmall()
                        .label("README.md (Native Markdown)")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.preview_kind = PreviewKind::Markdown;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("preview-html")
                        .ghost()
                        .xsmall()
                        .label("report.html (Native HTML)")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.preview_kind = PreviewKind::Html;
                            cx.notify();
                        })),
                )
                .into_any_element(),
            RightInspectorTab::Changes => v_flex()
                .gap_1()
                .child(
                    Button::new("preview-diff")
                        .ghost()
                        .xsmall()
                        .label("workspace.diff (Multi-Repo Diff)")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.preview_kind = PreviewKind::Diff;
                            cx.notify();
                        })),
                )
                .into_any_element(),
            RightInspectorTab::Env => v_flex()
                .gap_1()
                .child(div().text_xs().child("Server-Local Path Aliases & Venvs (never synced)"))
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("Projected via .tm/<alias>, $TM_<ALIAS>, and container /tm/<alias>:ro"),
                )
                .into_any_element(),
        };

        let right_panel = v_flex()
            .w_64()
            .h_full()
            .p_2()
            .gap_2()
            .bg(cx.theme().sidebar)
            .border_l_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("rp-files")
                            .ghost()
                            .xsmall()
                            .selected(self.right_tab == RightInspectorTab::Files)
                            .label(t(loc, TextKey::TabFiles))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.right_tab = RightInspectorTab::Files;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("rp-changes")
                            .ghost()
                            .xsmall()
                            .selected(self.right_tab == RightInspectorTab::Changes)
                            .label(t(loc, TextKey::TabChanges))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.right_tab = RightInspectorTab::Changes;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("rp-env")
                            .ghost()
                            .xsmall()
                            .selected(self.right_tab == RightInspectorTab::Env)
                            .label(t(loc, TextKey::TabEnv))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.right_tab = RightInspectorTab::Env;
                                cx.notify();
                            })),
                    ),
            )
            .child(right_body);

        h_flex()
            .flex_1()
            .size_full()
            .child(sidebar)
            .child(center)
            .child(right_panel)
    }

    fn render_servers_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let mut col = v_flex()
            .flex_1()
            .p_4()
            .gap_3()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(div().text_base().font_semibold().child(t(loc, TextKey::NavServers)))
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("Read-only ~/.ssh/config auto-discovery + Teammate servers.toml"),
                    ),
            );

        for srv in &self.snapshot.servers {
            let status_txt = match srv.status {
                ServerStatus::Online => t(loc, TextKey::StatusOnline),
                ServerStatus::NotInitialized => t(loc, TextKey::StatusNotInitialized),
                ServerStatus::Offline => t(loc, TextKey::StatusOffline),
                ServerStatus::Upgrading => t(loc, TextKey::StatusUpgrading),
            };
            let caps = format!(
                "{}/{} · copilot={} · opencode={} · docker={} · aliases={}",
                srv.capabilities.os,
                srv.capabilities.arch,
                if srv.capabilities.copilot_cli.installed { "yes" } else { "no" },
                if srv.capabilities.opencode.installed { "yes" } else { "no" },
                if srv.capabilities.docker_daemon_running { "live" } else { "off" },
                srv.path_aliases.len(),
            );
            col = col.child(
                h_flex()
                    .p_3()
                    .justify_between()
                    .items_center()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded(cx.theme().radius)
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_sm().font_semibold().child(srv.display_name.clone()))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(caps),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().foreground)
                            .child(format!("{:?} · {status_txt}", srv.source)),
                    ),
            );
        }

        col
    }

    fn render_credentials_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let mut col = v_flex()
            .flex_1()
            .p_4()
            .gap_3()
            .child(
                div()
                    .text_base()
                    .font_semibold()
                    .child(t(loc, TextKey::DynamicCredentialsTitle)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t(loc, TextKey::DynamicCredentialsNote)),
            );

        if let Some(catalog) = &self.snapshot.credentials {
            for (idx, dyn_cred) in catalog.dynamic.iter().enumerate() {
                let kind = dyn_cred.kind;
                let checked = dyn_cred.enabled;
                col = col.child(
                    h_flex()
                        .p_3()
                        .justify_between()
                        .items_center()
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .child(
                            v_flex()
                                .child(div().text_sm().font_semibold().child(dyn_cred.display_name.clone()))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(format!(
                                            "Detected: {} · Policy: {:?}",
                                            dyn_cred.detected_locally, dyn_cred.policy
                                        )),
                                ),
                        )
                        .child(
                            Switch::new(("dyn-cred-sw", idx))
                                .checked(checked)
                                .on_click(cx.listener(move |this, next: &bool, _, cx| {
                                    this.toggle_dynamic_cred(kind, *next, cx);
                                })),
                        ),
                );
            }

            col = col
                .child(
                    div()
                        .pt_2()
                        .text_base()
                        .font_semibold()
                        .child(t(loc, TextKey::CustomCredentialsTitle)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t(loc, TextKey::CustomCredentialsNote)),
                );

            for custom in &catalog.custom {
                col = col.child(
                    h_flex()
                        .p_3()
                        .justify_between()
                        .border_1()
                        .border_color(cx.theme().border)
                        .rounded(cx.theme().radius)
                        .child(div().text_sm().font_semibold().child(custom.name.clone()))
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(format!(
                                    "{:?} · domains: {}",
                                    custom.mode,
                                    custom.domain_allowlist.join(", ")
                                )),
                        ),
                );
            }
        }

        col
    }

    fn render_prs_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let mut grouped: BTreeMap<&str, Vec<&PrRecord>> = BTreeMap::new();
        for pr in &self.snapshot.prs {
            grouped.entry(pr.repo.as_str()).or_default().push(pr);
        }

        let mut col = v_flex().flex_1().p_4().gap_3().child(
            div()
                .text_base()
                .font_semibold()
                .child(t(loc, TextKey::NavPullRequests)),
        );

        if grouped.is_empty() {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("No agent-created Pull Requests linked yet. PRs appear automatically grouped by GitHub Repo with parent Workspace badges."),
            );
        } else {
            for (repo, list) in grouped {
                col = col.child(div().text_sm().font_semibold().child(repo.to_string()));
                for pr in list {
                    col = col.child(
                        h_flex()
                            .p_2()
                            .justify_between()
                            .border_1()
                            .border_color(cx.theme().border)
                            .rounded(cx.theme().radius)
                            .child(div().text_xs().child(format!("#{} {}", pr.number, pr.title)))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!(
                                        "{:?} · CI {:?} · WS: {}",
                                        pr.state,
                                        pr.ci_status,
                                        pr.workspace_name.as_deref().unwrap_or("-")
                                    )),
                            ),
                    );
                }
            }
        }

        col
    }

    fn render_simple_summary(&self, title: &str, body: &str, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .flex_1()
            .p_4()
            .gap_2()
            .child(div().text_base().font_semibold().child(title.to_string()))
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(body.to_string()),
            )
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let right = self
            .banner_message
            .as_deref()
            .or(self.snapshot.last_error.as_deref())
            .unwrap_or("Detached teammated · Local IPC active");
        h_flex()
            .h_6()
            .px_3()
            .items_center()
            .justify_between()
            .bg(cx.theme().sidebar)
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!(
                        "Sessions: {} · PRs: {} · Bots: {}",
                        self.snapshot.sessions.len(),
                        self.snapshot.prs.len(),
                        self.snapshot.bot_rules.len()
                    )),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(right.to_string()),
            )
    }
}

impl Render for TeammateApp {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let loc = self.locale;
        let main_body = match self.active_view {
            ActiveView::Sessions => self.render_sessions_view(cx).into_any_element(),
            ActiveView::Servers => self.render_servers_view(cx).into_any_element(),
            ActiveView::Credentials => self.render_credentials_view(cx).into_any_element(),
            ActiveView::PullRequests => self.render_prs_view(cx).into_any_element(),
            ActiveView::NeedsYou => self
                .render_simple_summary(
                    t(loc, TextKey::NavNeedsYou),
                    &format!("{} pending approvals across Mesh.", self.snapshot.approvals.len()),
                    cx,
                )
                .into_any_element(),
            ActiveView::Bots => self
                .render_simple_summary(
                    t(loc, TextKey::NavBots),
                    &format!(
                        "{} rules configured, {} recorded runs. External scripts can subscribe via `tmate events --json`.",
                        self.snapshot.bot_rules.len(),
                        self.snapshot.bot_runs.len()
                    ),
                    cx,
                )
                .into_any_element(),
            ActiveView::Settings => self
                .render_simple_summary(
                    t(loc, TextKey::NavSettings),
                    &format!(
                        "{}: {} · {}: {}",
                        t(loc, TextKey::LanguageSetting),
                        loc.display_name(),
                        t(loc, TextKey::AutoCheckpointSetting),
                        t(loc, TextKey::AutoCheckpointOffNote)
                    ),
                    cx,
                )
                .into_any_element(),
        };

        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.render_title_bar(cx))
            .child(
                h_flex()
                    .flex_1()
                    .size_full()
                    .child(self.render_activity_bar(cx))
                    .child(main_body),
            )
            .child(self.render_status_bar(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::WorkbenchSnapshot;
    use teammate_domain::{
        CiStatus, ConfirmationPolicy, CustomCredentialMetadata, DynamicCredentialKind,
        DynamicCredentialState, ForwardingMode, PrRecord, PrState, ReviewDecision, RuntimeKind,
        ServerRecord, ServerSource, ServerStatus, SessionRecord, SessionStatus,
    };
    use teammate_i18n::{Locale, TextKey, t};
    use teammate_protocol::CredentialCatalogView;

    #[test]
    fn workbench_snapshot_models_two_zone_creds_and_repo_prs() {
        let snap = WorkbenchSnapshot {
            status: None,
            servers: vec![
                ServerRecord {
                    id: "local".into(),
                    display_name: "local (workstation)".into(),
                    source: ServerSource::Local,
                    status: ServerStatus::Online,
                    ..Default::default()
                },
                ServerRecord {
                    id: "gpu-03".into(),
                    display_name: "gpu-03".into(),
                    source: ServerSource::SshConfig,
                    status: ServerStatus::NotInitialized,
                    ..Default::default()
                },
            ],
            workspaces: Vec::new(),
            sessions: vec![SessionRecord {
                id: "sess-1".into(),
                title: "copilot-cli · rag-platform".into(),
                workspace_name: "rag-platform".into(),
                server_id: "local".into(),
                working_dir: "/srv/ws/rag-platform".into(),
                runtime: RuntimeKind::CopilotCli,
                agent_label: "copilot-cli".into(),
                status: SessionStatus::Running,
                ..Default::default()
            }],
            prs: vec![PrRecord {
                id: "majian4work/teammate#1".into(),
                repo: "majian4work/teammate".into(),
                number: 1,
                title: "Initial GPUI workbench".into(),
                branch: "feat/ui".into(),
                url: "https://github.com/majian4work/teammate/pull/1".into(),
                state: PrState::Open,
                ci_status: CiStatus::Passing,
                review_decision: ReviewDecision::Approved,
                workspace_name: Some("teammate-dev".into()),
                ..Default::default()
            }],
            credentials: Some(CredentialCatalogView {
                dynamic: vec![DynamicCredentialState {
                    id: "dyn-ssh-agent".into(),
                    kind: DynamicCredentialKind::SshAgent,
                    display_name: "Local SSH Agent".into(),
                    enabled: true,
                    detected_locally: true,
                    policy: ConfirmationPolicy::ConfirmEveryUse,
                    provider_clients: vec!["local".into()],
                }],
                custom: vec![CustomCredentialMetadata {
                    id: "custom-hf_token".into(),
                    name: "HF_TOKEN".into(),
                    enabled: true,
                    mode: ForwardingMode::HttpProxyHeader,
                    domain_allowlist: vec!["huggingface.co".into()],
                    ..Default::default()
                }],
            }),
            bot_rules: Vec::new(),
            bot_runs: Vec::new(),
            approvals: Vec::new(),
            last_error: None,
        };

        assert_eq!(snap.servers.len(), 2);
        assert_eq!(snap.prs[0].repo, "majian4work/teammate");
        assert_eq!(snap.credentials.as_ref().unwrap().dynamic.len(), 1);
        assert_eq!(snap.credentials.as_ref().unwrap().custom.len(), 1);
        assert_eq!(t(Locale::En, TextKey::NavSessions), "Sessions");
        assert_eq!(t(Locale::ZhCn, TextKey::NavSessions), "会话");
    }
}
