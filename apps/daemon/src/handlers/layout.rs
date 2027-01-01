use chrono::Utc;
use tmate_domain::{LayoutNode, RuntimeKind, SplitDirection, TabLayout, WorkspaceRecord};
use tmate_protocol::{ClientRequest, ClientResponse};

use crate::{TmatedEngine, err_resp};

#[derive(Debug, Clone)]
pub(crate) struct SplitPlacement {
    pub(crate) target_pane_id: String,
    pub(crate) direction: SplitDirection,
}

impl TmatedEngine {
    /// Collect live (`PaneStatus::is_live`) pane IDs in `(workspace_id, tab_num)`,
    /// deterministically ordered by `(pane_num, id)`.
    pub(crate) fn live_pane_ids_in_tab(&self, workspace_id: &str, tab_num: u32) -> Vec<String> {
        let mut panes: Vec<_> = self
            .store
            .list_panes()
            .unwrap_or_default()
            .into_iter()
            .filter(|p| {
                p.workspace_id == workspace_id && p.tab_num == tab_num && p.status.is_live()
            })
            .collect();
        panes.sort_by(|a, b| a.pane_num.cmp(&b.pane_num).then_with(|| a.id.cmp(&b.id)));
        panes.into_iter().map(|p| p.id).collect()
    }

    fn persist_workspace_layout_change(&self, ws: &WorkspaceRecord, reason: &str) {
        if let Err(e) = self.persist_local_workspace(ws) {
            tracing::warn!(workspace_id = %ws.id, "failed to persist tab layout: {e}");
            return;
        }
        self.emit_event(
            "workspace.layout_updated",
            &ws.id,
            format!("Updated tab layout for '{}' ({reason})", ws.name),
            serde_json::json!({ "workspace_id": ws.id, "reason": reason }),
        );
    }

    /// Reconcile `workspace.tab_layouts[tab_num]` on the Workspace's owner daemon.
    ///
    /// - Strictly a no-op on non-owner nodes (B2).
    /// - When 0 live panes remain in `tab_num`, removes `tab_layouts[tab_num]` so
    ///   subsequent reuse of `tab_num` never inherits a stale layout (B1).
    pub(crate) fn reconcile_tab_layout_on_owner(
        &self,
        workspace_id: &str,
        tab_num: u32,
        reason: &str,
    ) -> Option<WorkspaceRecord> {
        if workspace_id.trim().is_empty() || tab_num == 0 {
            return None;
        }
        let Ok(Some(mut ws)) = self.store.get_workspace(workspace_id) else {
            return None;
        };
        if !self.is_local_server_id(&ws.primary_server_id) {
            return None;
        }
        let live_ids = self.live_pane_ids_in_tab(workspace_id, tab_num);
        let existing_root = ws.tab_layouts.get(&tab_num).map(|l| l.root.clone());
        let reconciled = LayoutNode::reconcile_with_panes(existing_root.clone(), &live_ids);

        match reconciled {
            None => {
                if ws.tab_layouts.remove(&tab_num).is_some() {
                    ws.updated_at = Utc::now();
                    self.persist_workspace_layout_change(&ws, reason);
                }
            }
            Some(root) => {
                let unchanged = existing_root.as_ref() == Some(&root);
                if !unchanged {
                    let next_rev = ws
                        .tab_layouts
                        .get(&tab_num)
                        .map(|l| l.revision.saturating_add(1))
                        .unwrap_or(1);
                    let existing_extra = ws
                        .tab_layouts
                        .get(&tab_num)
                        .map(|l| l.extra.clone())
                        .unwrap_or_default();
                    let now = Utc::now();
                    ws.tab_layouts.insert(
                        tab_num,
                        TabLayout {
                            root,
                            revision: next_rev,
                            updated_at: now,
                            extra: existing_extra,
                        },
                    );
                    ws.updated_at = now;
                    self.persist_workspace_layout_change(&ws, reason);
                }
            }
        }
        Some(ws)
    }

