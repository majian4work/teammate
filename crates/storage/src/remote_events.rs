//! Atomic apply of replicated (L3) causal events whose projection is a plain SQLite write.
//!
//! The version vector is the per-origin `MAX(origin_seq)` of stored events and a stored event
//! is never applied again, so an event must never be stored without its projection. Each
//! [`RemoteProjection`] is therefore written in the same IMMEDIATE transaction as its event:
//! on any storage error both roll back and the caller keeps the origin below that sequence.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use tmate_domain::{
    ApprovalItem, BotRule, CausalEvent, PaneRecord, ServerRecord, ServerSource, ServerTombstone,
    Team, TeamMessage, WorkspaceRecord,
};

use crate::{StorageError, Store};

/// Local projection of one replicated causal event, written atomically with the event by
/// [`Store::apply_remote_event`].
pub enum RemoteProjection<'a> {
    /// Nothing to project (unknown type or undecodable payload): store the event only.
    None,
    TeamMessage(&'a TeamMessage),
    /// Upsert unless a `team_deleted` tombstone is stored or the local copy is newer.
    Team(&'a Team),
    /// Delete the Team and its messages.
    TeamDeleted(&'a str),
    BotRule(&'a BotRule),
    /// Merge with the owner-protection predicate (`true` if a server id is the event's origin).
    Approval {
        item: &'a ApprovalItem,
        from_owner: &'a dyn Fn(&str) -> bool,
    },
    /// Delete the workspace mirror and its panes if `owned_by_origin(primary_server_id)`.
    WorkspaceDeleted {
        workspace_id: &'a str,
        owned_by_origin: &'a dyn Fn(&str) -> bool,
    },
    /// Delete the pane mirror if `owned_by_origin(server_id)`.
    PaneDeleted {
        pane_id: &'a str,
        owned_by_origin: &'a dyn Fn(&str) -> bool,
    },
    /// Remove every paired Mesh peer record the tombstone matches.
    ServerTombstone(&'a ServerTombstone),
}

/// Rows removed by a projection whose in-memory allocation reservations are released after
/// the commit.
enum Released {
    Nothing,
    Workspace(String),
    Pane(Box<PaneRecord>),
}

impl Store {
    /// Store `ev` and, only if it is new, its `projection` in one IMMEDIATE transaction.
    /// Returns `None` when `(origin_node_id, origin_seq)` was already stored (nothing is
    /// projected), otherwise whether the projection changed local state. Any error rolls back
    /// both writes.
    pub fn apply_remote_event(
        &self,
        ev: &CausalEvent,
        projection: RemoteProjection<'_>,
    ) -> Result<Option<bool>, StorageError> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !Self::insert_causal_event_locked(&tx, ev)? {
            return Ok(None);
        }
        let (changed, released) = project_locked(&tx, projection)?;
        tx.commit()?;
        drop(conn);
        match released {
            Released::Nothing => {}
            Released::Workspace(id) => self.release_workspace_tab_allocs(&id),
            Released::Pane(pane) => self.release_pane_allocs(&pane),
        }
        Ok(Some(changed))
    }

    /// Whether the causal slot `(origin_node_id, origin_seq)` is already stored.
    pub fn has_causal_event_slot(
        &self,
        origin_node_id: &str,
        origin_seq: u64,
    ) -> Result<bool, StorageError> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        Ok(conn
            .query_row(
                "SELECT 1 FROM causal_events WHERE origin_node_id = ?1 AND origin_seq = ?2",
                params![origin_node_id, origin_seq as i64],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    pub(crate) fn upsert_team_locked(conn: &Connection, team: &Team) -> Result<(), StorageError> {
        let json = serde_json::to_string(team)?;
        conn.execute(
            "INSERT OR REPLACE INTO teams (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
            params![team.id, json, team.updated_at_ms],
        )?;
        Ok(())
    }

    pub(crate) fn get_team_locked(
        conn: &Connection,
        team_id: &str,
    ) -> Result<Option<Team>, StorageError> {
        let raw: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM teams WHERE id = ?1",
                params![team_id],
                |row| row.get(0),
            )
            .optional()?;
        raw.map(|j| serde_json::from_str(&j).map_err(StorageError::from))
            .transpose()
    }

    pub(crate) fn delete_team_locked(
        conn: &Connection,
        team_id: &str,
    ) -> Result<bool, StorageError> {
        conn.execute(
            "DELETE FROM team_messages WHERE team_id = ?1",
            params![team_id],
        )?;
        Ok(conn.execute("DELETE FROM teams WHERE id = ?1", params![team_id])? > 0)
    }

    pub(crate) fn upsert_bot_rule_locked(
        conn: &Connection,
        rule: &BotRule,
    ) -> Result<(), StorageError> {
        let json = serde_json::to_string(rule)?;
        conn.execute(
            "INSERT OR REPLACE INTO bot_rules (id, payload_json, updated_at) VALUES (?1, ?2, ?3)",
            params![rule.id, json, rule.updated_at.to_rfc3339()],
        )?;
        Ok(())
    }

    pub(crate) fn merge_replicated_approval_locked(
        conn: &Connection,
        item: &ApprovalItem,
        from_owner: &dyn Fn(&str) -> bool,
    ) -> Result<Option<ApprovalItem>, StorageError> {
        let existing = Self::get_approval_locked(conn, &item.id)?;
        let Some(merged) =
            tmate_domain::merge_replicated_approval(existing.as_ref(), item, from_owner)
        else {
            return Ok(None);
        };
        Self::write_approval_locked(conn, &merged)?;
        Ok(Some(merged))
    }

    /// Delete `workspace_id`, its panes and hierarchy counters; returns the deleted pane count.
    pub(crate) fn delete_workspace_and_panes_locked(
        conn: &Connection,
        workspace_id: &str,
    ) -> Result<usize, StorageError> {
        let mut pane_ids = Vec::new();
        {
            let mut stmt = conn.prepare("SELECT id, payload_json FROM panes")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (id, json) = row?;
                if let Ok(pane) = serde_json::from_str::<PaneRecord>(&json)
                    && pane.workspace_id == workspace_id
                {
                    pane_ids.push(id);
                }
            }
        }
        for pid in &pane_ids {
            conn.execute("DELETE FROM panes WHERE id = ?1", params![pid])?;
        }
        conn.execute(
            "DELETE FROM workspaces WHERE id = ?1",
            params![workspace_id],
        )?;
        conn.execute(
            "DELETE FROM meta WHERE key = ?1 OR key LIKE ?2",
            params![
                format!("next_num:t:{workspace_id}"),
                format!("next_num:p:{workspace_id}:%"),
            ],
        )?;
        Ok(pane_ids.len())
    }

    /// Delete pane `id`; returns whether a row was removed and its decoded record.
    pub(crate) fn delete_pane_locked(
        conn: &Connection,
        id: &str,
    ) -> Result<(bool, Option<PaneRecord>), StorageError> {
        let existing = Self::load_payload_locked::<PaneRecord>(conn, "panes", id)?;
        let deleted = conn.execute("DELETE FROM panes WHERE id = ?1", params![id])? > 0;
        Ok((deleted, existing))
    }

    /// Release the in-memory tab/pane number reservations of a deleted workspace.
    pub(crate) fn release_workspace_tab_allocs(&self, workspace_id: &str) {
        let mut recent = self
            .recent_allocs
            .lock()
            .expect("recent_allocs mutex poisoned");
        recent.remove(&format!("t:{workspace_id}"));
        let p_prefix = format!("p:{workspace_id}:");
        recent.retain(|k, _| !k.starts_with(&p_prefix));
    }
}

fn project_locked(
    conn: &Connection,
    projection: RemoteProjection<'_>,
) -> Result<(bool, Released), StorageError> {
    let changed = match projection {
        RemoteProjection::None => false,
        RemoteProjection::TeamMessage(msg) => {
            Store::upsert_team_message_locked(conn, msg)?;
            true
        }
        RemoteProjection::Team(team) => {
            // Team ids are never reused: once a `team_deleted` is stored no snapshot may revive
            // the Team, whatever its clock or batch.
            let tombstoned = conn
                .query_row(
                    "SELECT 1 FROM causal_events WHERE entity_type = 'team_deleted' AND entity_id = ?1 LIMIT 1",
                    params![team.id],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            let newer = !tombstoned
                && Store::get_team_locked(conn, &team.id)?
                    .is_none_or(|cur| team.updated_at_ms >= cur.updated_at_ms);
            if newer {
                Store::upsert_team_locked(conn, team)?;
            }
            newer
        }
        RemoteProjection::TeamDeleted(team_id) => Store::delete_team_locked(conn, team_id)?,
        RemoteProjection::BotRule(rule) => {
            Store::upsert_bot_rule_locked(conn, rule)?;
            true
        }
        RemoteProjection::Approval { item, from_owner } => {
            Store::merge_replicated_approval_locked(conn, item, from_owner)?.is_some()
        }
        RemoteProjection::WorkspaceDeleted {
            workspace_id,
            owned_by_origin,
        } => {
            let owned =
                Store::load_payload_locked::<WorkspaceRecord>(conn, "workspaces", workspace_id)?
                    .is_some_and(|ws| owned_by_origin(&ws.primary_server_id));
            if !owned {
                return Ok((false, Released::Nothing));
            }
            Store::delete_workspace_and_panes_locked(conn, workspace_id)?;
            return Ok((true, Released::Workspace(workspace_id.to_string())));
        }
        RemoteProjection::PaneDeleted {
            pane_id,
            owned_by_origin,
        } => {
            let owned = Store::load_payload_locked::<PaneRecord>(conn, "panes", pane_id)?
                .is_some_and(|pane| owned_by_origin(&pane.server_id));
            if !owned {
                return Ok((false, Released::Nothing));
            }
            return Ok(match Store::delete_pane_locked(conn, pane_id)? {
                (true, Some(pane)) => (true, Released::Pane(Box::new(pane))),
                (deleted, _) => (deleted, Released::Nothing),
            });
        }
        RemoteProjection::ServerTombstone(tomb) => {
            let mut matched = Vec::new();
            {
                let mut stmt = conn.prepare("SELECT id, payload_json FROM servers")?;
                let rows = stmt.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?;
                for row in rows {
                    let (id, json) = row?;
                    let srv: ServerRecord = serde_json::from_str(&json)?;
                    if srv.id != "local"
                        && srv.source == ServerSource::MeshPeer
                        && tomb.matches(&srv.id, srv.node_id.as_deref())
                    {
                        matched.push(id);
                    }
                }
            }
            for id in &matched {
                conn.execute("DELETE FROM servers WHERE id = ?1", params![id])?;
            }
            !matched.is_empty()
        }
    };
    Ok((changed, Released::Nothing))
}
