//! Partial builds: keeping the boxes of unchanged elements between passes.
//!
//! While a tree that is updated in passes is built, every
//! `Builder::element_items` call leaves a [`Memo`]: what it read that is not
//! in the element's own subtree (the parameters and the element's styles)
//! and what it returned. A later pass can then build only the *dirty*
//! elements ([`BoxTree::plan`]) and take the items of the others from their
//! memos, with their boxes (and whole subtrees) as they are.
//!
//! What makes an element dirty:
//!
//! - a logged DOM change ([`Dom::changes_since`]) of the element, of its
//!   child list or of its text;
//! - other computed values than the ones its memo holds (compared by
//!   pointer for every memo, so changes that reached the styles without a
//!   layout pass count too);
//! - other sizes of its replaced box from the [`IntrinsicSizes`] hook
//!   (images, canvases, videos, form controls: engine state that neither
//!   the DOM log nor the styles show);
//! - the embedder's word (`LayoutCache::rebuild_elements`: frame elements
//!   that show another document or none);
//! - a dirty descendant in the flat tree or in the DOM;
//! - being built by flattening (below the depth limit the builder reads
//!   elements that have no memo).
//!
//! What an element's boxes depend on outside its subtree is checked when
//! its memo is about to be used (`Memo::reusable`): the depth, the text
//! decorations of its ancestors, the list counter its preceding siblings
//! left, and whether an ancestor's list marker is looking for a block
//! container. A changed counter or decoration therefore rebuilds exactly
//! the elements it reaches. Slot assignment is not local to a slot: a
//! change of a shadow host, of its light children or of the child lists of
//! its shadow tree rebuilds everything below the host, and the slots of a
//! subtree moved out of a shadow tree are dirty.
//!
//! Everything else is a full build: no previous tree or one built without
//! memos, another document or root element, a DOM change log that does not reach back (the top layer
//! and other unlogged changes reset it) or that is long for the tree
//! ([`crate::change_log_too_long`]), a non-empty top layer, and
//! whatever the embedder reports with `LayoutCache::rebuild_box_tree`
//! (the viewport, other engine state).

use std::sync::Arc;

use rustomium_dom::{Dom, DomChange, NodeData, NodeId, NodeMap, NodeSet};
use rustomium_style::computed::{ComputedValues, ElementStyles, StyleLookup};

use super::counters::CounterValues;
use super::{
    BoxId, BoxKind, BoxTree, IntrinsicSizes, Item, Items, ListStep, Slot, TextDecoration,
    describe_node, replaced_of, root_element_of,
};

/// No forwarding (see [`Slot::forward`]).
pub(super) const NO_BOX: u32 = u32::MAX;

/// A list counter's state (next ordinal, step).
pub(super) type Counter = (Option<i64>, i64);

/// One `element_items` call: what it read outside the element's subtree,
/// and what it returned.
#[derive(Debug, Clone)]
pub(super) struct Memo {
    /// The element's styles (`None`: not styled).
    styles: Option<ElementStyles>,
    depth: usize,
    /// The decorations of the parent.
    decor: Arc<[TextDecoration]>,
    /// Markers of an ancestor list item were offered.
    offered: bool,
    /// The parent's list counter on entry, and how the call counted, if
    /// the element is a list item (other elements leave the counter alone).
    counter_in: Counter,
    list_step: Option<ListStep>,
    /// The items, each with the pass that created its box: a slot that
    /// was released and used again holds a box of a later pass.
    items: Vec<(Item, u32)>,
    /// Never reused, and dirty in every pass (see the module docs).
    volatile: bool,
}

fn same_values(a: &Option<Arc<ComputedValues>>, b: &Option<Arc<ComputedValues>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}

/// Whether the builder reads the same values from both. (`::backdrop` is
/// read for the elements of the top layer, and there are no memos then.)
fn same_styles(a: Option<&ElementStyles>, b: Option<&ElementStyles>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            Arc::ptr_eq(&a.primary, &b.primary)
                && same_values(&a.before, &b.before)
                && same_values(&a.after, &b.after)
                && same_values(&a.marker, &b.marker)
        }
        _ => false,
    }
}

