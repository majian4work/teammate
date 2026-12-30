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
}

impl Default for TabLayout {
    fn default() -> Self {
        Self {
            root: LayoutNode::Leaf {
                pane_id: String::new(),
            },
            revision: 0,
            updated_at: Utc::now(),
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
}
