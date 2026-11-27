//! The browser's copy of one frame's content tree.
//!
//! Updates come from a renderer, which must be treated as compromised.
//! [`Mirror::apply`] keeps the tree consistent whatever it receives: a
//! child id that does not exist or that was already reached is dropped
//! from its parent's list, nodes no longer reachable from the root are
//! deleted, and a focus id outside the tree becomes the root. The result
//! names the nodes the platform layer must (re)send, so the AccessKit tree
//! built from it is always valid (AccessKit's consumer panics otherwise).

use std::collections::{HashMap, HashSet};

use crate::protocol::{AxAnnouncement, AxNode, AxRole, AxTreeUpdate};

/// Most nodes kept for one frame.
pub const MAX_MIRROR_NODES: usize = 300_000;

/// What an update changed.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Applied {
    /// Nodes to (re)send: new, changed or repaired, all reachable.
    pub changed: Vec<u64>,
    /// The root changed (or this was the first update): the platform
    /// layer must send tree information again.
    pub root_changed: bool,
    /// Live region announcements.
    pub announcements: Vec<AxAnnouncement>,
}

/// Why an update was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorError {
    /// The tree would exceed [`MAX_MIRROR_NODES`].
    TooLarge,
}

/// A validated content tree.
#[derive(Debug, Default, Clone)]
pub struct Mirror {
    nodes: HashMap<u64, AxNode>,
    root: u64,
    focus: u64,
}

impl Mirror {
    /// An empty mirror.
    pub fn new() -> Mirror {
        Mirror::default()
    }

    /// Whether the mirror has a tree.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Number of nodes.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// The root id (0 while empty).
    pub fn root(&self) -> u64 {
        self.root
    }

    /// The focused node (the root when nothing inside has focus).
    pub fn focus(&self) -> u64 {
        self.focus
    }

    /// A node.
    pub fn node(&self, id: u64) -> Option<&AxNode> {
        self.nodes.get(&id)
    }

    /// Every node, root first then in tree order.
    pub fn all(&self) -> Vec<u64> {
        let mut out = Vec::with_capacity(self.nodes.len());
        let mut stack = vec![self.root];
        while let Some(id) = stack.pop() {
            let Some(n) = self.nodes.get(&id) else {
                continue;
            };
            out.push(id);
            stack.extend(n.children.iter().rev().copied());
        }
        out
    }

    /// Drops everything.
    pub fn clear(&mut self) {
        self.nodes.clear();
        self.root = 0;
        self.focus = 0;
    }

