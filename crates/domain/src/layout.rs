use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::PaneId;

/// Minimum allowed split ratio (15% of parent).
pub const MIN_SPLIT_RATIO_MILLI: u16 = 150;
/// Maximum allowed split ratio (85% of parent).
pub const MAX_SPLIT_RATIO_MILLI: u16 = 850;
/// Default balanced split ratio (50% / 50%).
pub const DEFAULT_SPLIT_RATIO_MILLI: u16 = 500;

/// Orientation of a split container.
///
/// Named `Row` / `Column` (per CSS flexbox / B3 decision) to avoid the
/// vim-vs-tmux ambiguity of `horizontal` / `vertical`:
/// - `Row`: children are arranged side-by-side (left | right).
/// - `Column`: children are stacked top-to-bottom (top / bottom).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitDirection {
    Row,
    Column,
}

/// Cardinal direction for geometric focus movement across a split layout tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaneNavDirection {
    Left,
    Right,
    Up,
    Down,
}

/// Binary split tree node inside a Tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LayoutNode {
    Leaf {
        pane_id: PaneId,
    },
    Split {
        direction: SplitDirection,
        /// Proportion of `first` in permille (`150..=850`, default `500`).
        #[serde(default = "default_ratio_milli")]
        ratio_milli: u16,
        first: Box<LayoutNode>,
        second: Box<LayoutNode>,
    },
}

fn default_ratio_milli() -> u16 {
    DEFAULT_SPLIT_RATIO_MILLI
}

/// Shared split layout for a single Tab (`tab_num`) inside a Workspace.
///
/// Owned by the Workspace's owner `tmated` and replicated inside
/// `WorkspaceRecord.tab_layouts`. Focus and zoom remain strictly client-local.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TabLayout {
    pub root: LayoutNode,
    pub revision: u64,
    pub updated_at: DateTime<Utc>,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for TabLayout {
    fn default() -> Self {
        Self {
            root: LayoutNode::Leaf {
                pane_id: String::new(),
            },
            revision: 0,
            updated_at: Utc::now(),
            extra: serde_json::Map::new(),
        }
    }
}

pub fn clamp_ratio_milli(ratio: u16) -> u16 {
    ratio.clamp(MIN_SPLIT_RATIO_MILLI, MAX_SPLIT_RATIO_MILLI)
}

impl LayoutNode {
    /// Clamp every `Split::ratio_milli` in the subtree to `150..=850`.
    pub fn clamp_ratios(&mut self) {
        if let LayoutNode::Split {
            ratio_milli,
            first,
            second,
            ..
        } = self
        {
            *ratio_milli = clamp_ratio_milli(*ratio_milli);
            first.clamp_ratios();
            second.clamp_ratios();
        }
    }

    pub fn contains_pane(&self, target: &str) -> bool {
        match self {
            LayoutNode::Leaf { pane_id } => pane_id == target,
            LayoutNode::Split { first, second, .. } => {
                first.contains_pane(target) || second.contains_pane(target)
            }
        }
    }

    pub fn collect_panes(&self, out: &mut Vec<PaneId>) {
        match self {
            LayoutNode::Leaf { pane_id } => out.push(pane_id.clone()),
            LayoutNode::Split { first, second, .. } => {
                first.collect_panes(out);
                second.collect_panes(out);
            }
        }
    }

    /// Replace the leaf matching `target_pane_id` with a balanced `Split`
    /// containing `target_pane_id` as `first` and `new_pane_id` as `second`.
    pub fn split_leaf(
        &mut self,
        target_pane_id: &str,
        new_pane_id: PaneId,
        direction: SplitDirection,
    ) -> bool {
        match self {
            LayoutNode::Leaf { pane_id } if pane_id == target_pane_id => {
                let existing = pane_id.clone();
                *self = LayoutNode::Split {
                    direction,
                    ratio_milli: DEFAULT_SPLIT_RATIO_MILLI,
                    first: Box::new(LayoutNode::Leaf { pane_id: existing }),
                    second: Box::new(LayoutNode::Leaf {
                        pane_id: new_pane_id,
                    }),
                };
                true
            }
            LayoutNode::Leaf { .. } => false,
            LayoutNode::Split { first, second, .. } => {
                if first.split_leaf(target_pane_id, new_pane_id.clone(), direction) {
                    true
                } else {
                    second.split_leaf(target_pane_id, new_pane_id, direction)
                }
            }
        }
    }

