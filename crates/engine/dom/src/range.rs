//! Live ranges and the per-document selection.
//!
//! <https://dom.spec.whatwg.org/#ranges>
//!
//! A [`LiveRange`] is a shared handle to a pair of boundary points. The
//! arena keeps a weak list of every live range and updates them in the
//! tree-mutation primitives (insertion and removal of children) and in
//! [`Dom::replace_data`], so ranges follow DOM changes as the spec
//! requires, whoever mutates the tree (scripts, the parser, the editor).
//! Offsets into character data are in UTF-16 code units.
//!
//! The selection of each document (<https://w3c.github.io/selection-api/>)
//! is stored here too ([`SelectionData`]), so that the bindings (the
//! `Selection` interface) and the embedder (mouse selection, painting,
//! copying, editing) share one state.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use crate::node::{Dom, NodeData, NodeId};

/// A boundary point: a node and an offset into it.
///
/// <https://dom.spec.whatwg.org/#concept-range-bp>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BoundaryPoint {
    /// The node.
    pub node: NodeId,
    /// The offset (children for containers, UTF-16 units for character
    /// data).
    pub offset: u32,
}

impl BoundaryPoint {
    /// A boundary point.
    pub fn new(node: NodeId, offset: u32) -> Self {
        Self { node, offset }
    }
}

/// The start and end of a range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RangeBounds {
    /// The start.
    pub start: BoundaryPoint,
    /// The end.
    pub end: BoundaryPoint,
}

impl RangeBounds {
    /// A collapsed range at `p`.
    pub fn collapsed_at(p: BoundaryPoint) -> Self {
        Self { start: p, end: p }
    }

    /// Whether start equals end.
    pub fn is_collapsed(&self) -> bool {
        self.start == self.end
    }
}

/// A live range: shared, updated on DOM mutation while registered with a
/// [`Dom`] (see [`Dom::register_live_range`]).
#[derive(Debug, Clone)]
pub struct LiveRange(Arc<Mutex<RangeBounds>>);

impl LiveRange {
    /// A new (unregistered) range.
    pub fn new(bounds: RangeBounds) -> Self {
        Self(Arc::new(Mutex::new(bounds)))
    }

    /// The current bounds.
    pub fn get(&self) -> RangeBounds {
        match self.0.lock() {
            Ok(g) => *g,
            Err(p) => *p.into_inner(),
        }
    }

    /// Replaces the bounds.
    pub fn set(&self, bounds: RangeBounds) {
        match self.0.lock() {
            Ok(mut g) => *g = bounds,
            Err(p) => *p.into_inner() = bounds,
        }
    }

    /// Whether both handles are the same range.
    pub fn ptr_eq(&self, other: &LiveRange) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    fn update(&self, f: impl FnOnce(&mut RangeBounds)) {
        match self.0.lock() {
            Ok(mut g) => f(&mut g),
            Err(p) => f(&mut p.into_inner()),
        }
    }
}

/// The direction of a selection.
///
/// <https://w3c.github.io/selection-api/#dfn-direction>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SelectionDirection {
    /// No direction (set by `addRange`, `selectAllChildren`, …).
    #[default]
    Directionless,
    /// The focus is at the end.
    Forwards,
    /// The focus is at the start.
    Backwards,
}

/// A document's selection.
#[derive(Debug, Clone, Default)]
pub struct SelectionData {
    /// The selection's range (`None`: empty selection).
    pub range: Option<LiveRange>,
    /// The direction.
    pub direction: SelectionDirection,
    /// Bumped whenever the selection is replaced or changed through the
    /// selection API or the embedder (not by DOM mutations).
    pub version: u64,
}

impl SelectionData {
    /// The anchor point.
    pub fn anchor(&self) -> Option<BoundaryPoint> {
        let r = self.range.as_ref()?.get();
        Some(match self.direction {
            SelectionDirection::Backwards => r.end,
            _ => r.start,
        })
    }

    /// The focus point.
    pub fn focus(&self) -> Option<BoundaryPoint> {
        let r = self.range.as_ref()?.get();
        Some(match self.direction {
            SelectionDirection::Backwards => r.start,
            _ => r.end,
        })
    }
}