    /// Insert `new_pane_id` at `target_pane_id`'s leaf position with `direction` on the
    /// Workspace's owner daemon, persisting a single layout revision without an intermediate
    /// default-`Row` reconcile.
    pub(crate) fn apply_split_layout_on_owner(
        &self,
        workspace_id: &str,
        tab_num: u32,
        target_pane_id: &str,
        new_pane_id: &str,
        direction: SplitDirection,
    ) -> Option<WorkspaceRecord> {
        if workspace_id.trim().is_empty() || tab_num == 0 {
            return None;
        }
        let Ok(Some(mut ws)) = self.store.get_workspace(workspace_id) else {
            return None;
        };
        if !self.is_local_server_id(&ws.primary_server_id) {
            return None;
        }
        let live_ids = self.live_pane_ids_in_tab(&ws.id, tab_num);
        let live_without_new: Vec<String> = live_ids
            .iter()
            .filter(|id| id.as_str() != new_pane_id)
            .cloned()
            .collect();
        let mut root = LayoutNode::reconcile_with_panes(
            ws.tab_layouts.get(&tab_num).map(|l| l.root.clone()),
            &live_without_new,
        )
        .unwrap_or_else(|| LayoutNode::Leaf {
            pane_id: target_pane_id.to_string(),
        });
        if !root.split_leaf(target_pane_id, new_pane_id.to_string(), direction) {
            root = LayoutNode::Split {
                direction,
                ratio_milli: tmate_domain::DEFAULT_SPLIT_RATIO_MILLI,
                first: Box::new(root),
                second: Box::new(LayoutNode::Leaf {
                    pane_id: new_pane_id.to_string(),
                }),
            };
        }
        if let Some(reconciled) = LayoutNode::reconcile_with_panes(Some(root), &live_ids) {
            let next_rev = ws
                .tab_layouts
                .get(&tab_num)
                .map(|l| l.revision.saturating_add(1))
                .unwrap_or(1);
            let existing_extra = ws
                .tab_layouts
                .get(&tab_num)
                .map(|l| l.extra.clone())
                .unwrap_or_default();
            let now = Utc::now();
            ws.tab_layouts.insert(
                tab_num,
                TabLayout {
                    root: reconciled,
                    revision: next_rev,
                    updated_at: now,
                    extra: existing_extra,
                },
            );
            ws.updated_at = now;
            self.persist_workspace_layout_change(&ws, "split_pane");
        }
        Some(ws)
    }

    pub(crate) async fn handle_split_pane(
        &self,
        target_pane_id: String,
        direction: SplitDirection,
        runtime: Option<RuntimeKind>,
        title: Option<String>,
        extra_args: Vec<String>,
        is_forwarded: bool,
    ) -> ClientResponse {
        let Ok(Some(target)) = self.store.get_pane(&target_pane_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("pane {target_pane_id} not found"),
            };
        };

        if !is_forwarded && let Some(pin) = self.forward_target(&target.server_id) {
            let remote_resp = self
                .forward_request_pinned(
                    &pin,
                    ClientRequest::SplitPane {
                        target_pane_id: target_pane_id.clone(),
                        direction,
                        runtime,
                        title,
                        extra_args,
                    },
                )
                .await;
            if let ClientResponse::Pane(mut created) = remote_resp {
                created.server_id = target.server_id.clone();
                created.runner_socket = None;
                self.persist_forwarded_pane_mirror(&pin, &mut created);
                return ClientResponse::Pane(created);
            }
            return remote_resp;
        }