impl Memo {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        styles: Option<&ElementStyles>,
        depth: usize,
        decor: &Arc<[TextDecoration]>,
        offered: bool,
        counter_in: Counter,
        list_step: Option<ListStep>,
        items: &Items,
        volatile: bool,
        slots: &[Slot],
    ) -> Memo {
        Memo {
            styles: styles.cloned(),
            depth,
            decor: decor.clone(),
            offered,
            counter_in,
            list_step,
            items: items
                .as_slice()
                .iter()
                .map(|i| (*i, slots[i.id().index()].born))
                .collect(),
            volatile,
        }
    }

    /// Whether a call with these parameters and styles returns the memo's
    /// items (given that the element's subtree is unchanged), and their
    /// boxes are still there.
    pub(super) fn reusable(
        &self,
        depth: usize,
        decor: &Arc<[TextDecoration]>,
        counter_in: Counter,
        styles: Option<&ElementStyles>,
        slots: &[Slot],
    ) -> bool {
        !self.volatile
            && !self.offered
            && self.depth == depth
            // Only a marker showing a counted ordinal depends on the
            // preceding list items.
            && (self.list_step.is_none_or(|s| !s.numbered) || self.counter_in == counter_in)
            && (Arc::ptr_eq(&self.decor, decor) || self.decor == *decor)
            && same_styles(self.styles.as_ref(), styles)
            && self.items.iter().all(|(i, born)| {
                slots
                    .get(i.id().index())
                    .is_some_and(|s| s.live && s.born == *born)
            })
    }

    /// Whether box `id`, created by pass `born`, is one of the items.
    pub(super) fn holds(&self, id: BoxId, born: u32) -> bool {
        self.items.iter().any(|(i, b)| i.id() == id && *b == born)
    }

    pub(super) fn list_step(&self) -> Option<ListStep> {
        self.list_step
    }

    pub(super) fn items(&self) -> Items {
        match self.items.as_slice() {
            [] => Items::None,
            [(one, _)] => Items::One(*one),
            many => Items::Many(many.iter().map(|(i, _)| *i).collect()),
        }
    }
}

/// The elements a partial build builds anew.
#[derive(Debug, Default)]
pub(crate) struct Dirty {
    /// The changed elements and their ancestors, in the flat tree and in
    /// the DOM (other kinds of nodes on the way are harmless).
    nodes: NodeSet,
    /// Shadow hosts below which no memo is used.
    hosts: NodeSet,
    /// The root element itself changed (the overflow of `<body>` depends
    /// on its styles).
    root: bool,
    /// The elements whose memos are dirty by themselves (styles, replaced
    /// sizes, volatile), for [`BoxTree::note_styles`].
    memo_dirty: Vec<NodeId>,
    /// The document's counters, when they were computed again.
    counters: Option<Arc<CounterValues>>,
}

impl Dirty {
    /// The new counter values, if the changes may have changed any.
    pub(super) fn counters(&self) -> Option<&Arc<CounterValues>> {
        self.counters.as_ref()
    }

    pub(super) fn contains(&self, node: NodeId) -> bool {
        self.nodes.contains(&node)
    }

    pub(super) fn is_forced_host(&self, node: NodeId) -> bool {
        !self.hosts.is_empty() && self.hosts.contains(&node)
    }

    pub(super) fn root_changed(&self) -> bool {
        self.root
    }

    /// Marks `node` and its ancestors.
    fn mark(&mut self, dom: &Dom, node: NodeId, shadows: bool) {
        let mut work = vec![node];
        while let Some(mut n) = work.pop() {
            loop {
                if !self.nodes.insert(n) {
                    break;
                }
                match dom.parent(n) {
                    Some(p) => {
                        // A slotted child of a shadow host: its parent in
                        // the flat tree is its slot.
                        if shadows
                            && dom.shadow_root(p).is_some()
                            && let Some(slot) = dom.assigned_slot(n)
                        {
                            work.push(slot);
                        }
                        n = p;
                    }
                    // A shadow root: its host.
                    None => match shadows.then(|| dom.shadow_host(n)).flatten() {
                        Some(host) => n = host,
                        None => break,
                    },
                }
            }
        }
    }