/// A range of a custom highlight (CSS Custom Highlight API): a live
/// `Range` (following DOM mutations) or a `StaticRange`.
#[derive(Debug, Clone)]
pub enum HighlightRange {
    /// A `Range`.
    Live(LiveRange),
    /// A `StaticRange`.
    Static(RangeBounds),
}

impl HighlightRange {
    /// The current boundary points.
    pub fn bounds(&self) -> RangeBounds {
        match self {
            HighlightRange::Live(l) => l.get(),
            HighlightRange::Static(b) => *b,
        }
    }
}

/// A custom highlight registered in a document's `CSS.highlights`.
#[derive(Debug, Clone)]
pub struct HighlightEntry {
    /// The name it is registered under (`::highlight(name)`).
    pub name: Box<str>,
    /// Its ranges.
    pub ranges: Vec<HighlightRange>,
}

/// The arena's registry of live ranges and selections.
#[derive(Debug, Default)]
pub(crate) struct RangeRegistry {
    live: Vec<Weak<Mutex<RangeBounds>>>,
    selections: HashMap<NodeId, SelectionData>,
    /// Custom highlights by document, in painting order (lowest first).
    highlights: HashMap<NodeId, Vec<HighlightEntry>>,
    iterators: Vec<Weak<Mutex<IteratorState>>>,
}

/// A `NodeIterator`'s position: its reference node and whether the
/// pointer is before it.
///
/// <https://dom.spec.whatwg.org/#nodeiterator-reference>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IteratorPointer {
    /// The reference node.
    pub reference: NodeId,
    /// The pointer-before-reference flag.
    pub before: bool,
}

#[derive(Debug)]
struct IteratorState {
    root: NodeId,
    pointer: IteratorPointer,
    /// The node being filtered while `nextNode()` / `previousNode()` runs.
    /// It follows removals like the reference does, so a filter that
    /// removes the node it is given does not strand the traversal outside
    /// the tree (as in Blink and WebKit; Acid3 test 2).
    candidate: Option<IteratorPointer>,
}

/// The state of a `NodeIterator`, which the arena updates when nodes are
/// removed (the "NodeIterator pre-removing steps").
///
/// <https://dom.spec.whatwg.org/#nodeiterator-pre-removing-steps>
#[derive(Debug, Clone)]
pub struct LiveIterator(Arc<Mutex<IteratorState>>);

impl LiveIterator {
    fn state(&self) -> std::sync::MutexGuard<'_, IteratorState> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The iterator's root.
    pub fn root(&self) -> NodeId {
        self.state().root
    }

    /// The reference node and pointer-before-reference flag.
    pub fn pointer(&self) -> IteratorPointer {
        self.state().pointer
    }

    /// Sets the reference node and pointer-before-reference flag.
    pub fn set_pointer(&self, pointer: IteratorPointer) {
        self.state().pointer = pointer;
    }

    /// The node under traversal, if a traversal is running.
    pub fn candidate(&self) -> Option<IteratorPointer> {
        self.state().candidate
    }

    /// Sets (or clears) the node under traversal.
    pub fn set_candidate(&self, candidate: Option<IteratorPointer>) {
        self.state().candidate = candidate;
    }
}

impl RangeRegistry {
    fn each(&self) -> impl Iterator<Item = LiveRange> + '_ {
        self.live.iter().filter_map(|w| w.upgrade().map(LiveRange))
    }
}

impl Dom {
    /// Registers `range` so DOM mutations update it.
    pub fn register_live_range(&mut self, range: &LiveRange) {
        let reg = &mut self.ranges;
        if reg.live.len() >= 32 && reg.live.len().is_power_of_two() {
            reg.live.retain(|w| w.strong_count() > 0);
        }
        reg.live.push(Arc::downgrade(&range.0));
    }

    /// Creates and registers a live range.
    pub fn create_live_range(&mut self, bounds: RangeBounds) -> LiveRange {
        let r = LiveRange::new(bounds);
        self.register_live_range(&r);
        r
    }