    /// Remove `target_pane_id` from the tree, collapsing its parent `Split` to
    /// the surviving sibling. Returns `None` if the removed leaf was the root.
    pub fn remove_pane(self, target_pane_id: &str) -> Option<LayoutNode> {
        match self {
            LayoutNode::Leaf { pane_id } => {
                if pane_id == target_pane_id {
                    None
                } else {
                    Some(LayoutNode::Leaf { pane_id })
                }
            }
            LayoutNode::Split {
                direction,
                ratio_milli,
                first,
                second,
            } => {
                let first = first.remove_pane(target_pane_id);
                let second = second.remove_pane(target_pane_id);
                match (first, second) {
                    (Some(f), Some(s)) => Some(LayoutNode::Split {
                        direction,
                        ratio_milli: clamp_ratio_milli(ratio_milli),
                        first: Box::new(f),
                        second: Box::new(s),
                    }),
                    (Some(only), None) | (None, Some(only)) => Some(only),
                    (None, None) => None,
                }
            }
        }
    }

    /// Update the `ratio_milli` of the `Split` node addressed by `path`
    /// (`false` = `first`, `true` = `second`).
    pub fn update_ratio_at_path(&mut self, path: &[bool], next_ratio_milli: u16) -> bool {
        match self {
            LayoutNode::Leaf { .. } => false,
            LayoutNode::Split {
                ratio_milli,
                first,
                second,
                ..
            } => match path.split_first() {
                None => {
                    *ratio_milli = clamp_ratio_milli(next_ratio_milli);
                    true
                }
                Some((false, rest)) => first.update_ratio_at_path(rest, next_ratio_milli),
                Some((true, rest)) => second.update_ratio_at_path(rest, next_ratio_milli),
            },
        }
    }

    /// Reconcile an optional layout tree with the authoritative set of live
    /// pane IDs in a Tab:
    /// - Drops any leaves whose `pane_id` is not in `live_pane_ids` or is duplicated.
    /// - Collapses single-child `Split` nodes.
    /// - Appends any live `pane_id` missing from the tree as a `Row` split (`500`).
    /// - Returns `None` when `live_pane_ids` is empty (so the owner removes `tab_layouts[tab_num]`).
    pub fn reconcile_with_panes(
        existing: Option<LayoutNode>,
        live_pane_ids: &[PaneId],
    ) -> Option<LayoutNode> {
        if live_pane_ids.is_empty() {
            return None;
        }
        let live_set: HashSet<&str> = live_pane_ids.iter().map(String::as_str).collect();
        let mut seen: HashSet<String> = HashSet::new();

        fn prune(
            node: LayoutNode,
            live: &HashSet<&str>,
            seen: &mut HashSet<String>,
        ) -> Option<LayoutNode> {
            match node {
                LayoutNode::Leaf { pane_id } => {
                    if live.contains(pane_id.as_str()) && seen.insert(pane_id.clone()) {
                        Some(LayoutNode::Leaf { pane_id })
                    } else {
                        None
                    }
                }
                LayoutNode::Split {
                    direction,
                    ratio_milli,
                    first,
                    second,
                } => {
                    let f = prune(*first, live, seen);
                    let s = prune(*second, live, seen);
                    match (f, s) {
                        (Some(f), Some(s)) => Some(LayoutNode::Split {
                            direction,
                            ratio_milli: clamp_ratio_milli(ratio_milli),
                            first: Box::new(f),
                            second: Box::new(s),
                        }),
                        (Some(only), None) | (None, Some(only)) => Some(only),
                        (None, None) => None,
                    }
                }
            }
        }

        let mut root = existing.and_then(|n| prune(n, &live_set, &mut seen));
        for pid in live_pane_ids {
            if seen.insert(pid.clone()) {
                let leaf = LayoutNode::Leaf {
                    pane_id: pid.clone(),
                };
                root = Some(match root {
                    None => leaf,
                    Some(existing_root) => LayoutNode::Split {
                        direction: SplitDirection::Row,
                        ratio_milli: DEFAULT_SPLIT_RATIO_MILLI,
                        first: Box::new(existing_root),
                        second: Box::new(leaf),
                    },
                });
            }
        }
        if let Some(r) = root.as_mut() {
            r.clamp_ratios();
        }
        root
    }

