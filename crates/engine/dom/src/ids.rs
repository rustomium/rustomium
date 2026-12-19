//! The id index: the elements of the arena by the value of their `id`
//! attribute (local name `id`, no namespace), for `getElementById()` and
//! `#id` queries.
//!
//! The index follows attributes only, not the tree: a lookup keeps the
//! candidates inside the scope asked about (a document, a shadow root, a
//! subtree) and takes the first in tree order. Elements whose data may
//! have changed ([`Dom::node_mut`], new and freed elements) are queued and
//! looked at again by the next lookup; a queue grown past
//! [`MAX_DIRTY`] (many changes and no lookups) is dropped for a rebuild
//! from all live elements at the next lookup.

use std::collections::HashMap;
use std::sync::Mutex;

use crate::node::{Dom, NodeData, NodeId, NodeMap};

/// Queued elements past which the index is rebuilt instead.
const MAX_DIRTY: usize = 65_536;

#[derive(Debug, Default)]
pub(crate) struct IdIndex(Mutex<Inner>);

#[derive(Debug, Default)]
struct Inner {
    /// Elements by id (in no particular order).
    by_id: HashMap<Box<str>, Vec<NodeId>>,
    /// The id each indexed element is filed under.
    of: NodeMap<Box<str>>,
    /// Elements to look at again.
    dirty: Vec<NodeId>,
    /// `by_id` is to be rebuilt from all elements (set at first).
    stale: bool,
    /// Whether the index was ever built (until then, nothing is queued).
    built: bool,
}

impl IdIndex {
    /// Queues `id` (an element whose attributes may have changed, or that
    /// was created or freed).
    pub(crate) fn touch(&mut self, id: NodeId) {
        let inner = self.0.get_mut().unwrap_or_else(|e| e.into_inner());
        if !inner.built || inner.stale {
            return;
        }
        if inner.dirty.len() >= MAX_DIRTY {
            inner.dirty = Vec::new();
            inner.stale = true;
            return;
        }
        inner.dirty.push(id);
    }
}

fn element_id(dom: &Dom, n: NodeId) -> Option<&str> {
    match &dom.try_node(n)?.data {
        NodeData::Element(e) => e.attribute_ns(None, "id").filter(|v| !v.is_empty()),
        _ => None,
    }
}

impl Inner {
    fn file(&mut self, n: NodeId, id: Option<&str>) {
        if self.of.get(&n).map(|b| &**b) == id {
            return;
        }
        if let Some(old) = self.of.remove(&n)
            && let Some(list) = self.by_id.get_mut(&old)
        {
            list.retain(|&m| m != n);
            if list.is_empty() {
                self.by_id.remove(&old);
            }
        }
        if let Some(id) = id {
            self.of.insert(n, id.into());
            self.by_id.entry(id.into()).or_default().push(n);
        }
    }

    fn bring_up_to_date(&mut self, dom: &Dom) {
        if !self.built || self.stale {
            self.by_id.clear();
            self.of.clear();
            self.dirty.clear();
            for n in dom.all_nodes() {
                if let Some(id) = element_id(dom, n) {
                    self.of.insert(n, id.into());
                    self.by_id.entry(id.into()).or_default().push(n);
                }
            }
            self.built = true;
            self.stale = false;
            return;
        }
        for n in std::mem::take(&mut self.dirty) {
            self.file(n, element_id(dom, n));
        }
    }
}

impl Dom {
    /// The elements with id `id` that `keep` accepts, after the index was
    /// brought up to date.
    fn with_id(&self, id: &str, keep: impl Fn(NodeId) -> bool) -> Vec<NodeId> {
        if id.is_empty() {
            return Vec::new();
        }
        let mut inner = self.ids.0.lock().unwrap_or_else(|e| e.into_inner());
        inner.bring_up_to_date(self);
        inner
            .by_id
            .get(id)
            .map(|list| list.iter().copied().filter(|&n| keep(n)).collect())
            .unwrap_or_default()
    }

    /// The first element in tree order below `scope` (not `scope`
    /// itself) whose id is `id`: `getElementById()` with `scope` a
    /// document, shadow root or fragment, `querySelector('#id')` with any
    /// node. Case-sensitive.
    pub fn first_element_with_id(&self, scope: NodeId, id: &str) -> Option<NodeId> {
        let found = self.with_id(id, |n| n != scope && self.is_inclusive_ancestor(scope, n));
        found.into_iter().min_by(|&a, &b| self.tree_order(a, b))
    }

    /// All the elements below `scope` (not `scope` itself) whose id is
    /// `id`, in tree order (`querySelectorAll('#id')`).
    pub fn elements_with_id(&self, scope: NodeId, id: &str) -> Vec<NodeId> {
        let mut found = self.with_id(id, |n| n != scope && self.is_inclusive_ancestor(scope, n));
        found.sort_by(|&a, &b| self.tree_order(a, b));
        found
    }
}