    /// Creates a `NodeIterator` state rooted at `root` (reference `root`,
    /// pointer before it) that node removals update.
    pub fn create_live_iterator(&mut self, root: NodeId) -> LiveIterator {
        let it = LiveIterator(Arc::new(Mutex::new(IteratorState {
            root,
            pointer: IteratorPointer {
                reference: root,
                before: true,
            },
            candidate: None,
        })));
        let reg = &mut self.ranges.iterators;
        if reg.len() >= 32 && reg.len().is_power_of_two() {
            reg.retain(|w| w.strong_count() > 0);
        }
        reg.push(Arc::downgrade(&it.0));
        it
    }

    /// The NodeIterator pre-removing steps for `removed` applied to one
    /// pointer of an iterator rooted at `root`.
    fn adjust_iterator_pointer(&self, root: NodeId, removed: NodeId, p: &mut IteratorPointer) {
        // Only removals inside the root (not of it) move the pointer.
        if !self.contains(p.reference)
            || removed == root
            || !self.is_inclusive_ancestor(removed, p.reference)
            || !self.ancestors(removed).any(|a| a == root)
        {
            return;
        }
        if p.before {
            // The first node following `removed` (not inside it) in root.
            let mut x = removed;
            while x != root {
                if let Some(next) = self.next_sibling(x) {
                    p.reference = next;
                    return;
                }
                match self.parent(x) {
                    Some(parent) => x = parent,
                    None => break,
                }
            }
            p.before = false;
        }
        p.reference = match self.previous_sibling(removed) {
            None => match self.parent(removed) {
                Some(parent) => parent,
                None => return,
            },
            Some(mut last) => {
                while let Some(child) = self.last_child(last) {
                    last = child;
                }
                last
            }
        };
    }

    /// NodeIterator update for removing `node` (called before unlinking).
    fn iterators_before_remove(&mut self, node: NodeId) {
        if self.ranges.iterators.iter().all(|w| w.strong_count() == 0) {
            return;
        }
        let live: Vec<LiveIterator> = self
            .ranges
            .iterators
            .iter()
            .filter_map(|w| w.upgrade().map(LiveIterator))
            .collect();
        for it in live {
            let mut st = it.state();
            let root = st.root;
            let mut pointer = st.pointer;
            self.adjust_iterator_pointer(root, node, &mut pointer);
            st.pointer = pointer;
            if let Some(mut c) = st.candidate {
                self.adjust_iterator_pointer(root, node, &mut c);
                st.candidate = Some(c);
            }
        }
    }

    /// Every live range (for GC tracing).
    pub fn live_ranges(&self) -> Vec<LiveRange> {
        self.ranges.each().collect()
    }

    fn has_live_ranges(&self) -> bool {
        self.ranges.live.iter().any(|w| w.strong_count() > 0)
    }

    /// Replaces the custom highlights of `document` (`CSS.highlights`), in
    /// painting order: lowest priority first, the same priority in
    /// registration order.
    pub fn set_highlights(&mut self, document: NodeId, highlights: Vec<HighlightEntry>) {
        if highlights.is_empty() {
            self.ranges.highlights.remove(&document);
        } else {
            self.ranges.highlights.insert(document, highlights);
        }
    }

    /// The custom highlights of `document`, in painting order.
    pub fn highlights(&self, document: NodeId) -> &[HighlightEntry] {
        self.ranges
            .highlights
            .get(&document)
            .map_or(&[], Vec::as_slice)
    }

    /// The selection of `document` (created empty on first use).
    pub fn selection_mut(&mut self, document: NodeId) -> &mut SelectionData {
        self.ranges.selections.entry(document).or_default()
    }

    /// Forgets the selection of `document` (a discarded document).
    pub fn remove_selection(&mut self, document: NodeId) {
        self.ranges.selections.remove(&document);
    }

    /// The selection of `document`, if any was ever made.
    pub fn selection(&self, document: NodeId) -> Option<&SelectionData> {
        self.ranges.selections.get(&document)
    }

