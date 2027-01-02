//! Right vertical Tool Rail + drawer (`docs/design/todo/TODO_PANEL.md` §4.1), mirroring the left
//! Activity Bar. The rail is the only entry point for the drawer: it owns the tool switch
//! (`Files` / `Changes` / `Todo`), and the drawer header only carries the active tool's title and
//! at most two Tier-1 controls.

use super::*;

/// Rail width (`w_12`), identical to the left Activity Bar.
pub(crate) const RIGHT_RAIL_W: f32 = 48.0;
/// Drawer width (`w_72`).
pub(crate) const RIGHT_DRAWER_W: f32 = 288.0;

/// Tools offered by the rail for a view; empty means no rail and no drawer.
pub(crate) fn rail_tools(view: ActiveView) -> &'static [RightInspectorTab] {
    match view {
        ActiveView::Sessions => &[
            RightInspectorTab::Files,
            RightInspectorTab::Changes,
            RightInspectorTab::Todo,
        ],
        ActiveView::TeamChat => &[RightInspectorTab::Todo],
        _ => &[],
    }
}

pub(crate) fn drawer_visible(view: ActiveView, open: bool, tab: RightInspectorTab) -> bool {
    open && rail_tools(view).contains(&tab)
}

/// Single-click semantics: clicking the visible active tool collapses the drawer; any other
/// click opens the drawer on the clicked tool. Returns the new `(open, tab)`.
pub(crate) fn rail_click(
    visible: bool,
    active: RightInspectorTab,
    clicked: RightInspectorTab,
) -> (bool, RightInspectorTab) {
    if visible && active == clicked {
        (false, active)
    } else {
        (true, clicked)
    }
}

/// The tool that just became visible (open edge) given the previously shown tool, or `None`
/// when nothing new appeared. Only an edge fetches; re-asserting an already visible tool never does.
pub(crate) fn drawer_open_edge(
    prev: Option<RightInspectorTab>,
    now: Option<RightInspectorTab>,
) -> Option<RightInspectorTab> {
    if now == prev { None } else { now }
}

/// `Files` just stopped being on screen (tool switch, drawer closed, or another view such as
/// Teams): its preview is discarded at once so a read still in flight can never land after the
/// user comes back.
pub(crate) fn files_leave_edge(
    prev: Option<RightInspectorTab>,
    now: Option<RightInspectorTab>,
) -> bool {
    prev == Some(RightInspectorTab::Files) && now != Some(RightInspectorTab::Files)
}

/// The context a file preview was requested in, and the one its reply lands in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FilePreviewCtx {
    pub(crate) generation: u64,
    pub(crate) tool: Option<RightInspectorTab>,
    /// Stable `ws-*` key: several Workspaces may share one directory on one server.
    pub(crate) workspace_id: Option<String>,
    pub(crate) dir: String,
    pub(crate) server: Option<String>,
}

/// A late `read_workspace_file` reply may only open a preview (or raise its error) when no newer
/// request or discard happened, the same workspace is active, and `Files` is still on screen.
pub(crate) fn file_preview_reply_is_current(issued: &FilePreviewCtx, now: &FilePreviewCtx) -> bool {
    now.tool == Some(RightInspectorTab::Files) && issued == now
}

fn tool_meta(tool: RightInspectorTab) -> (&'static str, gpui_kit::assets::IconName, TextKey) {
    use gpui_kit::assets::IconName as I;
    match tool {
        RightInspectorTab::Files => ("rail-files", I::Files, TextKey::TabFiles),
        RightInspectorTab::Changes => ("rail-changes", I::GitCompare, TextKey::TabChanges),
        RightInspectorTab::Todo => ("rail-todo", I::ListTodo, TextKey::TodoTitle),
    }
}