    /// A change of `node` itself (`child_list`: of its children).
    fn touch(
        &mut self,
        dom: &Dom,
        node: NodeId,
        child_list: bool,
        shadows: bool,
        root: Option<NodeId>,
    ) {
        // The element whose `element_items` call reads the change.
        let target = match dom.data(node) {
            NodeData::Element(_) => node,
            // Text boxes are made by the parent's call.
            NodeData::Text(_) => match dom.parent(node) {
                Some(p) => p,
                None => return,
            },
            NodeData::DocumentFragment { .. } => {
                // A shadow root: its children are its host's in the flat tree.
                match shadows.then(|| dom.shadow_host(node)).flatten() {
                    Some(host) => {
                        self.hosts.insert(host);
                        host
                    }
                    None => return,
                }
            }
            // Comments make no boxes; the document's element is compared
            // by `BoxTree::plan`.
            _ => return,
        };
        if Some(target) == root {
            self.root = true;
        }
        if shadows {
            // Slot assignment: the host's light children, their `slot`
            // attributes and text, manual assignment (logged on the host).
            if dom.shadow_root(target).is_some() {
                self.hosts.insert(target);
            }
            if let Some(p) = dom.parent(node)
                && dom.shadow_root(p).is_some()
            {
                self.hosts.insert(p);
                self.mark(dom, p, shadows);
            }
            // ... and the slots of the shadow tree: they come and go with
            // child-list changes, and are renamed.
            if (child_list || dom.is_html_element(target, "slot"))
                && let Some(r) = dom.containing_shadow_root(target)
                && let Some(host) = dom.shadow_host(r)
            {
                self.hosts.insert(host);
                self.mark(dom, host, shadows);
            }
        }
        self.mark(dom, target, shadows);
    }
}

/// How [`BoxTree::plan`] went: memos, memos looked at, and the check of
/// the styles' journal against a scan (see its `verify`).
#[derive(Debug, Default)]
pub(crate) struct PlanInfo {
    pub(crate) memos: usize,
    pub(crate) looked_at: usize,
    /// Replaced boxes whose natural size was asked of the hook again.
    pub(crate) replaced_queried: usize,
    /// Logged DOM changes since the previous pass the plan looked at.
    pub(crate) changes: usize,
    pub(crate) check: Option<String>,
}

/// What a pass builds.
#[derive(Debug)]
pub(crate) enum Plan {
    /// Everything, without memos (the reason, for traces).
    Full(&'static str),
    /// The dirty elements, and the others where their memo cannot be used.
    Partial(Dirty),
    /// Nothing: the boxes are what they were.
    Unchanged,
}

impl BoxTree {
    /// What the next pass has to build for `document` (see the module docs).
    /// With `verify`, the memos looked at through the styles' journal are
    /// checked against a scan of every memo (the error describes a
    /// difference).
    pub(crate) fn plan(
        &self,
        dom: &Dom,
        document: NodeId,
        styles: &dyn StyleLookup,
        intrinsic: Option<&dyn IntrinsicSizes>,
        verify: bool,
    ) -> (Plan, PlanInfo) {
        let mut info = PlanInfo::default();
        let plan = self.plan_checked(dom, document, styles, intrinsic, verify, &mut info);
        (plan, info)
    }