    /// Replaces the selection of `document` with `bounds` (registering a
    /// fresh live range), or empties it.
    pub fn set_selection(
        &mut self,
        document: NodeId,
        bounds: Option<RangeBounds>,
        direction: SelectionDirection,
    ) {
        let range = bounds.map(|b| self.create_live_range(b));
        let sel = self.selection_mut(document);
        sel.range = range;
        sel.direction = direction;
        sel.version = sel.version.wrapping_add(1);
    }

    /// All selections (document, data).
    pub fn selections(&self) -> impl Iterator<Item = (NodeId, &SelectionData)> {
        self.ranges.selections.iter().map(|(k, v)| (*k, v))
    }

    /// The length of a node: UTF-16 units of character data, 0 for a
    /// doctype or Attr, otherwise the number of children.
    ///
    /// <https://dom.spec.whatwg.org/#concept-node-length>
    pub fn node_length(&self, node: NodeId) -> u32 {
        match self.data(node) {
            NodeData::DocumentType { .. } | NodeData::Attr(_) => 0,
            NodeData::Text(s) | NodeData::Comment(s) => utf16_len(s),
            NodeData::ProcessingInstruction { data, .. } => utf16_len(data),
            _ => self.child_count(node) as u32,
        }
    }

    /// Tree order of two nodes with the same root (`Less`: `a` precedes
    /// `b`). Nodes in different trees compare by their roots' ids, which is
    /// arbitrary but consistent.
    ///
    /// O(depth): the deeper node is lifted to the other's depth, both climb
    /// to the children of their lowest common ancestor and those compare by
    /// their (cached, see [`Dom::index`]) indices.
    pub fn tree_order(&self, a: NodeId, b: NodeId) -> Ordering {
        if a == b {
            return Ordering::Equal;
        }
        let depth = |n: NodeId| self.ancestors(n).count();
        let (da, db) = (depth(a), depth(b));
        let (mut x, mut y) = (a, b);
        for _ in db..da {
            x = self.parent(x).unwrap_or(x);
        }
        for _ in da..db {
            y = self.parent(y).unwrap_or(y);
        }
        if x == y {
            // One is an ancestor of the other; ancestors come first.
            return da.cmp(&db);
        }
        loop {
            match (self.parent(x), self.parent(y)) {
                (Some(px), Some(py)) if px == py => break,
                (Some(px), Some(py)) => {
                    x = px;
                    y = py;
                }
                // Different roots.
                _ => return x.to_bits().cmp(&y.to_bits()),
            }
        }
        self.index(x).cmp(&self.index(y))
    }

    /// The position of boundary point `a` relative to `b` (same root).
    ///
    /// <https://dom.spec.whatwg.org/#concept-range-bp-position>
    pub fn compare_points(&self, a: BoundaryPoint, b: BoundaryPoint) -> Ordering {
        if a.node == b.node {
            return a.offset.cmp(&b.offset);
        }
        if self.tree_order(a.node, b.node) == Ordering::Greater {
            return self.compare_points(b, a).reverse();
        }
        if self.is_inclusive_ancestor(a.node, b.node) {
            let mut child = b.node;
            while let Some(p) = self.parent(child) {
                if p == a.node {
                    break;
                }
                child = p;
            }
            if (self.index(child) as u32) < a.offset {
                return Ordering::Greater;
            }
        }
        Ordering::Less
    }

    /// "Replace data" on character data `node`, with offsets in UTF-16
    /// units (`count` is clamped). Updates live ranges and returns the old
    /// data, or `None` if `node` is not character data or `offset` is past
    /// its length.
    ///
    /// <https://dom.spec.whatwg.org/#concept-cd-replace>
    pub fn replace_data(
        &mut self,
        node: NodeId,
        offset: u32,
        count: u32,
        data: &str,
    ) -> Option<String> {
        let units: Vec<u16> = self.character_data(node)?.encode_utf16().collect();
        let len = units.len();
        let off = offset as usize;
        if off > len {
            return None;
        }
        let end = off.saturating_add(count as usize).min(len);
        let count = (end - off) as u32;
        let mut out: Vec<u16> = Vec::with_capacity(len + data.len());
        out.extend_from_slice(&units[..off]);
        out.extend(data.encode_utf16());
        out.extend_from_slice(&units[end..]);
        let new = String::from_utf16_lossy(&out);
        let old = std::mem::replace(self.character_data_mut(node)?, new);
        let added = utf16_len(data);
        for r in self.ranges.each() {
            r.update(|b| {
                for p in [&mut b.start, &mut b.end] {
                    if p.node != node {
                        continue;
                    }
                    if p.offset > offset && p.offset <= offset + count {
                        p.offset = offset;
                    } else if p.offset > offset + count {
                        p.offset = p.offset - count + added;
                    }
                }
            });
        }
        Some(old)
    }

