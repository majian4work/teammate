//! On-demand low-frequency panels (`docs/design/EPOCH2.md` §10).
//!
//! The core snapshot carries only always-visible chrome data. Everything here loads on the
//! **visible edge** of the view that owns it, refetches on invalidation only while that view
//! is visible, and drops replies for a view that is no longer visible (generation guard).

use crate::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnDemandPanel {
    /// Dotenv / environment config: Servers (Nodes env marker, Environment) and the server env modal.
    EnvConfig,
    /// Credential catalog and shared user settings: Servers → Environment.
    Credentials,
    /// Bot rules and runs: Automation.
    Automation,
    /// Recent audit log: Self-Improve & Debug → Debug.
    AuditLog,
    /// Recent dispatch list: Team Chat and delegated-child rows.
    Dispatches,
}

impl OnDemandPanel {
    pub(crate) const ALL: [OnDemandPanel; 5] = [
        OnDemandPanel::EnvConfig,
        OnDemandPanel::Credentials,
        OnDemandPanel::Automation,
        OnDemandPanel::AuditLog,
        OnDemandPanel::Dispatches,
    ];

    fn index(self) -> usize {
        self as usize
    }
}

/// What the app shows right now, reduced to what decides panel visibility.
#[derive(Debug, Clone, Copy)]
pub(crate) struct VisibilityInputs {
    pub active_view: ActiveView,
    pub server_sub_tab: ServerSubTab,
    pub self_improve_tab: SelfImproveSubTab,
    pub server_env_modal_open: bool,
    pub has_delegated_children: bool,
}

pub(crate) fn panel_visible(panel: OnDemandPanel, v: &VisibilityInputs) -> bool {
    match panel {
        OnDemandPanel::EnvConfig => v.active_view == ActiveView::Servers || v.server_env_modal_open,
        OnDemandPanel::Credentials => {
            v.active_view == ActiveView::Servers && v.server_sub_tab == ServerSubTab::Environment
        }
        OnDemandPanel::Automation => v.active_view == ActiveView::Bots,
        OnDemandPanel::AuditLog => {
            v.active_view == ActiveView::SelfImproveDebug
                && v.self_improve_tab == SelfImproveSubTab::Debug
        }
        OnDemandPanel::Dispatches => {
            v.active_view == ActiveView::TeamChat || v.has_delegated_children
        }
    }
}

/// Per-panel load state. Pure, so the load rules are unit-tested without GPUI.
#[derive(Debug, Default, Clone)]
pub(crate) struct OnDemandSlot {
    visible: bool,
    generation: u64,
    in_flight: bool,
    /// An invalidation arrived while a load was in flight: load again when it lands.
    owed: bool,
    loaded: bool,
}

impl OnDemandSlot {
    /// Re-evaluated visibility. Returns the generation of a load to start on the visible edge;
    /// hiding drops any in-flight reply.
    pub(crate) fn set_visible(&mut self, visible: bool) -> Option<u64> {
        if visible == self.visible {
            return None;
        }
        self.visible = visible;
        if visible {
            Some(self.begin())
        } else {
            self.generation += 1;
            self.in_flight = false;
            self.owed = false;
            None
        }
    }

    /// The data may have changed. Refetches only while visible; one load in flight at a time.
    pub(crate) fn invalidate(&mut self) -> Option<u64> {
        if !self.visible {
            return None;
        }
        if self.in_flight {
            self.owed = true;
            return None;
        }
        Some(self.begin())
    }

    /// A reply for `generation` arrived. Returns `(apply, next)`: whether to apply it, and the
    /// generation of a follow-up load owed by an invalidation that raced it.
    pub(crate) fn land(&mut self, generation: u64, ok: bool) -> (bool, Option<u64>) {
        if generation != self.generation || !self.visible || !self.in_flight {
            return (false, None);
        }
        self.in_flight = false;
        if ok {
            self.loaded = true;
        }
        let next = if std::mem::take(&mut self.owed) {
            Some(self.begin())
        } else {
            None
        };
        (ok, next)
    }

    /// A write reply carries the owner's newest value: it is loaded, and any older read still
    /// in flight must not overwrite it.
    pub(crate) fn supersede(&mut self) {
        self.generation += 1;
        self.in_flight = false;
        self.owed = false;
        self.loaded = true;
    }