    fn plan_checked(
        &self,
        dom: &Dom,
        document: NodeId,
        styles: &dyn StyleLookup,
        intrinsic: Option<&dyn IntrinsicSizes>,
        verify: bool,
        info: &mut PlanInfo,
    ) -> Plan {
        if self.pass == 0 {
            return Plan::Full("no previous tree");
        }
        if self.rebuild {
            return Plan::Full("requested");
        }
        if !self.has_memos {
            return Plan::Full("no memos");
        }
        let root = root_element_of(dom, document);
        if self.document != Some(document) || self.root_element != root {
            return Plan::Full("another document");
        }
        if self.top_layer || !dom.top_layer().is_empty() {
            return Plan::Full("top layer");
        }
        // Memos of elements that went away (without boxes: the memos of
        // released boxes are found by their stamps) are only dropped here.
        if self.memo.len() > 2 * self.memo_floor + 1024 {
            return Plan::Full("memo garbage");
        }
        let Some(changes) = dom.changes_since(self.dom_version) else {
            return Plan::Full("change log");
        };
        info.changes = changes.len();
        info.memos = self.memo.len();
        if crate::change_log_too_long(changes.len(), self.memo.len()) {
            return Plan::Full("long change log");
        }
        let shadows = dom.has_shadow_roots();
        let mut dirty = Dirty::default();
        for &(_, change) in changes {
            // A subtree moved out of a shadow tree: its slots now show
            // their children, or other assigned nodes (their memos and
            // those of the elements between them and the subtree's root,
            // which is dirty, do not know).
            if shadows
                && let DomChange::Removed {
                    node: moved,
                    parent,
                    ..
                } = change
                && dom.contains(moved)
                && dom.is_connected(moved)
                && (!dom.contains(parent) || dom.in_shadow_tree(parent))
            {
                for d in dom.descendants(moved) {
                    if dom.is_html_element(d, "slot") {
                        dirty.touch(dom, d, false, shadows, root);
                    }
                }
            }
            let (node, child_list) = match change {
                DomChange::Data(n) => (n, false),
                DomChange::Children(p) => (p, true),
                DomChange::Inserted(n) => (n, true),
                DomChange::Removed { parent, .. } => (parent, true),
            };
            if !dom.contains(node) {
                continue;
            }
            dirty.touch(dom, node, child_list, shadows, root);
            if let DomChange::Inserted(n) = change
                && let Some(p) = dom.parent(n)
            {
                dirty.touch(dom, p, true, shadows, root);
            }
        }
        for &node in &self.requested {
            if dom.contains(node) {
                dirty.touch(dom, node, false, shadows, root);
            }
        }
        let queried = std::cell::Cell::new(0);
        let memo_dirty = |node: NodeId, memo: &Memo| {
            memo.volatile
                || !same_styles(memo.styles.as_ref(), styles.element_styles(node))
                || self.replaced_changed(dom, node, memo, intrinsic, &queried)
        };
        // The memos whose styles may have changed: from the styles'
        // journal when it reaches back to the styles of the last pass,
        // with the ones that are dirty by other means; else all of them.
        // (Replaced boxes are watched for the hook's sizes: not while it
        // says they are the sizes of the last pass.)
        let same_sizes = intrinsic
            .and_then(IntrinsicSizes::epoch)
            .is_some_and(|e| self.intrinsic_epoch == Some(e));
        let same_naturals = intrinsic
            .and_then(IntrinsicSizes::epoch_without_widgets)
            .is_some_and(|e| self.natural_epoch == Some(e));
        let watch = if same_sizes || same_naturals {
            &self.watch_widgets
        } else {
            &self.watch
        };
        let touched =
            self.styles_epoch
                .and_then(|e| styles.touched_since(e))
                .map(|mut t| {
                    t.extend(
                        watch.iter().copied().filter(|n| {
                            !same_sizes || self.memo.get(n).is_some_and(|m| m.volatile)
                        }),
                    );
                    t.extend(self.stale.iter().copied());
                    t
                });
        let scan = || {
            let mut out: Vec<NodeId> = self
                .memo
                .iter()
                .filter(|&(&node, memo)| dom.contains(node) && memo_dirty(node, memo))
                .map(|(&node, _)| node)
                .collect();
            out.sort_unstable_by_key(|n| (n.index(), n.generation()));
            out
        };
        let found = match &touched {
            Some(t) => {
                let mut seen = NodeSet::default();
                let mut out: Vec<NodeId> = t
                    .iter()
                    .copied()
                    .filter(|&n| seen.insert(n))
                    .filter(|&n| {
                        dom.contains(n) && self.memo.get(&n).is_some_and(|m| memo_dirty(n, m))
                    })
                    .collect();
                out.sort_unstable_by_key(|n| (n.index(), n.generation()));
                if verify {
                    let all = scan();
                    if all != out {
                        let missed: Vec<String> = all
                            .iter()
                            .filter(|n| !out.contains(n))
                            .take(4)
                            .map(|&n| describe_node(dom, Some(n), None))
                            .collect();
                        info.check = Some(format!(
                            "memos found dirty through the styles' journal: {}, by a scan: {} (missed: {})",
                            out.len(),
                            all.len(),
                            missed.join(", ")
                        ));
                    }
                }
                out
            }
            None => scan(),
        };
        info.memos = self.memo.len();
        info.looked_at = touched.as_ref().map_or(self.memo.len(), Vec::len);
        info.replaced_queried = queried.get();
        for &node in &found {
            dirty.touch(dom, node, false, shadows, root);
        }
        match &self.counters {
            // Counters starting to be used: they number the list items
            // from now on.
            None => {
                let counters_in = |n: NodeId| {
                    dom.descendants(n).any(|d| {
                        styles
                            .element_styles(d)
                            .is_some_and(|es| super::counters::uses_counters(dom, d, es))
                    })
                };
                if found.iter().any(|&n| {
                    styles
                        .element_styles(n)
                        .is_some_and(|es| super::counters::uses_counters(dom, n, es))
                }) || changes.iter().any(|&(_, change)| match change {
                    DomChange::Inserted(n) => dom.contains(n) && counters_in(n),
                    _ => false,
                }) {
                    return Plan::Full("counters");
                }
            }
            // A counter's value depends on everything before the element
            // that reads it: when a change may have changed one, all are
            // computed again, and the elements that show another value are
            // dirty.
            Some(old) => {
                let was = |n: NodeId| self.memo.get(&n).and_then(|m| m.styles.as_ref());
                if found
                    .iter()
                    .any(|&n| super::counters::styles_differ(was(n), styles.element_styles(n)))
                    || super::counters::changes_matter(dom, styles, was, changes)
                {
                    let Some(new) = super::counters::compute(dom, root, styles) else {
                        // No longer used: the builder numbers the items.
                        return Plan::Full("counters");
                    };
                    let shows_ordinal = |n: NodeId| {
                        self.memo
                            .get(&n)
                            .and_then(|m| m.list_step)
                            .is_none_or(|s| s.numbered)
                    };
                    if new != **old {
                        for node in new.differences(old, shows_ordinal) {
                            if dom.contains(node) {
                                dirty.touch(dom, node, false, shadows, root);
                            }
                        }
                        // (The new values are kept by a build, also when
                        // no box shows one that changed.)
                        if let Some(r) = root {
                            dirty.nodes.insert(r);
                        }
                        dirty.counters = Some(Arc::new(new));
                    }
                }
            }
        }
        dirty.memo_dirty = found;
        if dirty.nodes.is_empty() {
            Plan::Unchanged
        } else {
            Plan::Partial(dirty)
        }
    }