    /// Live range steps of `splitText`: after `new_node` (holding the data
    /// of `node` from `offset`) was inserted after `node`, and before the
    /// data of `node` is truncated.
    ///
    /// <https://dom.spec.whatwg.org/#concept-text-split>
    pub fn split_text_ranges(&mut self, node: NodeId, new_node: NodeId, offset: u32) {
        let parent = self.parent(node);
        let node_index = parent.map(|_| self.index(node) as u32);
        for r in self.ranges.each() {
            r.update(|b| {
                for p in [&mut b.start, &mut b.end] {
                    if p.node == node && p.offset > offset {
                        p.node = new_node;
                        p.offset -= offset;
                    }
                }
                if let (Some(parent), Some(i)) = (parent, node_index) {
                    for p in [&mut b.start, &mut b.end] {
                        if p.node == parent && p.offset == i + 1 {
                            p.offset += 1;
                        }
                    }
                }
            });
        }
    }

    /// Live range steps of `normalize()` when the data of `next` (a Text
    /// sibling following `node`) is merged into `node`, whose length
    /// before the merge of `next` was `length`.
    ///
    /// <https://dom.spec.whatwg.org/#dom-node-normalize>
    pub fn merge_text_ranges(&mut self, node: NodeId, next: NodeId, length: u32) {
        let parent = self.parent(next);
        let next_index = parent.map(|_| self.index(next) as u32);
        for r in self.ranges.each() {
            r.update(|b| {
                for p in [&mut b.start, &mut b.end] {
                    if p.node == next {
                        p.node = node;
                        p.offset += length;
                    } else if let (Some(parent), Some(i)) = (parent, next_index)
                        && p.node == parent
                        && p.offset == i
                    {
                        p.node = node;
                        p.offset = length;
                    }
                }
            });
        }
    }

    /// Live range update for inserting a node into `parent` before
    /// `child` (called before linking).
    pub(crate) fn ranges_before_insert(&mut self, parent: NodeId, child: Option<NodeId>) {
        if !self.has_live_ranges() {
            return;
        }
        // Appending never moves a boundary point (offsets are at most the
        // number of children).
        let Some(child) = child else {
            return;
        };
        // Only points in `parent` past the child's index move; comparing
        // the index with their offsets needs no full index computation.
        for r in self.ranges.each() {
            let b = r.get();
            if b.start.node != parent && b.end.node != parent {
                continue;
            }
            let mut nb = b;
            for p in [&mut nb.start, &mut nb.end] {
                if p.node == parent && self.index_is_below(child, p.offset) {
                    p.offset += 1;
                }
            }
            if nb != b {
                r.set(nb);
            }
        }
    }

    /// Live range update for removing `node` from `parent` (called before
    /// unlinking).
    ///
    /// <https://dom.spec.whatwg.org/#concept-node-remove> (steps 4-7)
    pub(crate) fn ranges_before_remove(&mut self, node: NodeId, parent: NodeId) {
        self.iterators_before_remove(node);
        if !self.has_live_ranges() {
            return;
        }
        // The node's index is computed only if a point is inside the node;
        // points in `parent` only compare it with their offsets.
        let mut index: Option<u32> = None;
        for r in self.ranges.each() {
            let b = r.get();
            let mut nb = b;
            for p in [&mut nb.start, &mut nb.end] {
                if p.node == parent {
                    if self.index_is_below(node, p.offset) {
                        p.offset -= 1;
                    }
                } else if self.contains(p.node) && self.is_inclusive_ancestor(node, p.node) {
                    let i = *index.get_or_insert_with(|| self.index(node) as u32);
                    *p = BoundaryPoint::new(parent, i);
                }
            }
            if nb != b {
                r.set(nb);
            }
        }
    }
}