    /// Applies an update (already checked with
    /// [`rustomium_ipc::Validate`]).
    pub fn apply(&mut self, update: AxTreeUpdate) -> Result<Applied, MirrorError> {
        let mut applied = Applied {
            announcements: update.announcements,
            ..Applied::default()
        };
        let mut touched: HashSet<u64> = HashSet::new();
        if update.reset {
            if update.nodes.len() > MAX_MIRROR_NODES {
                return Err(MirrorError::TooLarge);
            }
            self.nodes.clear();
            applied.root_changed = true;
        } else {
            let new = update
                .nodes
                .iter()
                .filter(|n| !self.nodes.contains_key(&n.id))
                .count();
            if self.nodes.len() + new > MAX_MIRROR_NODES {
                return Err(MirrorError::TooLarge);
            }
        }
        if update.root != self.root {
            applied.root_changed = true;
        }
        self.root = update.root;
        for n in update.nodes {
            touched.insert(n.id);
            self.nodes.insert(n.id, n);
        }
        if !self.nodes.contains_key(&self.root) {
            // A root that does not exist: an empty document node.
            self.nodes
                .insert(self.root, AxNode::new(self.root, AxRole::RootWebArea));
            touched.insert(self.root);
        }
        // Repair: one parent per node, no dangling children, no cycles.
        let mut visited: HashSet<u64> = HashSet::with_capacity(self.nodes.len());
        let mut order = Vec::with_capacity(self.nodes.len());
        let mut stack = vec![self.root];
        visited.insert(self.root);
        while let Some(id) = stack.pop() {
            order.push(id);
            let Some(node) = self.nodes.get(&id) else {
                continue;
            };
            let mut keep = Vec::with_capacity(node.children.len());
            let mut repaired = false;
            for &c in &node.children {
                if c != id && self.nodes.contains_key(&c) && visited.insert(c) {
                    keep.push(c);
                } else {
                    repaired = true;
                }
            }
            if repaired {
                touched.insert(id);
            }
            for &c in keep.iter().rev() {
                stack.push(c);
            }
            if repaired && let Some(node) = self.nodes.get_mut(&id) {
                node.children = keep;
            }
        }
        if visited.len() != self.nodes.len() {
            self.nodes.retain(|id, _| visited.contains(id));
        }
        self.focus = update
            .focus
            .filter(|f| visited.contains(f))
            .unwrap_or(self.root);
        applied.changed = if applied.root_changed {
            order
        } else {
            order
                .into_iter()
                .filter(|id| touched.contains(id))
                .collect()
        };
        Ok(applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: u64, children: &[u64]) -> AxNode {
        AxNode {
            children: children.to_vec(),
            ..AxNode::new(id, AxRole::Generic)
        }
    }

    fn reset(nodes: Vec<AxNode>) -> AxTreeUpdate {
        AxTreeUpdate {
            reset: true,
            root: 1,
            nodes,
            ..AxTreeUpdate::default()
        }
    }

    #[test]
    fn dangling_duplicate_and_cyclic_children_are_dropped() {
        let mut m = Mirror::new();
        let a = m
            .apply(reset(vec![
                node(1, &[2, 3, 99, 2]),
                node(2, &[1, 3]),
                node(3, &[3]),
                node(4, &[]),
            ]))
            .unwrap();
        assert!(a.root_changed);
        assert_eq!(m.node(1).unwrap().children, vec![2, 3]);
        assert!(
            m.node(2).unwrap().children.is_empty(),
            "cycle and duplicate"
        );
        assert!(m.node(3).unwrap().children.is_empty(), "self loop");
        assert!(m.node(4).is_none(), "unreachable");
        assert_eq!(m.len(), 3);
        assert_eq!(a.changed, vec![1, 2, 3]);
    }

    #[test]
    fn incremental_updates_send_only_touched_nodes() {
        let mut m = Mirror::new();
        m.apply(reset(vec![node(1, &[2, 3]), node(2, &[]), node(3, &[])]))
            .unwrap();
        let a = m
            .apply(AxTreeUpdate {
                root: 1,
                nodes: vec![node(1, &[3, 5]), node(5, &[])],
                focus: Some(5),
                ..AxTreeUpdate::default()
            })
            .unwrap();
        assert!(!a.root_changed);
        assert_eq!(a.changed, vec![1, 5]);
        assert!(m.node(2).is_none(), "removed with its parent's list");
        assert_eq!(m.focus(), 5);
        // A node moved under a parent that was not re-sent: the old
        // parent keeps it (first in tree order), the new one is repaired.
        let a = m
            .apply(AxTreeUpdate {
                root: 1,
                nodes: vec![node(5, &[3])],
                focus: Some(42),
                ..AxTreeUpdate::default()
            })
            .unwrap();
        assert_eq!(m.node(5).unwrap().children, Vec::<u64>::new());
        assert!(a.changed.contains(&5));
        assert_eq!(m.focus(), 1, "unknown focus is the root");
    }

    #[test]
    fn missing_root_and_size_limit() {
        let mut m = Mirror::new();
        let a = m.apply(reset(vec![node(2, &[])])).unwrap();
        assert_eq!(m.len(), 1);
        assert_eq!(a.changed, vec![1]);
        let big: Vec<AxNode> = (1..=(MAX_MIRROR_NODES as u64 + 1))
            .map(|i| node(i, &[]))
            .collect();
        assert_eq!(m.apply(reset(big)), Err(MirrorError::TooLarge));
    }
}