    /// After a pass with the plan `dirty` (styles `styles`): remembers the
    /// identity of the styles, and the memos found dirty that were not
    /// built again (later plans look at them however the styles change).
    pub(crate) fn note_styles(
        &mut self,
        styles: &dyn StyleLookup,
        dirty: Option<&Dirty>,
        full: bool,
    ) {
        self.styles_epoch = styles.styles_epoch();
        let mut stale = std::mem::take(&mut self.stale);
        if full {
            stale.clear();
        }
        if let Some(d) = dirty {
            stale.extend(d.memo_dirty.iter().copied());
        }
        stale.retain(|&n| {
            self.memo.get(&n).is_some_and(|m| {
                m.volatile || !same_styles(m.styles.as_ref(), styles.element_styles(n))
            })
        });
        self.stale = stale;
    }

    /// Whether every plan looks at the memo of `node` (volatile, or a
    /// replaced box: its sizes come from the embedder), and whether also
    /// the plans of passes where only widgets' sizes changed do.
    fn watched(&self, node: NodeId) -> (bool, bool) {
        let Some(m) = self.memo.get(&node) else {
            return (false, false);
        };
        if m.volatile {
            return (true, true);
        }
        let [(item, born)] = m.items.as_slice() else {
            return (false, false);
        };
        let i = item.id().index();
        if self.slots.get(i).is_none_or(|s| !s.live || s.born != *born) {
            return (false, false);
        }
        // (The only box of a `display: contents` element may be its
        // child's: the child is watched.)
        match &self.boxes[i].kind {
            BoxKind::Replaced(r) if self.boxes[i].node == Some(node) => {
                (true, r.kind == super::ReplacedKind::Widget)
            }
            _ => (false, false),
        }
    }