        let new_runtime = runtime.unwrap_or(target.runtime);
        self.handle_create_pane_with_placement(
            target.server_id.clone(),
            target.working_dir.clone(),
            Some(target.workspace_name.clone()),
            title,
            new_runtime,
            target.use_devcontainer,
            Vec::new(),
            None,
            extra_args,
            Some(target.workspace_id.clone()),
            Some(target.tab_num),
            None,
            None,
            false,
            true,
            Some(SplitPlacement {
                target_pane_id,
                direction,
            }),
            None,
        )
        .await
    }

    pub(crate) async fn handle_update_tab_layout(
        &self,
        workspace_id: String,
        tab_num: u32,
        mut root: LayoutNode,
        expected_revision: Option<u64>,
        is_forwarded: bool,
    ) -> ClientResponse {
        let Ok(Some(mut ws)) = self.store.get_workspace(&workspace_id) else {
            return ClientResponse::Error {
                code: "not_found".into(),
                message: format!("workspace {workspace_id} not found"),
            };
        };

        if !is_forwarded && let Some(pin) = self.forward_target(&ws.primary_server_id) {
            let remote_resp = self
                .forward_request_pinned(
                    &pin,
                    ClientRequest::UpdateTabLayout {
                        workspace_id: workspace_id.clone(),
                        tab_num,
                        root,
                        expected_revision,
                    },
                )
                .await;
            if let ClientResponse::Workspace(mut updated) = remote_resp {
                updated.primary_server_id = ws.primary_server_id;
                self.persist_forwarded_workspace_mirror(&pin, &mut updated);
                return ClientResponse::Workspace(updated);
            }
            return remote_resp;
        }

        if !self.is_local_server_id(&ws.primary_server_id) {
            return ClientResponse::Error {
                code: "not_workspace_owner".into(),
                message: format!(
                    "workspace '{}' is owned by '{}' which is not reachable",
                    ws.id, ws.primary_server_id
                ),
            };
        }

        let current_rev = ws
            .tab_layouts
            .get(&tab_num)
            .map(|l| l.revision)
            .unwrap_or(0);
        if let Some(exp) = expected_revision
            && exp != current_rev
        {
            return ClientResponse::Error {
                code: "layout_revision_conflict".into(),
                message: format!(
                    "expected tab layout revision {exp}, current revision is {current_rev}"
                ),
            };
        }

        root.clamp_ratios();
        let live_ids = self.live_pane_ids_in_tab(&ws.id, tab_num);
        let now = Utc::now();
        match LayoutNode::reconcile_with_panes(Some(root), &live_ids) {
            None => {
                ws.tab_layouts.remove(&tab_num);
            }
            Some(reconciled) => {
                let existing_extra = ws
                    .tab_layouts
                    .get(&tab_num)
                    .map(|l| l.extra.clone())
                    .unwrap_or_default();
                ws.tab_layouts.insert(
                    tab_num,
                    TabLayout {
                        root: reconciled,
                        revision: current_rev.saturating_add(1),
                        updated_at: now,
                        extra: existing_extra,
                    },
                );
            }
        }
        ws.updated_at = now;
        if let Err(e) = self.persist_local_workspace(&ws) {
            return err_resp("storage", e);
        }
        self.emit_event(
            "workspace.layout_updated",
            &ws.id,
            format!("Updated tab {tab_num} layout for '{}'", ws.name),
            serde_json::json!({ "workspace_id": ws.id, "tab_num": tab_num }),
        );
        ClientResponse::Workspace(ws)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DaemonConfig;
    use tmate_domain::{PaneRecord, PaneStatus, WorkspaceOwnership};

    async fn test_engine() -> (tempfile::TempDir, std::sync::Arc<TmatedEngine>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = DaemonConfig {
            data_dir: dir.path().to_path_buf(),
            config_dir: dir.path().to_path_buf(),
            ipc_endpoint: dir.path().join("tm.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".to_string(),
            sandbox_mode: true,
            node_name: Some("layout-test".to_string()),
            runner_binary: crate::find_sibling_runner_binary(),
            repo_root_hint: None,
        };
        let engine = TmatedEngine::initialize(cfg).await.expect("engine");
        (dir, engine)
    }

    fn seed_workspace_and_pane(
        engine: &TmatedEngine,
        ws_id: &str,
        pane_id: &str,
        tab_num: u32,
        pane_num: u32,
    ) {
        if engine.store.get_workspace(ws_id).unwrap().is_none() {
            engine
                .store
                .upsert_workspace(&WorkspaceRecord {
                    id: ws_id.into(),
                    workspace_num: 1,
                    name: "demo".into(),
                    primary_server_id: "local".into(),
                    root_path: "/tmp/demo".into(),
                    ownership: WorkspaceOwnership::Active,
                    ..Default::default()
                })
                .unwrap();
        }
        engine
            .store
            .upsert_pane(&PaneRecord {
                id: pane_id.into(),
                workspace_id: ws_id.into(),
                workspace_num: 1,
                tab_num,
                pane_num,
                workspace_name: "demo".into(),
                server_id: "local".into(),
                title: pane_id.into(),
                working_dir: "/tmp/demo".into(),
                runtime: RuntimeKind::LoginShell,
                status: PaneStatus::Running,
                ..Default::default()
            })
            .unwrap();
    }

    #[tokio::test]
    async fn closing_last_pane_in_tab_deletes_tab_layout_so_reused_tab_num_starts_clean() {
        let (_dir, engine) = test_engine().await;
        seed_workspace_and_pane(&engine, "ws-1", "pane-a", 1, 1);
        seed_workspace_and_pane(&engine, "ws-1", "pane-b", 1, 2);
        // A pane in another tab keeps the workspace alive once tab 1 is emptied.
        seed_workspace_and_pane(&engine, "ws-1", "pane-keep", 2, 1);

        // Commit a custom Column split with ratio 320.
        let custom_root = LayoutNode::Split {
            direction: SplitDirection::Column,
            ratio_milli: 320,
            first: Box::new(LayoutNode::Leaf {
                pane_id: "pane-a".into(),
            }),
            second: Box::new(LayoutNode::Leaf {
                pane_id: "pane-b".into(),
            }),
        };
        let resp = engine
            .handle_update_tab_layout("ws-1".into(), 1, custom_root.clone(), None, false)
            .await;
        let ws = match resp {
            ClientResponse::Workspace(w) => w,
            other => panic!("expected Workspace, got {other:?}"),
        };
        assert_eq!(ws.tab_layouts.get(&1).unwrap().revision, 1);
        assert_eq!(ws.tab_layouts.get(&1).unwrap().root, custom_root);

        // Stop pane-a -> layout collapses to Leaf(pane-b).
        let _ = engine.handle_stop_pane("pane-a".into(), false).await;
        let ws = engine.store.get_workspace("ws-1").unwrap().unwrap();
        assert_eq!(
            ws.tab_layouts.get(&1).unwrap().root,
            LayoutNode::Leaf {
                pane_id: "pane-b".into()
            }
        );

        // Stop pane-b (last pane in tab 1) -> tab_layouts[1] MUST be deleted (B1).
        let _ = engine.handle_stop_pane("pane-b".into(), false).await;
        let ws = engine.store.get_workspace("ws-1").unwrap().unwrap();
        assert!(
            !ws.tab_layouts.contains_key(&1),
            "tab_layouts[1] must be removed when last pane in tab 1 closes"
        );

        // Reuse tab_num = 1 with a brand-new pane-c -> starts fresh at Leaf(pane-c), rev 1.
        seed_workspace_and_pane(&engine, "ws-1", "pane-c", 1, 1);
        engine.reconcile_tab_layout_on_owner("ws-1", 1, "test_reuse");
        let ws = engine.store.get_workspace("ws-1").unwrap().unwrap();
        let layout = ws.tab_layouts.get(&1).expect("new layout");
        assert_eq!(layout.revision, 1);
        assert_eq!(
            layout.root,
            LayoutNode::Leaf {
                pane_id: "pane-c".into()
            }
        );
    }

    #[tokio::test]
    async fn update_tab_layout_rejects_stale_expected_revision_and_clamps_ratio() {
        let (_dir, engine) = test_engine().await;
        seed_workspace_and_pane(&engine, "ws-2", "p1", 1, 1);
        seed_workspace_and_pane(&engine, "ws-2", "p2", 1, 2);

        let root = LayoutNode::Split {
            direction: SplitDirection::Row,
            ratio_milli: 990,
            first: Box::new(LayoutNode::Leaf {
                pane_id: "p1".into(),
            }),
            second: Box::new(LayoutNode::Leaf {
                pane_id: "p2".into(),
            }),
        };
        let resp = engine
            .handle_update_tab_layout("ws-2".into(), 1, root.clone(), Some(0), false)
            .await;
        let ws = match resp {
            ClientResponse::Workspace(w) => w,
            other => panic!("expected Workspace, got {other:?}"),
        };
        match &ws.tab_layouts.get(&1).unwrap().root {
            LayoutNode::Split { ratio_milli, .. } => assert_eq!(*ratio_milli, 850),
            other => panic!("expected Split, got {other:?}"),
        }

        // Stale expected_revision = 0 must fail cleanly.
        let conflict = engine
            .handle_update_tab_layout("ws-2".into(), 1, root, Some(0), false)
            .await;
        assert!(matches!(
            conflict,
            ClientResponse::Error { code, .. } if code == "layout_revision_conflict"
        ));
    }

    #[tokio::test]
    async fn split_column_persists_single_layout_revision_without_intermediate_row() {
        let (dir, engine) = test_engine().await;
        let work_dir = dir.path().to_string_lossy().into_owned();
        engine
            .store
            .upsert_workspace(&WorkspaceRecord {
                id: "ws-col".into(),
                workspace_num: 1,
                name: "demo".into(),
                primary_server_id: "local".into(),
                root_path: work_dir.clone(),
                ownership: WorkspaceOwnership::Active,
                ..Default::default()
            })
            .unwrap();
        engine
            .store
            .upsert_pane(&PaneRecord {
                id: "pane-base".into(),
                workspace_id: "ws-col".into(),
                workspace_num: 1,
                tab_num: 1,
                pane_num: 1,
                workspace_name: "demo".into(),
                server_id: "local".into(),
                title: "pane-base".into(),
                working_dir: work_dir,
                runtime: RuntimeKind::LoginShell,
                status: PaneStatus::Running,
                ..Default::default()
            })
            .unwrap();

        let mut rx = engine.events_tx.subscribe();
        let resp = engine
            .handle_split_pane(
                "pane-base".into(),
                SplitDirection::Column,
                None,
                None,
                Vec::new(),
                false,
            )
            .await;
        let new_pane = match resp {
            ClientResponse::Pane(p) => p,
            other => panic!("expected Pane from handle_split_pane, got {other:?}"),
        };

        let mut layout_events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if ev.event_type == "workspace.layout_updated" {
                layout_events.push(ev);
            }
        }
        assert_eq!(
            layout_events.len(),
            1,
            "Column split must emit exactly one workspace.layout_updated event, got {layout_events:?}"
        );
        assert_eq!(
            layout_events[0]
                .payload
                .get("reason")
                .and_then(|v| v.as_str()),
            Some("split_pane")
        );

        let ws = engine.store.get_workspace("ws-col").unwrap().unwrap();
        let layout = ws.tab_layouts.get(&1).expect("tab 1 layout");
        assert_eq!(
            layout.revision, 1,
            "Column split on single-pane tab must persist revision 1 (no intermediate Row revision)"
        );
        assert_eq!(
            layout.root,
            LayoutNode::Split {
                direction: SplitDirection::Column,
                ratio_milli: tmate_domain::DEFAULT_SPLIT_RATIO_MILLI,
                first: Box::new(LayoutNode::Leaf {
                    pane_id: "pane-base".into(),
                }),
                second: Box::new(LayoutNode::Leaf {
                    pane_id: new_pane.id.clone(),
                }),
            }
        );

        // Ensure no intermediate Row layout was ever written to causal history
        // (workspace auto-name sync may append an additional workspace causal event,
        // but every causal snapshot must already carry the final Column split).
        let causal = engine
            .store
            .events_missing_for(&tmate_domain::VersionVector::default())
            .unwrap();
        let ws_causal: Vec<WorkspaceRecord> = causal
            .into_iter()
            .filter(|e| e.entity_type == "workspace" && e.entity_id == "ws-col")
            .filter_map(|e| serde_json::from_str(&e.payload_json).ok())
            .collect();
        assert!(!ws_causal.is_empty());
        for rec in &ws_causal {
            assert!(
                matches!(
                    rec.tab_layouts.get(&1).map(|l| &l.root),
                    Some(LayoutNode::Split {
                        direction: SplitDirection::Column,
                        ..
                    })
                ),
                "no causal event may contain an intermediate Row layout: {:?}",
                rec.tab_layouts.get(&1)
            );
        }

        let _ = engine.handle_stop_pane(new_pane.id, false).await;
    }
}