impl TmateApp {
    /// Opens/switches/collapses the drawer and clears the previous tool's stale preview, filter,
    /// breadcrumb, context menu, and inline input. Data is fetched only for the tool now shown.
    pub(crate) fn apply_rail_click(
        &mut self,
        tool: RightInspectorTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let visible = drawer_visible(self.active_view, self.right_panel_open, self.right_tab);
        let (open, tab) = rail_click(visible, self.right_tab, tool);
        if !open || tab != self.right_tab {
            self.clear_right_tool_state(window, cx);
        }
        self.right_panel_open = open;
        self.right_tab = tab;
        self.sync_right_drawer_edge(cx);
        cx.notify();
    }

    /// Opens the drawer on `tool` (Quick Switcher entry points), never collapsing it. An already
    /// visible tool is left alone (no re-fetch).
    pub(crate) fn open_right_tool(
        &mut self,
        view: ActiveView,
        tool: RightInspectorTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_view = view;
        if !drawer_visible(view, self.right_panel_open, tool) || self.right_tab != tool {
            self.apply_rail_click(tool, window, cx);
        } else {
            self.sync_right_drawer_edge(cx);
            cx.notify();
        }
    }

    /// The only place that switches the main view. Leaving `Files` (e.g. Workspaces → Teams) must
    /// invalidate its in-flight preview right at the navigation, not at the next paint: a
    /// leave-and-return inside one frame would otherwise fold the edge away and let the stale
    /// reply land.
    pub(crate) fn set_active_view(&mut self, view: ActiveView, cx: &mut Context<Self>) {
        self.active_view = view;
        self.sync_right_drawer_edge(cx);
    }

    /// Shows `pane_id` in Workspaces from any view. The pane is selected first (a drawer hidden
    /// by another view cannot fetch), then the view switch settles the edge: the on-demand read
    /// runs once, for the target pane, never a wasted one for the previously selected pane.
    pub(crate) fn show_pane_in_workspaces(&mut self, pane_id: String, cx: &mut Context<Self>) {
        self.select_pane(pane_id, cx);
        self.set_active_view(ActiveView::Sessions, cx);
    }

    /// Closes the file preview and invalidates any `read_workspace_file` still in flight.
    pub(crate) fn discard_preview(&mut self) {
        self.preview = None;
        self.preview_gen = self.preview_gen.wrapping_add(1);
    }

    /// What a file-preview reply must still match to be shown.
    pub(crate) fn file_preview_ctx(&self) -> FilePreviewCtx {
        FilePreviewCtx {
            generation: self.preview_gen,
            tool: self.shown_right_tool(),
            workspace_id: self.active_pane_group_id(),
            dir: self.active_working_dir(),
            server: self.active_server_id(),
        }
    }

    /// The drawer tool currently on screen, if any.
    pub(crate) fn shown_right_tool(&self) -> Option<RightInspectorTab> {
        drawer_visible(self.active_view, self.right_panel_open, self.right_tab)
            .then_some(self.right_tab)
    }

    /// Fetches only on a visibility edge (rail click, returning to a view whose drawer was left
    /// open); called from rail handlers and once per frame from `render`.
    pub(crate) fn sync_right_drawer_edge(&mut self, cx: &mut Context<Self>) {
        let now = self.shown_right_tool();
        let edge = drawer_open_edge(self.right_drawer_shown, now);
        if files_leave_edge(self.right_drawer_shown, now) {
            self.discard_preview();
        }
        self.right_drawer_shown = now;
        if edge.is_some() {
            self.refresh_right_tool(cx);
        }
    }