    /// Whether the replaced box of `node` would be built with other sizes.
    fn replaced_changed(
        &self,
        dom: &Dom,
        node: NodeId,
        memo: &Memo,
        intrinsic: Option<&dyn IntrinsicSizes>,
        queried: &std::cell::Cell<usize>,
    ) -> bool {
        let [(item, born)] = memo.items.as_slice() else {
            return false;
        };
        let id = item.id();
        let Some(slot) = self.slots.get(id.index()) else {
            return false;
        };
        if !slot.live || slot.born != *born {
            return false;
        }
        let b = &self.boxes[id.index()];
        match &b.kind {
            // (The only box of a `display: contents` element may be its
            // child's.)
            BoxKind::Replaced(old) if b.node == Some(node) => {
                queried.set(queried.get() + 1);
                replaced_of(dom, intrinsic, node) != Some(*old)
            }
            _ => false,
        }
    }

    /// The memo of `node`, if a pass with `dirty` may use it.
    pub(super) fn memo(&self, node: NodeId) -> Option<&Memo> {
        self.memo.get(&node)
    }

    pub(super) fn record(&mut self, node: NodeId, memo: Memo) {
        self.memo.insert(node, memo);
        self.recorded.push(node);
    }

    /// Box `id`, kept from an earlier pass, is used by this pass as it is
    /// (the root of an item taken from a memo).
    pub(super) fn splice(&mut self, id: BoxId) {
        self.slots[id.index()].spliced = self.pass;
        self.spliced.push(id);
    }

    /// Whether box `id` was taken from a memo in this pass.
    pub(crate) fn is_spliced(&self, id: BoxId) -> bool {
        self.slots
            .get(id.index())
            .is_some_and(|s| s.live && s.spliced == self.pass)
    }

    /// Box `id` is in the tree of this pass.
    pub(crate) fn mark_seen(&mut self, id: BoxId) {
        self.slots[id.index()].seen = self.pass;
    }

    /// Releases new box `id`: kept box `by` takes its place.
    pub(crate) fn release_replaced(&mut self, id: BoxId, by: BoxId) {
        self.release(id);
        self.slots[id.index()].forward = by.0;
    }

    /// Forgets the memos (before a full build).
    pub(super) fn clear_memos(&mut self) {
        self.memo.clear();
        self.watch.clear();
        self.watch_widgets.clear();
        self.stale.clear();
    }

    /// Ends a pass, after the new root was matched against the previous
    /// one: releases the boxes that are in the arena but not in the tree,
    /// brings the memos of this pass up to date (where a kept box took a
    /// new one's place), and remembers what the tree was built from.
    pub(crate) fn finish_pass(&mut self, dom: &Dom, document: NodeId, full: bool) {
        self.release_orphans();
        let pass = self.pass;
        for node in std::mem::take(&mut self.recorded) {
            let Some(memo) = self.memo.get_mut(&node) else {
                continue;
            };
            // Items the parent left out (white space alone in a table row,
            // for instance) were released with the orphans: the memo is
            // kept, never usable (`Memo::reusable` finds them gone), so the
            // plan still compares the element's styles with the ones it
            // was built with (other values can give it boxes the parent
            // keeps).
            for (item, born) in &mut memo.items {
                let slot = self.slots[item.id().index()];
                if slot.live {
                    *born = slot.born;
                } else if slot.born == pass && slot.forward != NO_BOX {
                    let by = BoxId(slot.forward);
                    *item = item.with_id(by);
                    *born = self.slots[by.index()].born;
                }
            }
            let (any, widget) = self.watched(node);
            for (set, on) in [(&mut self.watch, any), (&mut self.watch_widgets, widget)] {
                if on {
                    set.insert(node);
                } else {
                    set.remove(&node);
                }
            }
        }
        if full {
            self.memo_floor = self.memo.len();
        }
        self.rebuild = false;
        self.requested.clear();
        self.document = Some(document);
        self.root_element = root_element_of(dom, document);
        self.dom_version = dom.version();
        self.top_layer = !dom.top_layer().is_empty();
    }

    /// Notes the epochs ([`IntrinsicSizes::epoch`]) of the hook the pass was
    /// built with.
    pub(crate) fn set_intrinsic_epochs(&mut self, hook: Option<&dyn IntrinsicSizes>) {
        self.intrinsic_epoch = hook.and_then(IntrinsicSizes::epoch);
        self.natural_epoch = hook.and_then(IntrinsicSizes::epoch_without_widgets);
    }

    /// Asks for `elements` to be built in the next pass.
    pub(crate) fn request_elements(&mut self, elements: impl Iterator<Item = NodeId>) {
        self.requested.extend(elements);
    }