    pub(crate) fn loaded(&self) -> bool {
        self.loaded
    }

    /// Show a loading state only before the first data; later refetches keep the last view.
    pub(crate) fn loading(&self) -> bool {
        self.in_flight && !self.loaded
    }

    fn begin(&mut self) -> u64 {
        self.generation += 1;
        self.in_flight = true;
        self.generation
    }
}

/// Low-frequency data, kept out of `WorkbenchSnapshot` so a core refresh never touches it.
#[derive(Debug, Default)]
pub(crate) struct OnDemandData {
    slots: [OnDemandSlot; OnDemandPanel::ALL.len()],
    pub credentials: Option<CredentialCatalogView>,
    pub dotenv_config: tmate_domain::DotenvConfig,
    pub shared_user_settings: Option<tmate_domain::SharedUserSettingsView>,
    pub bot_rules: Vec<BotRule>,
    pub bot_runs: Vec<BotRun>,
    pub audit_log: Vec<AuditEntry>,
}

impl OnDemandData {
    pub(crate) fn slot(&self, panel: OnDemandPanel) -> &OnDemandSlot {
        &self.slots[panel.index()]
    }

    pub(crate) fn slot_mut(&mut self, panel: OnDemandPanel) -> &mut OnDemandSlot {
        &mut self.slots[panel.index()]
    }
}

enum Loaded {
    EnvConfig(tmate_domain::DotenvConfig),
    Credentials(
        CredentialCatalogView,
        Option<tmate_domain::SharedUserSettingsView>,
    ),
    Automation(Vec<BotRule>, Vec<BotRun>),
    AuditLog(Vec<AuditEntry>),
}