    pub(crate) fn clear_right_tool_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.discard_preview();
        self.current_files_dir.clear();
        self.files_filter_input.update(cx, |inp, cx| {
            if !inp.value().is_empty() {
                inp.set_value(String::new(), window, cx);
            }
        });
        self.clear_todo_transient();
    }

    /// On-demand fetch for the drawer tool that just became visible.
    pub(crate) fn refresh_right_tool(&mut self, cx: &mut Context<Self>) {
        match self.right_tab {
            RightInspectorTab::Todo => self.refresh_todos_async(cx),
            RightInspectorTab::Files | RightInspectorTab::Changes => {
                self.refresh_workspace_inspector(cx)
            }
        }
    }

    pub(crate) fn render_tool_rail(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let tools = rail_tools(self.active_view);
        if tools.is_empty() {
            return None;
        }
        let loc = self.locale;
        let visible = drawer_visible(self.active_view, self.right_panel_open, self.right_tab);
        let todo_open = self.todo_badge_count().unwrap_or(0);
        let mut rail = v_flex()
            .w_12()
            .min_w_12()
            .flex_shrink_0()
            .h_full()
            .py_2()
            .gap_2()
            .items_center()
            .bg(cx.theme().tab_bar)
            .border_l_1()
            .border_color(cx.theme().border);
        for &tool in tools {
            let (id, icon, key) = tool_meta(tool);
            let tooltip: SharedString = if tool == RightInspectorTab::Todo && todo_open > 0 {
                t(loc, TextKey::TodoRailTooltip)
                    .replace("{n}", &todo_open.to_string())
                    .into()
            } else {
                t(loc, key).into()
            };
            let badge = (tool == RightInspectorTab::Todo)
                .then(|| todo_panel::badge_label(todo_open))
                .flatten()
                .map(|label| {
                    div()
                        .absolute()
                        .top(px(-2.0))
                        .right(px(-4.0))
                        .min_w(px(14.0))
                        .h(px(14.0))
                        .px(px(3.0))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(cx.theme().primary)
                        .text_color(cx.theme().primary_foreground)
                        .text_size(px(9.0))
                        .font_semibold()
                        .child(label)
                });
            rail = rail.child(
                div()
                    .relative()
                    .flex_shrink_0()
                    .child(
                        Button::new(id)
                            .ghost()
                            .w_8()
                            .h_8()
                            .icon(Icon::new(icon).small())
                            .tooltip(tooltip)
                            .selected(visible && self.right_tab == tool)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.apply_rail_click(tool, window, cx);
                            })),
                    )
                    .children(badge),
            );
        }
        Some(rail.into_any_element())
    }

    pub(crate) fn render_right_drawer(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !drawer_visible(self.active_view, self.right_panel_open, self.right_tab) {
            return None;
        }
        let loc = self.locale;
        let title = match self.right_tab {
            RightInspectorTab::Changes if !self.workspace_diffs.is_empty() => format!(
                "{} ({})",
                t(loc, TextKey::TabChanges),
                self.workspace_diffs.len()
            ),
            tool => t(loc, tool_meta(tool).2).to_string(),
        };
        let (actions, body) = match self.right_tab {
            RightInspectorTab::Todo => (
                self.render_todo_header_actions(cx),
                self.render_todo_body(cx),
            ),
            RightInspectorTab::Files | RightInspectorTab::Changes => (
                Button::new("rp-refresh")
                    .ghost()
                    .xsmall()
                    .icon(IconName::RefreshCw)
                    .tooltip(t(loc, TextKey::ActionRefresh))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.refresh_workspace_inspector(cx);
                        cx.notify();
                    }))
                    .into_any_element(),
                self.render_inspector_body(cx),
            ),
        };
        Some(
            v_flex()
                .w_72()
                .min_w_72()
                .flex_shrink_0()
                .h_full()
                .overflow_hidden()
                .bg(cx.theme().sidebar)
                .border_l_1()
                .border_color(cx.theme().border)
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .h(px(38.0))
                        .pl_3()
                        .pr_2()
                        .gap_2()
                        .justify_between()
                        .items_center()
                        .bg(cx.theme().tab_bar)
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .font_semibold()
                                .child(title),
                        )
                        .child(actions),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .min_h_0()
                        .p_2()
                        .gap_2()
                        .overflow_hidden()
                        .child(body),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{drawer_open_edge, drawer_visible, rail_click, rail_tools};
    use crate::ActiveView;
    use crate::RightInspectorTab as R;

    #[test]
    fn rail_offers_three_tools_in_workspaces_and_only_todo_in_teams() {
        assert_eq!(
            rail_tools(ActiveView::Sessions),
            &[R::Files, R::Changes, R::Todo]
        );
        assert_eq!(rail_tools(ActiveView::TeamChat), &[R::Todo]);
        assert!(rail_tools(ActiveView::Settings).is_empty());
        assert!(rail_tools(ActiveView::Servers).is_empty());
        assert!(drawer_visible(ActiveView::Sessions, true, R::Files));
        assert!(!drawer_visible(ActiveView::TeamChat, true, R::Files));
        assert!(drawer_visible(ActiveView::TeamChat, true, R::Todo));
        assert!(!drawer_visible(ActiveView::Sessions, false, R::Todo));
    }

    #[test]
    fn rail_click_opens_switches_and_collapses_only_on_the_active_tool() {
        assert_eq!(rail_click(false, R::Files, R::Todo), (true, R::Todo));
        assert_eq!(rail_click(false, R::Files, R::Files), (true, R::Files));
        assert_eq!(rail_click(true, R::Files, R::Changes), (true, R::Changes));
        assert_eq!(rail_click(true, R::Todo, R::Todo), (false, R::Todo));
    }

    /// Replays the frame-by-frame `shown` tool and counts fetch edges.
    fn fetches(frames: &[(ActiveView, bool, R)]) -> Vec<Option<R>> {
        let mut shown = None;
        frames
            .iter()
            .map(|&(view, open, tab)| {
                let now = drawer_visible(view, open, tab).then_some(tab);
                let edge = drawer_open_edge(shown, now);
                shown = now;
                edge
            })
            .collect()
    }

    #[test]
    fn drawer_fetches_only_on_visibility_edges() {
        use ActiveView::{Sessions as S, Settings, TeamChat as T};
        assert_eq!(
            fetches(&[
                (S, true, R::Todo), // rail click opens Todo
                (S, true, R::Todo), // Quick Switcher on the already visible Todo
                (T, true, R::Todo), // Teams also shows Todo: still visible, no refetch
                (Settings, true, R::Todo),
                (S, true, R::Todo),  // back: one fetch
                (S, true, R::Files), // switch tool
                (T, true, R::Files), // Files hidden on Teams: snapshot changes don't fetch
                (T, true, R::Files),
                (S, true, R::Files),  // back to Workspaces: one fetch
                (S, false, R::Files), // collapsed
            ]),
            vec![
                Some(R::Todo),
                None,
                None,
                None,
                Some(R::Todo),
                Some(R::Files),
                None,
                None,
                Some(R::Files),
                None,
            ]
        );
    }

    #[test]
    fn hidden_tools_are_never_fetched_and_visible_ones_never_refetched_by_quick_switcher() {
        let rail = src("views/right_rail.rs");
        let open_tool = prod(&rail)
            .split("pub(crate) fn open_right_tool")
            .nth(1)
            .unwrap()
            .split("pub(crate) fn shown_right_tool")
            .next()
            .unwrap();
        assert!(
            !open_tool.contains("refresh_right_tool("),
            "an already visible tool must not be re-fetched; fetch only on a visibility edge"
        );
        let ws = src("app/workspaces.rs");
        let guard = prod(&ws)
            .split("pub(crate) fn refresh_workspace_inspector")
            .nth(1)
            .unwrap()
            .split("let tab = self.right_tab;")
            .next()
            .unwrap();
        assert!(
            guard.contains("drawer_visible("),
            "Files/Changes must not fetch while hidden by another view"
        );
    }

    #[test]
    fn leaving_files_for_teams_discards_the_preview_before_returning() {
        use super::{FilePreviewCtx, file_preview_reply_is_current as current, files_leave_edge};
        use ActiveView::{Sessions as S, TeamChat as T};
        // Workspaces/Files -> Teams -> Workspaces/Files, with a read issued on the first frame.
        let mut generation = 7u64;
        let issued = FilePreviewCtx {
            generation,
            tool: Some(R::Files),
            workspace_id: Some("ws-a".into()),
            dir: "/repo".into(),
            server: Some("local".into()),
        };
        let mut shown = Some(R::Files);
        for (view, open, tab) in [(T, true, R::Files), (S, true, R::Files)] {
            let now = drawer_visible(view, open, tab).then_some(tab);
            if files_leave_edge(shown, now) {
                generation += 1;
            }
            shown = now;
        }
        let back = FilePreviewCtx {
            generation,
            ..issued.clone()
        };
        assert!(
            !current(&issued, &back),
            "the late reply must not land after returning"
        );
        assert!(files_leave_edge(Some(R::Files), Some(R::Todo)));
        assert!(files_leave_edge(Some(R::Files), None));
        assert!(!files_leave_edge(Some(R::Files), Some(R::Files)));
        assert!(!files_leave_edge(Some(R::Todo), None));

        let rail = src("views/right_rail.rs");
        let sync = prod(&rail)
            .split("pub(crate) fn sync_right_drawer_edge")
            .nth(1)
            .unwrap()
            .split("self.right_drawer_shown = now;")
            .next()
            .unwrap();
        assert!(sync.contains("if files_leave_edge(self.right_drawer_shown, now) {\n            self.discard_preview();"));
        let ctx = prod(&rail)
            .split("pub(crate) fn file_preview_ctx")
            .nth(1)
            .unwrap();
        assert!(ctx.contains("workspace_id: self.active_pane_group_id(),"));
    }

    #[test]
    fn every_view_switch_settles_the_files_edge_before_the_next_paint() {
        use super::files_leave_edge;
        use ActiveView::{Sessions as S, Settings as G, TeamChat as T};
        // Workspaces/Files -> Teams (or Settings) -> Workspaces/Files inside one frame. Settling
        // only in `render` sees Files -> Files and folds the edge away; settling at each
        // navigation (what `set_active_view` does) invalidates the in-flight read.
        for away in [T, G] {
            let step = |shown: &mut Option<R>, generation: &mut u64, view| {
                let now = drawer_visible(view, true, R::Files).then_some(R::Files);
                if files_leave_edge(*shown, now) {
                    *generation += 1;
                }
                *shown = now;
            };
            let (mut shown, mut generation) = (Some(R::Files), 0u64);
            step(&mut shown, &mut generation, S); // render-only: one paint after returning
            assert_eq!(
                generation, 0,
                "render-only settling folds the edge ({away:?})"
            );
            for view in [away, S] {
                step(&mut shown, &mut generation, view);
            }
            assert_eq!(
                generation, 1,
                "per-navigation settling bumps preview_gen ({away:?})"
            );
        }

        let rail = src("views/right_rail.rs");
        let helper = prod(&rail)
            .split("pub(crate) fn set_active_view")
            .nth(1)
            .unwrap()
            .split("\n    }\n")
            .next()
            .unwrap();
        assert!(
            helper.contains("self.active_view = view;\n        self.sync_right_drawer_edge(cx);")
        );
        // `open_right_tool` is the only other writer and settles the edge on both branches.
        let open = prod(&rail)
            .split("pub(crate) fn open_right_tool")
            .nth(1)
            .unwrap()
            .split("pub(crate) fn set_active_view")
            .next()
            .unwrap();
        assert!(open.contains("self.apply_rail_click(tool, window, cx);"));
        assert!(open.contains("self.sync_right_drawer_edge(cx);"));
        assert_eq!(prod(&rail).matches(".active_view = ").count(), 2);
        let mut stack = vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "rs")
                    && !path.ends_with("views/right_rail.rs")
                {
                    let body = std::fs::read_to_string(&path).unwrap();
                    assert!(
                        !prod(&body).contains(".active_view = "),
                        "{}: switch views via set_active_view",
                        path.display()
                    );
                }
            }
        }
        // The real navigation entry points from the review: Quick Switcher -> Teams/Settings,
        // `open_team_chat`, and the Activity Bar.
        let ws = src("app/workspaces.rs");
        for arm in [
            "QuickSwitcherAction::OpenTeamChat =>",
            "QuickSwitcherAction::OpenSettings =>",
        ] {
            let body = prod(&ws)
                .split(arm)
                .nth(1)
                .unwrap()
                .split("}\n")
                .next()
                .unwrap();
            assert!(body.contains("self.set_active_view(ActiveView::"), "{arm}");
        }
        let chat = src("team_chat.rs");
        let open_chat = prod(&chat)
            .split("pub(crate) fn open_team_chat")
            .nth(1)
            .unwrap()
            .split("\n    }\n")
            .next()
            .unwrap();
        assert!(open_chat.contains("self.set_active_view(ActiveView::TeamChat, cx);"));
        assert!(prod(&src("app/shell.rs")).contains("this.set_active_view(view, cx);"));
    }

    #[test]
    fn quick_switcher_pane_pick_reads_only_the_target_pane() {
        use ActiveView::{Sessions as S, TeamChat as T};
        // Drawer left open on Files; a pane of another workspace is picked from Teams.
        fn settle(view: ActiveView, selected: &str, shown: &mut Option<R>, log: &mut Vec<String>) {
            let now = drawer_visible(view, true, R::Files).then_some(R::Files);
            if drawer_open_edge(*shown, now).is_some() {
                log.push(selected.to_string());
            }
            *shown = now;
        }
        // `finish_select_pane` -> `refresh_workspace_inspector` (visibility-guarded).
        fn select(view: ActiveView, log: &mut Vec<String>) {
            if drawer_visible(view, true, R::Files) {
                log.push("new".into());
            }
        }
        // Drawer left open on Files; a pane of another workspace is picked from Teams.
        let fetches = |select_first: bool| {
            let (mut log, mut shown) = (Vec::new(), None::<R>);
            if select_first {
                select(T, &mut log);
                settle(S, "new", &mut shown, &mut log);
            } else {
                settle(S, "old", &mut shown, &mut log);
                select(S, &mut log);
            }
            log
        };
        assert_eq!(
            fetches(false),
            ["old", "new"],
            "switch-first reads the old pane"
        );
        assert_eq!(fetches(true), ["new"]);

        let rail = src("views/right_rail.rs");
        let helper = prod(&rail)
            .split("pub(crate) fn show_pane_in_workspaces")
            .nth(1)
            .unwrap()
            .split("\n    }\n")
            .next()
            .unwrap();
        let (sel, view) = (
            helper.find("self.select_pane(pane_id, cx);").unwrap(),
            helper
                .find("self.set_active_view(ActiveView::Sessions, cx);")
                .unwrap(),
        );
        assert!(
            sel < view,
            "select the target pane before the view edge fetches"
        );
        let ws = src("app/workspaces.rs");
        let pick = prod(&ws)
            .split("QuickSwitcherAction::SelectSession(sid) =>")
            .nth(1)
            .unwrap()
            .split("}\n")
            .next()
            .unwrap();
        assert!(pick.contains("self.show_pane_in_workspaces(sid, cx);"));
        assert!(!pick.contains("set_active_view"));
        let jump = prod(&src("views/todo_panel.rs"))
            .split("fn jump_to_todo_pane")
            .nth(1)
            .unwrap()
            .split("\n    }\n")
            .next()
            .unwrap()
            .to_string();
        assert!(jump.contains("self.show_pane_in_workspaces(pane_id, cx);"));
    }

    fn src(path: &str) -> String {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        std::fs::read_to_string(root.join(path)).unwrap()
    }

    #[test]
    fn late_file_reads_never_reopen_a_preview_out_of_context() {
        use super::{FilePreviewCtx, file_preview_reply_is_current as current};
        let issued = FilePreviewCtx {
            generation: 3,
            tool: Some(R::Files),
            workspace_id: Some("ws-a".into()),
            dir: "/repo".into(),
            server: Some("local".into()),
        };
        assert!(current(&issued, &issued.clone()));
        let with = |f: &dyn Fn(&mut FilePreviewCtx)| {
            let mut now = issued.clone();
            f(&mut now);
            now
        };
        for (why, now) in [
            ("switched to Todo", with(&|c| c.tool = Some(R::Todo))),
            ("switched to Changes", with(&|c| c.tool = Some(R::Changes))),
            ("drawer closed or view left", with(&|c| c.tool = None)),
            ("newer request or discard", with(&|c| c.generation = 4)),
            ("other workspace", with(&|c| c.dir = "/other".into())),
            ("other server", with(&|c| c.server = Some("peer".into()))),
            (
                "other Workspace sharing the same directory",
                with(&|c| c.workspace_id = Some("ws-b".into())),
            ),
        ] {
            assert!(!current(&issued, &now), "{why}");
        }
        // Switching back to Files bumps the generation too (the switch discarded the preview).
        let back = with(&|c| c.generation = 5);
        assert!(!current(&issued, &back), "returned to Files after a switch");
        // Requested while Files was not on screen (e.g. the drawer closed in the same frame).
        let hidden = with(&|c| c.tool = None);
        assert!(!current(&hidden, &hidden.clone()));

        let ws = src("app/workspaces.rs");
        let open = prod(&ws)
            .split("pub(crate) fn open_workspace_file_preview")
            .nth(1)
            .unwrap()
            .split("match res {")
            .next()
            .unwrap();
        assert!(open.contains("self.preview_gen = self.preview_gen.wrapping_add(1);"));
        assert!(open.contains("file_preview_reply_is_current("));
        for rel in ["app/panes.rs", "views/workspaces.rs", "app/workspaces.rs"] {
            assert!(
                !prod(&src(rel)).contains("preview = None"),
                "{rel}: close previews via discard_preview so in-flight reads are invalidated"
            );
        }
        let rail = src("views/right_rail.rs");
        assert_eq!(prod(&rail).matches("preview = None").count(), 1);
        let discard = prod(&rail)
            .split("pub(crate) fn discard_preview")
            .nth(1)
            .unwrap()
            .split("\n    }\n")
            .next()
            .unwrap();
        assert!(discard.contains("self.preview_gen = self.preview_gen.wrapping_add(1);"));
        let clear = prod(&rail)
            .split("pub(crate) fn clear_right_tool_state")
            .nth(1)
            .unwrap();
        assert!(clear.trim_start().contains("self.discard_preview();"));
    }

    fn prod(content: &str) -> &str {
        content.split("#[cfg(test)]").next().unwrap()
    }

    #[test]
    fn drawer_chrome_is_owned_by_the_rail_only() {
        let chrome = src("views/chrome.rs");
        assert!(
            !prod(&chrome).contains("btn-toggle-inspector"),
            "the titlebar Inspector toggle was replaced by the right Tool Rail"
        );
        let ws = src("views/workspaces.rs");
        for id in ["\"rp-files\"", "\"rp-changes\""] {
            assert!(
                !prod(&ws).contains(id),
                "the drawer's horizontal Files | Changes strip was replaced by the rail: {id}"
            );
        }
    }

    #[test]
    fn todo_list_is_fetched_only_at_seed_points_never_by_file_tools() {
        let mut callers = Vec::new();
        for rel in [
            "lib.rs",
            "app/panes.rs",
            "app/workspaces.rs",
            "views/right_rail.rs",
        ] {
            let content = src(rel);
            let body = prod(&content);
            callers.push((rel, body.matches("refresh_todos_async(").count()));
        }
        assert_eq!(
            callers,
            vec![
                ("lib.rs", 0),              // no startup seed (EPOCH2 §10)
                ("app/panes.rs", 1),        // reconnect / resync, only while Todo is shown
                ("app/workspaces.rs", 0),   // Quick Switcher routes through the rail
                ("views/right_rail.rs", 1), // Todo tool becomes visible
            ]
        );
        let ws = src("app/workspaces.rs");
        let inspector = prod(&ws)
            .split("pub(crate) fn refresh_workspace_inspector")
            .nth(1)
            .unwrap()
            .split("pub(crate) fn compute_desired_file_watch")
            .next()
            .unwrap();
        assert!(
            !inspector.contains("list_todos") && !inspector.contains("refresh_todos_async"),
            "Files/Changes refreshes must never fetch todos"
        );
    }
}