    /// Find the closest geometric neighbor pane in `dir` within the normalized
    /// `[0.0, 1.0] x [0.0, 1.0]` layout projection.
    pub fn neighbor_pane(&self, current_pane_id: &str, dir: PaneNavDirection) -> Option<PaneId> {
        #[derive(Clone, Copy)]
        struct Rect {
            x0: f64,
            y0: f64,
            x1: f64,
            y1: f64,
        }
        fn project(node: &LayoutNode, r: Rect, out: &mut Vec<(PaneId, Rect)>) {
            match node {
                LayoutNode::Leaf { pane_id } => out.push((pane_id.clone(), r)),
                LayoutNode::Split {
                    direction,
                    ratio_milli,
                    first,
                    second,
                } => {
                    let frac = clamp_ratio_milli(*ratio_milli) as f64 / 1000.0;
                    match direction {
                        SplitDirection::Row => {
                            let split_x = r.x0 + (r.x1 - r.x0) * frac;
                            project(
                                first,
                                Rect {
                                    x0: r.x0,
                                    y0: r.y0,
                                    x1: split_x,
                                    y1: r.y1,
                                },
                                out,
                            );
                            project(
                                second,
                                Rect {
                                    x0: split_x,
                                    y0: r.y0,
                                    x1: r.x1,
                                    y1: r.y1,
                                },
                                out,
                            );
                        }
                        SplitDirection::Column => {
                            let split_y = r.y0 + (r.y1 - r.y0) * frac;
                            project(
                                first,
                                Rect {
                                    x0: r.x0,
                                    y0: r.y0,
                                    x1: r.x1,
                                    y1: split_y,
                                },
                                out,
                            );
                            project(
                                second,
                                Rect {
                                    x0: r.x0,
                                    y0: split_y,
                                    x1: r.x1,
                                    y1: r.y1,
                                },
                                out,
                            );
                        }
                    }
                }
            }
        }

        let mut rects = Vec::new();
        project(
            self,
            Rect {
                x0: 0.0,
                y0: 0.0,
                x1: 1.0,
                y1: 1.0,
            },
            &mut rects,
        );
        let cur = rects.iter().find(|(id, _)| id == current_pane_id)?.1;
        let cur_cx = (cur.x0 + cur.x1) * 0.5;
        let cur_cy = (cur.y0 + cur.y1) * 0.5;
        const EPS: f64 = 1e-6;

        let mut best: Option<(f64, f64, f64, &str)> = None;
        for (id, r) in &rects {
            if id == current_pane_id {
                continue;
            }
            let (primary_dist, overlap, center_dist) = match dir {
                PaneNavDirection::Right => {
                    let overlap_y = cur.y1.min(r.y1) - cur.y0.max(r.y0);
                    if r.x0 < cur.x1 - EPS || overlap_y <= EPS {
                        continue;
                    }
                    let rc_y = (r.y0 + r.y1) * 0.5;
                    ((r.x0 - cur.x1).max(0.0), overlap_y, (rc_y - cur_cy).abs())
                }
                PaneNavDirection::Left => {
                    let overlap_y = cur.y1.min(r.y1) - cur.y0.max(r.y0);
                    if r.x1 > cur.x0 + EPS || overlap_y <= EPS {
                        continue;
                    }
                    let rc_y = (r.y0 + r.y1) * 0.5;
                    ((cur.x0 - r.x1).max(0.0), overlap_y, (rc_y - cur_cy).abs())
                }
                PaneNavDirection::Down => {
                    let overlap_x = cur.x1.min(r.x1) - cur.x0.max(r.x0);
                    if r.y0 < cur.y1 - EPS || overlap_x <= EPS {
                        continue;
                    }
                    let rc_x = (r.x0 + r.x1) * 0.5;
                    ((r.y0 - cur.y1).max(0.0), overlap_x, (rc_x - cur_cx).abs())
                }
                PaneNavDirection::Up => {
                    let overlap_x = cur.x1.min(r.x1) - cur.x0.max(r.x0);
                    if r.y1 > cur.y0 + EPS || overlap_x <= EPS {
                        continue;
                    }
                    let rc_x = (r.x0 + r.x1) * 0.5;
                    ((cur.y0 - r.y1).max(0.0), overlap_x, (rc_x - cur_cx).abs())
                }
            };
            let is_better = match best {
                None => true,
                Some((bp, bo, bc, _)) => {
                    if (primary_dist - bp).abs() > EPS {
                        primary_dist < bp
                    } else if (overlap - bo).abs() > EPS {
                        overlap > bo
                    } else {
                        center_dist < bc
                    }
                }
            };
            if is_better {
                best = Some((primary_dist, overlap, center_dist, id.as_str()));
            }
        }
        best.map(|(_, _, _, id)| id.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_and_remove_pane_collapses_parent_cleanly() {
        let mut root = LayoutNode::Leaf {
            pane_id: "p1".into(),
        };
        assert!(root.split_leaf("p1", "p2".into(), SplitDirection::Row));
        assert!(root.split_leaf("p2", "p3".into(), SplitDirection::Column));
        let mut ids = Vec::new();
        root.collect_panes(&mut ids);
        assert_eq!(ids, vec!["p1", "p2", "p3"]);

        // Removing p2 collapses the inner Column split to Leaf(p3).
        let after = root.remove_pane("p2").expect("surviving tree");
        assert_eq!(
            after,
            LayoutNode::Split {
                direction: SplitDirection::Row,
                ratio_milli: 500,
                first: Box::new(LayoutNode::Leaf {
                    pane_id: "p1".into()
                }),
                second: Box::new(LayoutNode::Leaf {
                    pane_id: "p3".into()
                }),
            }
        );

        // Removing remaining panes yields None.
        let after = after.remove_pane("p1").expect("p3 remains");
        assert_eq!(
            after,
            LayoutNode::Leaf {
                pane_id: "p3".into()
            }
        );
        assert!(after.remove_pane("p3").is_none());
    }

    #[test]
    fn reconcile_prunes_dead_and_duplicate_leaves_appends_missing_and_clamps() {
        let dirty = LayoutNode::Split {
            direction: SplitDirection::Column,
            ratio_milli: 999,
            first: Box::new(LayoutNode::Split {
                direction: SplitDirection::Row,
                ratio_milli: 10,
                first: Box::new(LayoutNode::Leaf {
                    pane_id: "p1".into(),
                }),
                second: Box::new(LayoutNode::Leaf {
                    pane_id: "dead".into(),
                }),
            }),
            second: Box::new(LayoutNode::Leaf {
                pane_id: "p1".into(), // duplicate
            }),
        };

        let reconciled = LayoutNode::reconcile_with_panes(Some(dirty), &["p1".into(), "p2".into()])
            .expect("reconciled tree");
        assert_eq!(
            reconciled,
            LayoutNode::Split {
                direction: SplitDirection::Row,
                ratio_milli: 500,
                first: Box::new(LayoutNode::Leaf {
                    pane_id: "p1".into()
                }),
                second: Box::new(LayoutNode::Leaf {
                    pane_id: "p2".into()
                }),
            }
        );

        // Empty live panes yields None (enables B1 tab_layouts cleanup).
        assert!(LayoutNode::reconcile_with_panes(Some(reconciled), &[]).is_none());
    }

    #[test]
    fn update_ratio_at_path_clamps_to_safe_bounds() {
        let mut root = LayoutNode::Leaf {
            pane_id: "p1".into(),
        };
        root.split_leaf("p1", "p2".into(), SplitDirection::Row);
        assert!(root.update_ratio_at_path(&[], 50));
        match &root {
            LayoutNode::Split { ratio_milli, .. } => assert_eq!(*ratio_milli, 150),
            _ => panic!("expected split"),
        }
        assert!(root.update_ratio_at_path(&[], 950));
        match &root {
            LayoutNode::Split { ratio_milli, .. } => assert_eq!(*ratio_milli, 850),
            _ => panic!("expected split"),
        }
    }

    #[test]
    fn neighbor_pane_navigates_nested_geometric_layout() {
        // Layout:
        // +------+------+
        // |      |  p2  |
        // |  p1  +------+
        // |      |  p3  |
        // +------+------+
        let mut root = LayoutNode::Leaf {
            pane_id: "p1".into(),
        };
        assert!(root.split_leaf("p1", "p2".into(), SplitDirection::Row));
        assert!(root.split_leaf("p2", "p3".into(), SplitDirection::Column));

        assert_eq!(
            root.neighbor_pane("p1", PaneNavDirection::Right).as_deref(),
            Some("p2")
        );
        assert_eq!(root.neighbor_pane("p1", PaneNavDirection::Left), None);
        assert_eq!(root.neighbor_pane("p1", PaneNavDirection::Up), None);
        assert_eq!(root.neighbor_pane("p1", PaneNavDirection::Down), None);

        assert_eq!(
            root.neighbor_pane("p2", PaneNavDirection::Down).as_deref(),
            Some("p3")
        );
        assert_eq!(
            root.neighbor_pane("p2", PaneNavDirection::Left).as_deref(),
            Some("p1")
        );
        assert_eq!(
            root.neighbor_pane("p3", PaneNavDirection::Up).as_deref(),
            Some("p2")
        );
        assert_eq!(
            root.neighbor_pane("p3", PaneNavDirection::Left).as_deref(),
            Some("p1")
        );
        assert_eq!(root.neighbor_pane("p3", PaneNavDirection::Right), None);
        assert_eq!(root.neighbor_pane("p3", PaneNavDirection::Down), None);
    }
}