/// Newest Agent diagnostics request; replies for an older one are dropped.
static AGENT_DIAGNOSTICS_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl TmateApp {
    pub(crate) fn on_demand_visibility(&self) -> VisibilityInputs {
        VisibilityInputs {
            active_view: self.active_view,
            server_sub_tab: self.server_sub_tab,
            self_improve_tab: self.self_improve_tab,
            server_env_modal_open: matches!(self.active_modal, Some(ActiveModal::ServerEnv { .. })),
            has_delegated_children: !crate::views::delegation::live_launch_dispatch_ids(
                self.snapshot.sessions.iter(),
            )
            .is_empty(),
        }
    }

    /// Called every frame: starts a background load for each panel that just became visible
    /// and forgets in-flight loads for panels that were hidden. Never blocks.
    pub(crate) fn sync_on_demand_visibility(&mut self, cx: &mut Context<Self>) {
        let inputs = self.on_demand_visibility();
        for panel in OnDemandPanel::ALL {
            let visible = panel_visible(panel, &inputs);
            if let Some(generation) = self.on_demand.slot_mut(panel).set_visible(visible) {
                self.start_on_demand_load(panel, generation, cx);
            }
        }
    }

    /// Reconnect or Resync: deltas and invalidations may have been missed, so every visible
    /// low-frequency panel reloads; hidden ones load on their next visible edge. An ordinary
    /// core refresh never calls this: each panel follows its own category (`panels_for_event`).
    pub(crate) fn invalidate_all_on_demand(&mut self, cx: &mut Context<Self>) {
        for panel in OnDemandPanel::ALL {
            self.invalidate_on_demand_panel(panel, cx);
        }
    }

    pub(crate) fn invalidate_on_demand_panel(
        &mut self,
        panel: OnDemandPanel,
        cx: &mut Context<Self>,
    ) {
        if let Some(generation) = self.on_demand.slot_mut(panel).invalidate() {
            self.start_on_demand_load(panel, generation, cx);
        }
    }

    fn start_on_demand_load(
        &mut self,
        panel: OnDemandPanel,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if panel == OnDemandPanel::Dispatches {
            self.refresh_dispatches_async(generation, cx);
            return;
        }
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    rt.block_on(async move {
                        match panel {
                            OnDemandPanel::EnvConfig => {
                                client.get_dotenv_config().await.map(Loaded::EnvConfig)
                            }
                            OnDemandPanel::Credentials => {
                                let (creds, shared) = tokio::join!(
                                    client.list_credentials(),
                                    client.get_shared_user_settings()
                                );
                                creds.map(|c| Loaded::Credentials(c, shared.ok()))
                            }
                            OnDemandPanel::Automation => client
                                .list_bots()
                                .await
                                .map(|(rules, runs)| Loaded::Automation(rules, runs)),
                            OnDemandPanel::AuditLog => {
                                client.list_audit_log(60).await.map(Loaded::AuditLog)
                            }
                            OnDemandPanel::Dispatches => unreachable!("dispatches load separately"),
                        }
                    })
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.land_on_demand(panel, generation, res.ok(), cx);
            });
        })
        .detach();
    }

    fn land_on_demand(
        &mut self,
        panel: OnDemandPanel,
        generation: u64,
        loaded: Option<Loaded>,
        cx: &mut Context<Self>,
    ) {
        let (apply, next) = self
            .on_demand
            .slot_mut(panel)
            .land(generation, loaded.is_some());
        if apply && let Some(loaded) = loaded {
            let data = &mut self.on_demand;
            match loaded {
                Loaded::EnvConfig(config) => data.dotenv_config = config,
                Loaded::Credentials(creds, shared) => {
                    data.credentials = Some(creds);
                    if shared.is_some() {
                        data.shared_user_settings = shared;
                    }
                }
                Loaded::Automation(rules, runs) => {
                    data.bot_rules = rules;
                    data.bot_runs = runs;
                }
                Loaded::AuditLog(entries) => data.audit_log = entries,
            }
        }
        if let Some(generation) = next {
            self.start_on_demand_load(panel, generation, cx);
        }
        cx.notify();
    }

    /// Whether a Dispatch list reply for `generation` may still be applied.
    pub(crate) fn dispatch_load_current(&self, generation: u64) -> bool {
        let slot = self.on_demand.slot(OnDemandPanel::Dispatches);
        slot.visible && slot.generation == generation
    }

    pub(crate) fn land_dispatch_load(&mut self, generation: u64, ok: bool, cx: &mut Context<Self>) {
        let (_, next) = self
            .on_demand
            .slot_mut(OnDemandPanel::Dispatches)
            .land(generation, ok);
        if let Some(generation) = next {
            self.refresh_dispatches_async(generation, cx);
        }
    }

    /// On-demand, metadata-only Hook & MCP diagnostics for the visible Debug view. Only the
    /// newest request lands, and only while the Debug view is still visible.
    pub(crate) fn refresh_agent_diagnostics(&mut self, cx: &mut Context<Self>) {
        use std::sync::atomic::Ordering;
        let generation = AGENT_DIAGNOSTICS_GEN.fetch_add(1, Ordering::SeqCst) + 1;
        let client = Arc::clone(&self.client);
        let rt = Arc::clone(&self.runtime);
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { rt.block_on(client.get_agent_diagnostics()) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                let current = AGENT_DIAGNOSTICS_GEN.load(Ordering::SeqCst) == generation;
                if let Ok(snap) = res
                    && diagnostics_reply_applies(current, &this.on_demand_visibility())
                {
                    this.agent_diagnostics = Some(snap);
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

/// The on-demand panels an invalidation event belongs to (`docs/design/EPOCH2.md` §9.3, §10).
/// Shared user settings travel with the credential catalog and the owner announces their
/// changes as `env.dotenv_updated`. The dispatch list follows `dispatch.updated` deltas and the
/// audit log has no event: both reload only on their visible edge and on reconnect/Resync.
pub(crate) fn panels_for_event(event_type: &str) -> &'static [OnDemandPanel] {
    match event_type {
        "env.dotenv_updated" => &[OnDemandPanel::EnvConfig, OnDemandPanel::Credentials],
        "credentials.updated" | "credential.toggled" => &[OnDemandPanel::Credentials],
        "bot.updated" | "bot.deleted" | "bot.run" => &[OnDemandPanel::Automation],
        _ => &[],
    }
}

/// Agent diagnostics render in the Debug tab, the same view as the audit log.
pub(crate) fn diagnostics_reply_applies(current: bool, v: &VisibilityInputs) -> bool {
    current && panel_visible(OnDemandPanel::AuditLog, v)
}

#[cfg(test)]
mod tests {
    use super::{
        OnDemandPanel, OnDemandSlot, VisibilityInputs, diagnostics_reply_applies, panel_visible,
        panels_for_event,
    };
    use crate::{ActiveView, SelfImproveSubTab, ServerSubTab};

    fn inputs(view: ActiveView) -> VisibilityInputs {
        VisibilityInputs {
            active_view: view,
            server_sub_tab: ServerSubTab::Nodes,
            self_improve_tab: SelfImproveSubTab::SelfImprove,
            server_env_modal_open: false,
            has_delegated_children: false,
        }
    }

    const LIB: &str = include_str!("../lib.rs");
    const PANES: &str = include_str!("panes.rs");
    const TODO: &str = include_str!("../views/todo_panel.rs");
    /// Low-frequency reads: only ever issued by a visible view (`app::on_demand`, Todo drawer).
    const LOW_FREQUENCY: [&str; 9] = [
        "list_credentials",
        "get_dotenv_config",
        "get_shared_user_settings",
        "list_bots",
        "list_audit_log",
        "list_dispatches",
        "list_todos",
        "refresh_dispatches_async(",
        "refresh_todos_async(",
    ];

    fn prod(src: &str) -> &str {
        src.split("#[cfg(test)]\nmod tests").next().unwrap()
    }

    /// From `start` to the end of the enclosing item, whose closing brace sits at `indent`.
    fn section<'a>(src: &'a str, start: &str, indent: &str) -> &'a str {
        let at = prod(src)
            .find(start)
            .unwrap_or_else(|| panic!("{start} not found"));
        let rest = &prod(src)[at..];
        let end = rest
            .find(&format!("\n{indent}}}\n"))
            .unwrap_or_else(|| panic!("end of {start} not found"));
        &rest[..end]
    }

    fn assert_no_low_frequency(what: &str, body: &str) {
        for rpc in LOW_FREQUENCY {
            assert!(!body.contains(rpc), "{what} must not call `{rpc}`");
        }
    }

    #[test]
    fn core_snapshot_and_refresh_never_fetch_low_frequency_data() {
        assert_no_low_frequency(
            "fetch_core_snapshot",
            section(LIB, "async fn fetch_core_snapshot(", ""),
        );
        assert_no_low_frequency(
            "fetch_snapshot",
            section(LIB, "async fn fetch_snapshot(", ""),
        );
    }

    #[test]
    fn startup_first_paint_issues_only_core_rpcs() {
        let core = section(LIB, "async fn fetch_core_snapshot(", "");
        let calls: Vec<&str> = core
            .split("client.")
            .skip(1)
            .map(|rest| rest.split('(').next().unwrap())
            .filter(|name| *name != "with_upgrade_wait_budget")
            .collect();
        assert_eq!(
            calls,
            [
                "status",
                "list_servers",
                "list_workspaces",
                "list_panes",
                "list_teams"
            ]
        );
        // Nothing after Stage 1 in the constructor preloads an on-demand panel either.
        assert_no_low_frequency("startup", section(LIB, "// Stage 1 (sync", "    "));
    }

    #[test]
    fn resync_and_reconnect_reload_only_visible_on_demand_lists() {
        let sub = section(PANES, "pub(crate) fn start_l1_subscription(", "    ");
        for rpc in LOW_FREQUENCY {
            if rpc == "refresh_todos_async(" {
                continue;
            }
            assert!(
                !sub.contains(rpc),
                "subscription path must not call `{rpc}`"
            );
        }
        assert_eq!(sub.matches("refresh_todos_async(").count(), 1);
        assert!(sub.contains(
            "if this.shown_right_tool() == Some(RightInspectorTab::Todo) {\n                            this.refresh_todos_async(cx);"
        ));
        // Live Todo values are confirmed by a list only while the Todo tool is on screen.
        assert!(
            section(TODO, "pub(crate) fn confirm_todos_async(", "    ")
                .contains("&& self.shown_right_tool() == Some(RightInspectorTab::Todo)")
        );
    }

    #[test]
    fn only_category_events_or_reconnect_resync_invalidate_on_demand_panels() {
        let sub = section(PANES, "pub(crate) fn start_l1_subscription(", "    ");
        // Reconnect/Resync reloads every visible panel; nothing else does.
        let all = "this.invalidate_all_on_demand(cx);";
        let resync = sub
            .find("if connect_needs_snapshot || need_resync_catchup {")
            .expect("reconnect/Resync branch");
        let per_panel = "} else {\n                        for panel in invalidated_panels {\n                            this.invalidate_on_demand_panel(panel, cx);";
        assert_eq!(sub.matches("invalidate_all_on_demand(").count(), 1);
        let at = sub
            .find(all)
            .expect("reconnect/Resync reloads visible panels");
        let other = sub.find(per_panel).expect("category invalidation");
        assert!(
            resync < at && at < other,
            "blanket reload only in the Resync branch"
        );
        // Otherwise only the panels named by category events in this batch.
        assert!(sub.contains("crate::app::on_demand::panels_for_event(&ev.event_type)"));
        assert_eq!(sub.matches("invalidate_on_demand_panel(").count(), 1);
        // A landed core snapshot or an action reply never invalidates on-demand panels.
        assert!(!section(PANES, "pub(crate) fn apply_snapshot(", "    ").contains("invalidate"));
        for (file, src) in [
            ("lib.rs", LIB),
            ("panes.rs", PANES),
            ("automation.rs", include_str!("automation.rs")),
            ("prefs.rs", include_str!("prefs.rs")),
            ("team_chat.rs", include_str!("../team_chat.rs")),
        ] {
            let calls = prod(src).matches("invalidate_all_on_demand(").count();
            let allowed = usize::from(file == "panes.rs");
            assert_eq!(calls, allowed, "{file}: blanket on-demand invalidation");
        }
    }

    #[test]
    fn env_writes_wait_for_the_owner_config() {
        let prefs = include_str!("prefs.rs");
        let apply = section(prefs, "pub(crate) fn apply_dotenv_config(", "    ");
        let guard = apply
            .find("if !self.on_demand.slot(OnDemandPanel::EnvConfig).loaded() {")
            .expect("dotenv writes are guarded until the owner config loaded");
        assert!(guard < apply.find("save_dotenv_config").unwrap());
        assert!(apply.contains(
            ".slot_mut(OnDemandPanel::EnvConfig)\n                            .supersede();"
        ));
    }

    #[test]
    fn first_visibility_loads_once_and_hidden_never_loads() {
        let mut slot = OnDemandSlot::default();
        assert_eq!(slot.set_visible(false), None, "hidden: no load");
        assert_eq!(
            slot.invalidate(),
            None,
            "invalidation while hidden: no load"
        );
        let generation = slot.set_visible(true).expect("visible edge loads");
        assert!(slot.loading());
        assert_eq!(
            slot.set_visible(true),
            None,
            "still visible: no second load"
        );
        assert_eq!(slot.land(generation, true), (true, None));
        assert!(slot.loaded() && !slot.loading());
        assert_eq!(slot.set_visible(true), None);
    }

    #[test]
    fn invalidation_refetches_only_while_visible_and_coalesces_in_flight() {
        let mut slot = OnDemandSlot::default();
        let g1 = slot.set_visible(true).unwrap();
        assert_eq!(slot.invalidate(), None, "one load in flight at a time");
        assert_eq!(slot.invalidate(), None);
        let (apply, next) = slot.land(g1, true);
        assert!(apply);
        let g2 = next.expect("a raced invalidation owes exactly one refetch");
        assert_eq!(slot.land(g2, true), (true, None));
        let g3 = slot.invalidate().expect("visible + idle: refetch");
        assert!(g3 > g2);
        assert_eq!(slot.land(g3, true), (true, None));
        slot.set_visible(false);
        assert_eq!(slot.invalidate(), None, "hidden again: no refetch");
    }

    #[test]
    fn stale_or_hidden_replies_are_dropped() {
        let mut slot = OnDemandSlot::default();
        let g1 = slot.set_visible(true).unwrap();
        slot.set_visible(false);
        assert!(!slot.loading(), "a hidden view has nothing in flight");
        assert_eq!(
            slot.land(g1, true),
            (false, None),
            "view left: reply dropped"
        );
        assert!(!slot.loaded());
        let g2 = slot.set_visible(true).unwrap();
        assert!(g2 > g1);
        assert_eq!(
            slot.land(g1, true),
            (false, None),
            "older generation dropped"
        );
        assert_eq!(slot.land(g2, true), (true, None));
        assert_eq!(slot.land(g2, true), (false, None), "a reply lands once");
    }

    #[test]
    fn a_write_reply_supersedes_an_older_read_in_flight() {
        let mut slot = OnDemandSlot::default();
        let g1 = slot.set_visible(true).unwrap();
        slot.supersede();
        assert!(slot.loaded());
        assert_eq!(slot.land(g1, true), (false, None));
    }

    #[test]
    fn a_failed_load_is_not_loaded_and_the_next_visible_edge_retries() {
        let mut slot = OnDemandSlot::default();
        let g1 = slot.set_visible(true).unwrap();
        assert_eq!(slot.land(g1, false), (false, None));
        assert!(!slot.loaded() && !slot.loading());
        slot.set_visible(false);
        assert!(slot.set_visible(true).is_some());
    }

    #[test]
    fn each_panel_is_visible_only_in_the_view_that_owns_it() {
        use OnDemandPanel::*;
        let visible = |v: &VisibilityInputs| -> Vec<OnDemandPanel> {
            OnDemandPanel::ALL
                .into_iter()
                .filter(|p| panel_visible(*p, v))
                .collect()
        };
        assert!(visible(&inputs(ActiveView::Sessions)).is_empty());
        assert!(visible(&inputs(ActiveView::Settings)).is_empty());
        assert_eq!(visible(&inputs(ActiveView::Servers)), vec![EnvConfig]);
        let mut env = inputs(ActiveView::Servers);
        env.server_sub_tab = ServerSubTab::Environment;
        assert_eq!(visible(&env), vec![EnvConfig, Credentials]);
        let mut modal = inputs(ActiveView::Sessions);
        modal.server_env_modal_open = true;
        assert_eq!(visible(&modal), vec![EnvConfig]);
        assert_eq!(visible(&inputs(ActiveView::Bots)), vec![Automation]);
        assert!(visible(&inputs(ActiveView::SelfImproveDebug)).is_empty());
        let mut debug = inputs(ActiveView::SelfImproveDebug);
        debug.self_improve_tab = SelfImproveSubTab::Debug;
        assert_eq!(visible(&debug), vec![AuditLog]);
        assert_eq!(visible(&inputs(ActiveView::TeamChat)), vec![Dispatches]);
        let mut delegated = inputs(ActiveView::Sessions);
        delegated.has_delegated_children = true;
        assert_eq!(visible(&delegated), vec![Dispatches]);
    }

    #[test]
    fn each_invalidation_event_reaches_only_its_own_panels() {
        use OnDemandPanel::*;
        assert_eq!(
            panels_for_event("env.dotenv_updated"),
            [EnvConfig, Credentials],
            "dotenv and shared user settings changes"
        );
        assert_eq!(panels_for_event("credentials.updated"), [Credentials]);
        assert_eq!(panels_for_event("credential.toggled"), [Credentials]);
        for bot in ["bot.updated", "bot.deleted", "bot.run"] {
            assert_eq!(panels_for_event(bot), [Automation]);
        }
        // Core entity events (and the delta-driven dispatch list) invalidate no on-demand panel.
        for core in [
            "pane.created",
            "pane.updated",
            "workspace.updated",
            "server.updated",
            "team.message_created",
            "approval.created",
            "dispatch.updated",
            "todo.updated",
        ] {
            assert!(panels_for_event(core).is_empty(), "{core}");
        }
    }

    #[test]
    fn diagnostics_replies_land_only_when_newest_and_debug_is_visible() {
        let mut debug = inputs(ActiveView::SelfImproveDebug);
        debug.self_improve_tab = SelfImproveSubTab::Debug;
        assert!(diagnostics_reply_applies(true, &debug));
        assert!(
            !diagnostics_reply_applies(false, &debug),
            "stale generation"
        );
        assert!(!diagnostics_reply_applies(
            true,
            &inputs(ActiveView::Sessions)
        ));
    }
}