impl Dom {
    /// Serializes the part of the tree selected by `b` as HTML (partially
    /// selected elements keep their tags; text is cut at the boundaries),
    /// for `text/html` clipboard data.
    pub fn serialize_range(&self, b: &RangeBounds) -> String {
        let mut out = String::new();
        if !self.contains(b.start.node) || !self.contains(b.end.node) || b.is_collapsed() {
            return out;
        }
        let mut common = b.start.node;
        while !self.is_inclusive_ancestor(common, b.end.node) {
            match self.parent(common) {
                Some(p) => common = p,
                None => return out,
            }
        }
        if let NodeData::Text(t) = self.data(common) {
            let s = utf16_to_byte(t, b.start.offset);
            let e = utf16_to_byte(t, b.end.offset).max(s);
            escape_into(&t[s..e], false, &mut out);
            return out;
        }
        self.serialize_range_children(common, b, &mut out, 0);
        out
    }

    fn serialize_range_children(
        &self,
        node: NodeId,
        b: &RangeBounds,
        out: &mut String,
        depth: usize,
    ) {
        if depth > 512 {
            return;
        }
        for (i, c) in self.children(node).enumerate() {
            let i = i as u32;
            let before = BoundaryPoint::new(node, i);
            let after = BoundaryPoint::new(node, i + 1);
            if self.compare_points(before, b.end) != Ordering::Less
                || self.compare_points(after, b.start) != Ordering::Greater
            {
                continue;
            }
            match self.data(c) {
                NodeData::Text(t) => {
                    let s = if c == b.start.node {
                        utf16_to_byte(t, b.start.offset)
                    } else {
                        0
                    };
                    let e = if c == b.end.node {
                        utf16_to_byte(t, b.end.offset)
                    } else {
                        t.len()
                    };
                    escape_into(&t[s..e.max(s)], false, out);
                }
                NodeData::Element(e) => {
                    if matches!(&*e.local_name, "script" | "style" | "template") {
                        continue;
                    }
                    let name = e.qualified_name();
                    out.push('<');
                    out.push_str(&name);
                    for a in &e.attributes {
                        out.push(' ');
                        out.push_str(&a.qualified_name());
                        out.push_str("=\"");
                        escape_into(&a.value, true, out);
                        out.push('"');
                    }
                    out.push('>');
                    let void = matches!(
                        &*e.local_name,
                        "area"
                            | "base"
                            | "br"
                            | "col"
                            | "embed"
                            | "hr"
                            | "img"
                            | "input"
                            | "link"
                            | "meta"
                            | "source"
                            | "track"
                            | "wbr"
                    );
                    if !void {
                        self.serialize_range_children(c, b, out, depth + 1);
                        out.push_str("</");
                        out.push_str(&name);
                        out.push('>');
                    }
                }
                _ => {}
            }
        }
    }
}

fn escape_into(s: &str, attr: bool, out: &mut String) {
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '\u{a0}' => out.push_str("&nbsp;"),
            '<' if !attr => out.push_str("&lt;"),
            '>' if !attr => out.push_str("&gt;"),
            '"' if attr => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
}

/// The length of `s` in UTF-16 code units.
pub fn utf16_len(s: &str) -> u32 {
    s.chars().map(char::len_utf16).sum::<usize>() as u32
}

/// Converts a UTF-16 offset into `s` to a byte offset (clamped to a char
/// boundary, at most `s.len()`).
pub fn utf16_to_byte(s: &str, offset: u32) -> usize {
    let mut units = 0u32;
    for (i, c) in s.char_indices() {
        if units >= offset {
            return i;
        }
        units += c.len_utf16() as u32;
    }
    s.len()
}

/// Converts a byte offset into `s` to a UTF-16 offset.
pub fn byte_to_utf16(s: &str, byte: usize) -> u32 {
    let mut b = byte.min(s.len());
    while !s.is_char_boundary(b) {
        b -= 1;
    }
    utf16_len(&s[..b])
}