    /// Asks for a full build in the next pass.
    pub(crate) fn request_rebuild(&mut self) {
        self.rebuild = true;
    }

    /// Number of memos and an estimate of their heap bytes (a diagnostic).
    pub(crate) fn memo_size(&self) -> (usize, usize) {
        let table = self.memo.capacity() * (size_of::<(NodeId, Memo)>() + 1);
        let items: usize = self
            .memo
            .values()
            .map(|m| m.items.capacity() * size_of::<(Item, u32)>())
            .sum();
        (self.memo.len(), table + items)
    }

    /// Forgets the memos (memory trims): the next pass is a full build,
    /// which leaves them again.
    pub(crate) fn drop_memos(&mut self) {
        self.memo = Memos::default();
        self.has_memos = false;
        self.memo_floor = 0;
        self.watch = Default::default();
        self.watch_widgets = Default::default();
        self.stale = Default::default();
    }

    /// Number of elements whose items were taken from their memos in the
    /// current pass, and of those that were built.
    pub(crate) fn memo_counts(&self) -> (usize, usize) {
        (self.memo_hits, self.recorded.len())
    }

    /// The first difference between this tree and `other` (kinds, nodes,
    /// pseudo-elements, computed values, text, replaced sizes, decorations,
    /// parts, spans, legends and children, in tree order), described with
    /// the path of boxes leading to it. Verification of partial builds.
    pub(crate) fn first_difference(&self, other: &BoxTree, dom: &Dom) -> Option<String> {
        let (a, b) = match (self.root, other.root) {
            (None, None) => return None,
            (Some(a), Some(b)) => (a, b),
            (a, b) => {
                return Some(format!(
                    "root box: {} / {}",
                    if a.is_some() { "present" } else { "none" },
                    if b.is_some() { "present" } else { "none" }
                ));
            }
        };
        let mut stack = vec![(a, b, 0usize)];
        let mut path: Vec<String> = Vec::new();
        while let Some((a, b, depth)) = stack.pop() {
            let (x, y) = (self.get(a), other.get(b));
            path.truncate(depth);
            path.push(describe_node(dom, x.node, x.pseudo));
            let what = if std::mem::discriminant(&x.kind) != std::mem::discriminant(&y.kind) {
                Some(format!("kind {:?} / {:?}", x.kind, y.kind))
            } else if x.node != y.node || x.pseudo != y.pseudo {
                Some(format!(
                    "box of {} / {}",
                    describe_node(dom, x.node, x.pseudo),
                    describe_node(dom, y.node, y.pseudo)
                ))
            } else if x.kind != y.kind {
                Some(format!("content {:?} / {:?}", x.kind, y.kind))
            } else if !Arc::ptr_eq(&x.style, &y.style) && *x.style != *y.style {
                Some("computed values".to_owned())
            } else if x.decorations != y.decorations {
                Some(format!(
                    "decorations {:?} / {:?}",
                    x.decorations, y.decorations
                ))
            } else if (x.first_part, x.last_part) != (y.first_part, y.last_part) {
                Some("inline parts".to_owned())
            } else if (x.span, x.row_span) != (y.span, y.row_span) {
                Some(format!(
                    "spans {}x{} / {}x{}",
                    x.span, x.row_span, y.span, y.row_span
                ))
            } else if x.rendered_legend != y.rendered_legend {
                Some("rendered legend".to_owned())
            } else if x.children.len() != y.children.len() {
                let list = |t: &BoxTree, ids: &[BoxId]| {
                    ids.iter()
                        .map(|&c| {
                            let c = t.get(c);
                            describe_node(dom, c.node, c.pseudo)
                        })
                        .collect::<Vec<_>>()
                        .join(" ")
                };
                Some(format!(
                    "children [{}] / [{}]",
                    list(self, &x.children),
                    list(other, &y.children)
                ))
            } else {
                None
            };
            if let Some(what) = what {
                return Some(format!("{}: {what}", path.join(" > ")));
            }
            for (&c, &d) in x.children.iter().zip(&y.children).rev() {
                stack.push((c, d, depth + 1));
            }
        }
        None
    }
}

/// The table of memos.
pub(super) type Memos = NodeMap<Memo>;
