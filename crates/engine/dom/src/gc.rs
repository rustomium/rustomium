//! The garbage-collection seam (decision D-05).
//!
//! D-05 makes DOM nodes GC objects in the `oxide-js` heap, so that JS
//! wrappers and the DOM share one lifetime model. That collector is being
//! built separately, so this crate does not depend on `oxide-js-gc` yet.
//! Instead the DOM is shaped so that the integration is mechanical:
//!
//! - **Identity.** Nodes live in an arena ([`Dom`]) and are referred to by
//!   generational [`NodeId`]s, never by `Rc`/pointers. A GC handle can wrap
//!   a `NodeId` (or the arena can later be backed by GC cells) without
//!   changing any DOM algorithm, and stale ids are detected rather than
//!   aliased.
//! - **Wrappers.** Each node has an optional [`Reflector`] slot where the
//!   bindings store the handle of the node's JS wrapper object
//!   ([`Dom::set_reflector`]).
//! - **Tracing.** [`Dom::trace_node`] reports every strong edge out of a
//!   node (parent, children, node document, template contents, fragment
//!   host, template contents owner document, Attr nodes and their owner
//!   element) to a [`Tracer`]. The JS GC's
//!   marking phase will call it for each reachable node, and JS wrappers
//!   will trace their node's id.
//! - **Reclamation.** Removing a node from the tree never frees it; only a
//!   collection does. Until the JS heap drives this, [`Dom::collect_garbage`]
//!   is a self-contained mark-and-sweep over the arena from explicit roots
//!   (plus every node that has a reflector), using exactly the edges above.

#[cfg(doc)]
use crate::node::Reflector;
use crate::node::{Dom, NodeData, NodeId};

/// Receives the strong edges reported by [`Dom::trace_node`].
pub trait Tracer {
    /// Marks `node` as reachable.
    fn trace(&mut self, node: NodeId);
}

impl<F: FnMut(NodeId)> Tracer for F {
    fn trace(&mut self, node: NodeId) {
        self(node);
    }
}

impl Dom {
    /// Reports every node directly kept alive by `id`.
    pub fn trace_node<T: Tracer + ?Sized>(&self, id: NodeId, tracer: &mut T) {
        let node = self.node(id);
        if let Some(parent) = node.parent {
            tracer.trace(parent);
        }
        let mut child = node.first_child;
        while let Some(c) = child {
            tracer.trace(c);
            child = self.next_sibling(c);
        }
        if node.node_document != id {
            tracer.trace(node.node_document);
        }
        match &node.data {
            NodeData::Element(e) => {
                if let Some(contents) = e.template_contents {
                    tracer.trace(contents);
                }
                for &a in &e.attr_nodes {
                    tracer.trace(a);
                }
                if let Some(root) = self.shadow_root(id) {
                    tracer.trace(root);
                }
            }
            NodeData::Attr(a) => {
                if let Some(owner) = a.owner {
                    tracer.trace(owner);
                }
            }
            NodeData::DocumentFragment { host: Some(host) } => tracer.trace(*host),
            NodeData::Document(d) => {
                if let Some(owner) = d.template_owner {
                    tracer.trace(owner);
                }
            }
            _ => {}
        }
    }

    /// Frees every node for which `keep` returns false. The caller (a GC
    /// that marked nodes with [`Dom::trace_node`]) guarantees that no kept
    /// node has an edge to a freed one. Returns the number of nodes freed.
    pub fn sweep(&mut self, keep: impl Fn(NodeId) -> bool) -> usize {
        let dead: Vec<NodeId> = self.all_nodes().filter(|&n| !keep(n)).collect();
        for &n in &dead {
            self.free_node(n);
        }
        dead.len()
    }

    /// Frees every node not reachable from `roots` or from a node with a
    /// reflector. Returns the number of nodes freed.
    pub fn collect_garbage(&mut self, roots: impl IntoIterator<Item = NodeId>) -> usize {
        let mut marked: std::collections::HashSet<NodeId> = std::collections::HashSet::new();
        let mut work: Vec<NodeId> = roots.into_iter().filter(|&r| self.contains(r)).collect();
        work.extend(self.all_nodes().filter(|&n| self.reflector(n).is_some()));
        while let Some(n) = work.pop() {
            if !marked.insert(n) {
                continue;
            }
            self.trace_node(n, &mut |m: NodeId| {
                if !marked.contains(&m) && self.contains(m) {
                    work.push(m);
                }
            });
        }
        let dead: Vec<NodeId> = self.all_nodes().filter(|n| !marked.contains(n)).collect();
        for &n in &dead {
            self.free_node(n);
        }
        dead.len()
    }
}
