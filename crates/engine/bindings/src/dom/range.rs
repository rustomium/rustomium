//! `AbstractRange`, `StaticRange` and `Range`.
//!
//! <https://dom.spec.whatwg.org/#ranges>
//!
//! A `Range` object holds a [`LiveRange`] registered with the DOM arena,
//! which updates it on every tree mutation (see `rustomium_dom::range`).
//! The algorithms that mutate the tree (`deleteContents`,
//! `extractContents`, `insertNode`, …) go through
//! [`crate::dom::mutation`] so mutation observers see them.

use std::cmp::Ordering;

use rustomium_dom::{BoundaryPoint, Dom, LiveRange, NodeData, NodeId, NodeType, RangeBounds};

use crate::Imp;
use crate::dom::node::{with_dom, with_dom_mut};
use crate::generated::{
    AbstractRangeMethods, NodeMethods, NodeRangeMethods, RANGE_CLASS, RANGE_SPEC, RangeMethods,
    STATIC_RANGE_CLASS, StaticRangeMethods, dicts,
};
use crate::rt::{self, HostData, HostPayload, JsResult, ObjRef, ObjectKind, Vm};

/// Payload of `Range` objects.
#[derive(Debug)]
pub struct RangeData {
    /// The live range.
    pub live: LiveRange,
}

impl HostPayload for RangeData {
    fn externals(&self, report: &mut dyn FnMut(u64)) {
        let b = self.live.get();
        report(b.start.node.to_bits());
        report(b.end.node.to_bits());
    }
    // The boundaries move behind a shared reference (DOM mutations,
    // `setStart` ...): an old Range must report them to every minor
    // collection (see `rt::gc`).
    fn rescan_always(&self) -> bool {
        true
    }
}

/// Payload of `StaticRange` objects.
#[derive(Debug)]
pub struct StaticRangeData {
    bounds: RangeBounds,
}

impl HostPayload for StaticRangeData {
    fn externals(&self, report: &mut dyn FnMut(u64)) {
        report(self.bounds.start.node.to_bits());
        report(self.bounds.end.node.to_bits());
    }
}

/// Creates a `Range` object (in the current realm) for `live`, which must
/// already be registered with the DOM.
pub fn wrap_live_range(vm: &mut Vm, live: LiveRange) -> ObjRef {
    let proto = rt::interface_proto(vm, &RANGE_SPEC);
    let mut hd = HostData::new(&RANGE_CLASS);
    hd.payload = Some(Box::new(RangeData { live }));
    vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(hd)))
}

/// Creates a new live range object with `bounds`.
pub fn new_range(vm: &mut Vm, bounds: RangeBounds) -> ObjRef {
    let live = with_dom_mut(vm, |d| d.create_live_range(bounds));
    wrap_live_range(vm, live)
}

/// The live range of a `Range` object.
pub fn live_range(vm: &Vm, o: ObjRef) -> Option<LiveRange> {
    vm.host_data(o)?
        .payload::<RangeData>()
        .map(|d| d.live.clone())
}

/// The range of a `Range` or `StaticRange` object, for custom highlights.
pub fn highlight_range(vm: &Vm, o: ObjRef) -> Option<rustomium_dom::HighlightRange> {
    let h = vm.host_data(o)?;
    if let Some(d) = h.payload::<RangeData>() {
        return Some(rustomium_dom::HighlightRange::Live(d.live.clone()));
    }
    h.payload::<StaticRangeData>()
        .map(|d| rustomium_dom::HighlightRange::Static(d.bounds))
}

fn live(vm: &mut Vm, o: ObjRef) -> JsResult<LiveRange> {
    match live_range(vm, o) {
        Some(l) => Ok(l),
        None => Err(vm.type_error("Illegal invocation")),
    }
}

fn abstract_bounds(vm: &mut Vm, o: ObjRef) -> JsResult<RangeBounds> {
    let h = vm.host_data(o);
    if let Some(h) = h {
        if let Some(d) = h.payload::<RangeData>() {
            return Ok(d.live.get());
        }
        if let Some(d) = h.payload::<StaticRangeData>() {
            return Ok(d.bounds);
        }
    }
    Err(vm.type_error("Illegal invocation"))
}

fn throw(vm: &mut Vm, name: &str, msg: &str) -> oxide_js::vm::Throw {
    rt::dom_exception(vm, name, msg)
}

/// Whether `n` is a CharacterData node (Text, Comment, PI).
pub fn is_character_data(d: &Dom, n: NodeId) -> bool {
    matches!(
        d.data(n),
        NodeData::Text(_) | NodeData::Comment(_) | NodeData::ProcessingInstruction { .. }
    )
}

fn is_text(d: &Dom, n: NodeId) -> bool {
    matches!(d.data(n), NodeData::Text(_))
}

/// UTF-16 substring of character data.
pub fn substring16(d: &Dom, n: NodeId, offset: u32, count: u32) -> String {
    let units: Vec<u16> = d.character_data(n).unwrap_or("").encode_utf16().collect();
    let start = (offset as usize).min(units.len());
    let end = start.saturating_add(count as usize).min(units.len());
    String::from_utf16_lossy(&units[start..end])
}

/// Whether `n` is contained in the range.
///
/// <https://dom.spec.whatwg.org/#contained>
pub fn contains_node(d: &Dom, b: &RangeBounds, n: NodeId) -> bool {
    d.root(n) == d.root(b.start.node)
        && d.compare_points(BoundaryPoint::new(n, 0), b.start) == Ordering::Greater
        && d.compare_points(BoundaryPoint::new(n, d.node_length(n)), b.end) == Ordering::Less
}

/// Whether `n` is partially contained in the range.
pub fn partially_contains(d: &Dom, b: &RangeBounds, n: NodeId) -> bool {
    d.is_inclusive_ancestor(n, b.start.node) != d.is_inclusive_ancestor(n, b.end.node)
}

fn common_ancestor(d: &Dom, b: &RangeBounds) -> NodeId {
    let mut c = b.start.node;
    while !d.is_inclusive_ancestor(c, b.end.node) {
        match d.parent(c) {
            Some(p) => c = p,
            None => break,
        }
    }
    c
}

fn check_point(vm: &mut Vm, node: NodeId, offset: u32) -> JsResult<()> {
    let (doctype, len) = with_dom(vm, |d| {
        (
            d.node_type(node) == NodeType::DocumentType,
            d.node_length(node),
        )
    });
    if doctype {
        return Err(throw(
            vm,
            "InvalidNodeTypeError",
            "The node provided is a DocumentType.",
        ));
    }
    if offset > len {
        return Err(throw(
            vm,
            "IndexSizeError",
            &format!("The offset {offset} is larger than the node's length ({len})."),
        ));
    }
    Ok(())
}

/// "Set the start or end" of a live range.
///
/// <https://dom.spec.whatwg.org/#concept-range-bp-set>
pub fn set_boundary(
    vm: &mut Vm,
    live: &LiveRange,
    node: NodeId,
    offset: u32,
    start: bool,
) -> JsResult<()> {
    check_point(vm, node, offset)?;
    let bp = BoundaryPoint::new(node, offset);
    let mut b = live.get();
    with_dom(vm, |d| {
        let same_root = d.contains(b.start.node) && d.root(b.start.node) == d.root(node);
        if start {
            if !same_root || d.compare_points(bp, b.end) == Ordering::Greater {
                b.end = bp;
            }
            b.start = bp;
        } else {
            if !same_root || d.compare_points(bp, b.start) == Ordering::Less {
                b.start = bp;
            }
            b.end = bp;
        }
    });
    live.set(b);
    crate::dom::selection::range_changed(vm, live);
    Ok(())
}

fn set_bounds(vm: &mut Vm, live: &LiveRange, b: RangeBounds) {
    live.set(b);
    crate::dom::selection::range_changed(vm, live);
}

fn parent_and_index(vm: &mut Vm, node: NodeId) -> JsResult<(NodeId, u32)> {
    match with_dom(vm, |d| d.parent(node).map(|p| (p, d.index(node) as u32))) {
        Some(v) => Ok(v),
        None => Err(throw(
            vm,
            "InvalidNodeTypeError",
            "the given Node has no parent.",
        )),
    }
}

/// "Select" `node` in the range.
fn select_node(vm: &mut Vm, live: &LiveRange, node: NodeId) -> JsResult<()> {
    let (p, i) = parent_and_index(vm, node)?;
    set_bounds(
        vm,
        live,
        RangeBounds {
            start: BoundaryPoint::new(p, i),
            end: BoundaryPoint::new(p, i + 1),
        },
    );
    Ok(())
}

fn clone_shallow(vm: &mut Vm, n: NodeId) -> JsResult<NodeId> {
    <Imp as NodeMethods>::clone_node(vm, n, false)
}

fn clone_deep(vm: &mut Vm, n: NodeId) -> JsResult<NodeId> {
    <Imp as NodeMethods>::clone_node(vm, n, true)
}

fn set_data(vm: &mut Vm, n: NodeId, data: String) {
    with_dom_mut(vm, |d| {
        if let Some(s) = d.character_data_mut(n) {
            *s = data;
        }
    });
}

fn new_fragment(vm: &mut Vm, of: NodeId) -> NodeId {
    with_dom_mut(vm, |d| {
        let doc = d.node_document(of);
        d.create_document_fragment(doc)
    })
}

fn append_to(vm: &mut Vm, node: NodeId, parent: NodeId) -> JsResult<()> {
    crate::dom::mutation::append(vm, node, parent).map(|_| ())
}

/// The point after `start`'s ancestor that is not an ancestor of `end`
/// (steps shared by delete and extract).
fn new_point_after(d: &Dom, b: &RangeBounds) -> BoundaryPoint {
    if d.is_inclusive_ancestor(b.start.node, b.end.node) {
        return b.start;
    }
    let mut reference = b.start.node;
    while let Some(p) = d.parent(reference) {
        if d.is_inclusive_ancestor(p, b.end.node) {
            break;
        }
        reference = p;
    }
    match d.parent(reference) {
        Some(p) => BoundaryPoint::new(p, d.index(reference) as u32 + 1),
        None => b.start,
    }
}

/// `deleteContents()` on bounds `b` (updates live ranges through the
/// mutations).
pub fn delete_contents(vm: &mut Vm, live: &LiveRange) -> JsResult<()> {
    let b = live.get();
    if b.is_collapsed() {
        return Ok(());
    }
    let (s, e) = (b.start, b.end);
    if s.node == e.node && with_dom(vm, |d| is_character_data(d, s.node)) {
        crate::dom::chardata::replace_data(vm, s.node, s.offset, e.offset - s.offset, "")?;
        return Ok(());
    }
    let (to_remove, new_point) = with_dom(vm, |d| {
        let root = d.root(s.node);
        let mut nodes = Vec::new();
        for n in d.descendants(root) {
            if contains_node(d, &b, n) && !d.parent(n).is_some_and(|p| contains_node(d, &b, p)) {
                nodes.push(n);
            }
        }
        (nodes, new_point_after(d, &b))
    });
    if with_dom(vm, |d| is_character_data(d, s.node)) {
        let len = with_dom(vm, |d| d.node_length(s.node));
        crate::dom::chardata::replace_data(vm, s.node, s.offset, len - s.offset, "")?;
    }
    for n in to_remove {
        crate::dom::mutation::remove(vm, n);
    }
    if with_dom(vm, |d| is_character_data(d, e.node)) {
        crate::dom::chardata::replace_data(vm, e.node, 0, e.offset, "")?;
    }
    set_bounds(vm, live, RangeBounds::collapsed_at(new_point));
    Ok(())
}

/// Extracts (`clone == false`) or clones the contents of `b` into a new
/// fragment.
///
/// <https://dom.spec.whatwg.org/#concept-range-extract>
/// <https://dom.spec.whatwg.org/#concept-range-clone>
fn extract_or_clone(vm: &mut Vm, b: RangeBounds, clone: bool) -> JsResult<NodeId> {
    let fragment = new_fragment(vm, b.start.node);
    if b.is_collapsed() {
        return Ok(fragment);
    }
    let (s, e) = (b.start, b.end);
    if s.node == e.node && with_dom(vm, |d| is_character_data(d, s.node)) {
        let c = clone_shallow(vm, s.node)?;
        let data = with_dom(vm, |d| {
            substring16(d, s.node, s.offset, e.offset - s.offset)
        });
        set_data(vm, c, data);
        append_to(vm, c, fragment)?;
        if !clone {
            crate::dom::chardata::replace_data(vm, s.node, s.offset, e.offset - s.offset, "")?;
        }
        return Ok(fragment);
    }
    let (first_partial, last_partial, contained) = with_dom(vm, |d| {
        let common = common_ancestor(d, &b);
        let first = (!d.is_inclusive_ancestor(s.node, e.node))
            .then(|| d.children(common).find(|&c| partially_contains(d, &b, c)))
            .flatten();
        let last = (!d.is_inclusive_ancestor(e.node, s.node))
            .then(|| {
                d.children(common)
                    .rev()
                    .find(|&c| partially_contains(d, &b, c))
            })
            .flatten();
        let contained: Vec<NodeId> = d
            .children(common)
            .filter(|&c| contains_node(d, &b, c))
            .collect();
        (first, last, contained)
    });
    if with_dom(vm, |d| {
        contained
            .iter()
            .any(|&c| d.node_type(c) == NodeType::DocumentType)
    }) {
        return Err(throw(
            vm,
            "HierarchyRequestError",
            "The Range contains a DocumentType.",
        ));
    }
    if let Some(fp) = first_partial {
        if with_dom(vm, |d| is_character_data(d, fp)) {
            let c = clone_shallow(vm, s.node)?;
            let len = with_dom(vm, |d| d.node_length(s.node));
            let data = with_dom(vm, |d| substring16(d, s.node, s.offset, len - s.offset));
            set_data(vm, c, data);
            append_to(vm, c, fragment)?;
            if !clone {
                crate::dom::chardata::replace_data(vm, s.node, s.offset, len - s.offset, "")?;
            }
        } else {
            let c = clone_shallow(vm, fp)?;
            append_to(vm, c, fragment)?;
            let len = with_dom(vm, |d| d.node_length(fp));
            let sub = RangeBounds {
                start: s,
                end: BoundaryPoint::new(fp, len),
            };
            let sf = extract_or_clone(vm, sub, clone)?;
            append_to(vm, sf, c)?;
        }
    }
    for c in contained {
        if clone {
            let cc = clone_deep(vm, c)?;
            append_to(vm, cc, fragment)?;
        } else {
            append_to(vm, c, fragment)?;
        }
    }
    if let Some(lp) = last_partial {
        if with_dom(vm, |d| is_character_data(d, lp)) {
            let c = clone_shallow(vm, e.node)?;
            let data = with_dom(vm, |d| substring16(d, e.node, 0, e.offset));
            set_data(vm, c, data);
            append_to(vm, c, fragment)?;
            if !clone {
                crate::dom::chardata::replace_data(vm, e.node, 0, e.offset, "")?;
            }
        } else {
            let c = clone_shallow(vm, lp)?;
            append_to(vm, c, fragment)?;
            let sub = RangeBounds {
                start: BoundaryPoint::new(lp, 0),
                end: e,
            };
            let sf = extract_or_clone(vm, sub, clone)?;
            append_to(vm, sf, c)?;
        }
    }
    Ok(fragment)
}

/// Extracts the contents of `live` (and collapses it).
pub fn extract(vm: &mut Vm, live: &LiveRange) -> JsResult<NodeId> {
    let b = live.get();
    let new_point = with_dom(vm, |d| {
        if b.is_collapsed() || (b.start.node == b.end.node && is_character_data(d, b.start.node)) {
            None
        } else {
            Some(new_point_after(d, &b))
        }
    });
    let f = extract_or_clone(vm, b, false)?;
    if let Some(p) = new_point {
        set_bounds(vm, live, RangeBounds::collapsed_at(p));
    }
    Ok(f)
}

/// "Insert" `node` into the range.
///
/// <https://dom.spec.whatwg.org/#concept-range-insert>
pub fn insert_node(vm: &mut Vm, live: &LiveRange, node: NodeId) -> JsResult<()> {
    let b = live.get();
    let s = b.start;
    let bad = with_dom(vm, |d| {
        matches!(
            d.data(s.node),
            NodeData::Comment(_) | NodeData::ProcessingInstruction { .. }
        ) || (is_text(d, s.node) && d.parent(s.node).is_none())
            || s.node == node
    });
    if bad {
        return Err(throw(
            vm,
            "HierarchyRequestError",
            "The range's start is not a valid insertion point.",
        ));
    }
    let start_is_text = with_dom(vm, |d| is_text(d, s.node));
    let mut reference = with_dom(vm, |d| {
        if start_is_text {
            Some(s.node)
        } else {
            d.children(s.node).nth(s.offset as usize)
        }
    });
    let parent = match reference {
        None => s.node,
        Some(r) => match with_dom(vm, |d| d.parent(r)) {
            Some(p) => p,
            None => s.node,
        },
    };
    if let Err(e) = with_dom(vm, |d| {
        d.ensure_pre_insert_validity(node, parent, reference)
    }) {
        return Err(rt::dom_error(vm, e));
    }
    if start_is_text {
        reference = Some(<Imp as crate::generated::TextMethods>::split_text(
            vm, s.node, s.offset,
        )?);
    }
    if reference == Some(node) {
        reference = with_dom(vm, |d| d.next_sibling(node));
    }
    if with_dom(vm, |d| d.parent(node)).is_some() {
        crate::dom::mutation::remove(vm, node);
    }
    let mut new_offset = with_dom(vm, |d| match reference {
        None => d.node_length(parent),
        Some(r) => d.index(r) as u32,
    });
    new_offset += with_dom(vm, |d| {
        if d.node_type(node) == NodeType::DocumentFragment {
            d.node_length(node)
        } else {
            1
        }
    });
    crate::dom::mutation::pre_insert(vm, node, parent, reference)?;
    let b = live.get();
    if b.is_collapsed() {
        set_bounds(
            vm,
            live,
            RangeBounds {
                start: b.start,
                end: BoundaryPoint::new(parent, new_offset),
            },
        );
    }
    Ok(())
}

/// The text of a range (the stringifier).
pub fn range_text(d: &Dom, b: &RangeBounds) -> String {
    range_text_where(d, b, |_| true)
}

/// [`range_text`] with only the text nodes `keep` accepts.
pub fn range_text_where(d: &Dom, b: &RangeBounds, keep: impl Fn(NodeId) -> bool) -> String {
    let (s, e) = (b.start, b.end);
    if !d.contains(s.node) || !d.contains(e.node) {
        return String::new();
    }
    if s.node == e.node && is_text(d, s.node) {
        if !keep(s.node) {
            return String::new();
        }
        return substring16(d, s.node, s.offset, e.offset.saturating_sub(s.offset));
    }
    let mut out = String::new();
    if is_text(d, s.node) && keep(s.node) {
        out.push_str(&substring16(d, s.node, s.offset, u32::MAX));
    }
    let root = d.root(s.node);
    for n in d.descendants(root) {
        if is_text(d, n) && contains_node(d, b, n) && keep(n) {
            out.push_str(d.character_data(n).unwrap_or(""));
        }
    }
    if is_text(d, e.node) && keep(e.node) {
        out.push_str(&substring16(d, e.node, 0, e.offset));
    }
    out
}

fn ordering_to_i16(o: Ordering) -> i16 {
    match o {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

impl AbstractRangeMethods for Imp {
    fn start_offset(vm: &mut Vm, this: ObjRef) -> JsResult<u32> {
        Ok(abstract_bounds(vm, this)?.start.offset)
    }
    fn end_offset(vm: &mut Vm, this: ObjRef) -> JsResult<u32> {
        Ok(abstract_bounds(vm, this)?.end.offset)
    }
    fn collapsed(vm: &mut Vm, this: ObjRef) -> JsResult<bool> {
        Ok(abstract_bounds(vm, this)?.is_collapsed())
    }
}

impl NodeRangeMethods for Imp {
    fn start_container(vm: &mut Vm, this: ObjRef) -> JsResult<NodeId> {
        Ok(abstract_bounds(vm, this)?.start.node)
    }
    fn end_container(vm: &mut Vm, this: ObjRef) -> JsResult<NodeId> {
        Ok(abstract_bounds(vm, this)?.end.node)
    }
}

impl StaticRangeMethods for Imp {
    fn constructor(vm: &mut Vm, proto: ObjRef, init: dicts::StaticRangeInit) -> JsResult<ObjRef> {
        let bad = with_dom(vm, |d| {
            [init.start_container, init.end_container]
                .iter()
                .any(|&n| matches!(d.node_type(n), NodeType::DocumentType | NodeType::Attribute))
        });
        if bad {
            return Err(throw(
                vm,
                "InvalidNodeTypeError",
                "StaticRange boundary points cannot be DocumentType or Attr nodes.",
            ));
        }
        let mut hd = HostData::new(&STATIC_RANGE_CLASS);
        hd.payload = Some(Box::new(StaticRangeData {
            bounds: RangeBounds {
                start: BoundaryPoint::new(init.start_container, init.start_offset),
                end: BoundaryPoint::new(init.end_container, init.end_offset),
            },
        }));
        Ok(vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(hd))))
    }
}

/// Creates a `StaticRange` object.
pub fn new_static_range(vm: &mut Vm, bounds: RangeBounds) -> ObjRef {
    let proto = rt::interface_proto(vm, &crate::generated::STATIC_RANGE_SPEC);
    let mut hd = HostData::new(&STATIC_RANGE_CLASS);
    hd.payload = Some(Box::new(StaticRangeData { bounds }));
    vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(hd)))
}

impl RangeMethods for Imp {
    fn constructor(vm: &mut Vm, proto: ObjRef) -> JsResult<ObjRef> {
        let doc = crate::dom::window::current_document(vm)?;
        let live = with_dom_mut(vm, |d| {
            d.create_live_range(RangeBounds::collapsed_at(BoundaryPoint::new(doc, 0)))
        });
        let mut hd = HostData::new(&RANGE_CLASS);
        hd.payload = Some(Box::new(RangeData { live }));
        Ok(vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(hd))))
    }
    fn common_ancestor_container(vm: &mut Vm, this: ObjRef) -> JsResult<NodeId> {
        let b = live(vm, this)?.get();
        Ok(with_dom(vm, |d| common_ancestor(d, &b)))
    }
    fn set_start(vm: &mut Vm, this: ObjRef, node: NodeId, offset: u32) -> JsResult<()> {
        let l = live(vm, this)?;
        set_boundary(vm, &l, node, offset, true)
    }
    fn set_end(vm: &mut Vm, this: ObjRef, node: NodeId, offset: u32) -> JsResult<()> {
        let l = live(vm, this)?;
        set_boundary(vm, &l, node, offset, false)
    }
    fn set_start_before(vm: &mut Vm, this: ObjRef, node: NodeId) -> JsResult<()> {
        let l = live(vm, this)?;
        let (p, i) = parent_and_index(vm, node)?;
        set_boundary(vm, &l, p, i, true)
    }
    fn set_start_after(vm: &mut Vm, this: ObjRef, node: NodeId) -> JsResult<()> {
        let l = live(vm, this)?;
        let (p, i) = parent_and_index(vm, node)?;
        set_boundary(vm, &l, p, i + 1, true)
    }
    fn set_end_before(vm: &mut Vm, this: ObjRef, node: NodeId) -> JsResult<()> {
        let l = live(vm, this)?;
        let (p, i) = parent_and_index(vm, node)?;
        set_boundary(vm, &l, p, i, false)
    }
    fn set_end_after(vm: &mut Vm, this: ObjRef, node: NodeId) -> JsResult<()> {
        let l = live(vm, this)?;
        let (p, i) = parent_and_index(vm, node)?;
        set_boundary(vm, &l, p, i + 1, false)
    }
    fn collapse(vm: &mut Vm, this: ObjRef, to_start: bool) -> JsResult<()> {
        let l = live(vm, this)?;
        let b = l.get();
        let p = if to_start { b.start } else { b.end };
        set_bounds(vm, &l, RangeBounds::collapsed_at(p));
        Ok(())
    }
    fn select_node(vm: &mut Vm, this: ObjRef, node: NodeId) -> JsResult<()> {
        let l = live(vm, this)?;
        select_node(vm, &l, node)
    }
    fn select_node_contents(vm: &mut Vm, this: ObjRef, node: NodeId) -> JsResult<()> {
        let l = live(vm, this)?;
        if with_dom(vm, |d| d.node_type(node) == NodeType::DocumentType) {
            return Err(throw(
                vm,
                "InvalidNodeTypeError",
                "The node provided is a DocumentType.",
            ));
        }
        let len = with_dom(vm, |d| d.node_length(node));
        set_bounds(
            vm,
            &l,
            RangeBounds {
                start: BoundaryPoint::new(node, 0),
                end: BoundaryPoint::new(node, len),
            },
        );
        Ok(())
    }
    fn compare_boundary_points(
        vm: &mut Vm,
        this: ObjRef,
        how: u16,
        source_range: ObjRef,
    ) -> JsResult<i16> {
        if how > 3 {
            return Err(throw(
                vm,
                "NotSupportedError",
                "The comparison method provided must be one of 'START_TO_START', 'START_TO_END', 'END_TO_END', or 'END_TO_START'.",
            ));
        }
        let a = live(vm, this)?.get();
        let s = live(vm, source_range)?.get();
        if with_dom(vm, |d| d.root(a.start.node) != d.root(s.start.node)) {
            return Err(throw(
                vm,
                "WrongDocumentError",
                "The source range is in a different document than this range.",
            ));
        }
        let (p, q) = match how {
            0 => (a.start, s.start),
            1 => (a.end, s.start),
            2 => (a.end, s.end),
            _ => (a.start, s.end),
        };
        Ok(ordering_to_i16(with_dom(vm, |d| d.compare_points(p, q))))
    }
    fn delete_contents(vm: &mut Vm, this: ObjRef) -> JsResult<()> {
        let l = live(vm, this)?;
        delete_contents(vm, &l)
    }
    fn extract_contents(vm: &mut Vm, this: ObjRef) -> JsResult<NodeId> {
        let l = live(vm, this)?;
        extract(vm, &l)
    }
    fn clone_contents(vm: &mut Vm, this: ObjRef) -> JsResult<NodeId> {
        let b = live(vm, this)?.get();
        extract_or_clone(vm, b, true)
    }
    fn insert_node(vm: &mut Vm, this: ObjRef, node: NodeId) -> JsResult<()> {
        let l = live(vm, this)?;
        insert_node(vm, &l, node)
    }
    fn surround_contents(vm: &mut Vm, this: ObjRef, new_parent: NodeId) -> JsResult<()> {
        let l = live(vm, this)?;
        let b = l.get();
        let bad_partial = with_dom(vm, |d| {
            let root = d.root(b.start.node);
            d.descendants(root)
                .any(|n| !is_text(d, n) && partially_contains(d, &b, n))
        });
        if bad_partial {
            return Err(throw(
                vm,
                "InvalidStateError",
                "The Range has partially selected a non-Text node.",
            ));
        }
        if with_dom(vm, |d| {
            matches!(
                d.node_type(new_parent),
                NodeType::Document | NodeType::DocumentType | NodeType::DocumentFragment
            )
        }) {
            return Err(throw(
                vm,
                "InvalidNodeTypeError",
                "The node provided is a Document, DocumentType, or DocumentFragment.",
            ));
        }
        let fragment = extract(vm, &l)?;
        if with_dom(vm, |d| d.has_children(new_parent)) {
            let removed: Vec<NodeId> = with_dom(vm, |d| d.children(new_parent).collect());
            crate::dom::mutation::replace_all(vm, None, new_parent, removed);
        }
        insert_node(vm, &l, new_parent)?;
        append_to(vm, fragment, new_parent)?;
        select_node(vm, &l, new_parent)
    }
    fn clone_range(vm: &mut Vm, this: ObjRef) -> JsResult<ObjRef> {
        let b = live(vm, this)?.get();
        Ok(new_range(vm, b))
    }
    fn detach(_vm: &mut Vm, _this: ObjRef) -> JsResult<()> {
        Ok(())
    }
    fn is_point_in_range(vm: &mut Vm, this: ObjRef, node: NodeId, offset: u32) -> JsResult<bool> {
        let b = live(vm, this)?.get();
        if with_dom(vm, |d| d.root(node) != d.root(b.start.node)) {
            return Ok(false);
        }
        check_point(vm, node, offset)?;
        let p = BoundaryPoint::new(node, offset);
        Ok(with_dom(vm, |d| {
            d.compare_points(p, b.start) != Ordering::Less
                && d.compare_points(p, b.end) != Ordering::Greater
        }))
    }
    fn compare_point(vm: &mut Vm, this: ObjRef, node: NodeId, offset: u32) -> JsResult<i16> {
        let b = live(vm, this)?.get();
        if with_dom(vm, |d| d.root(node) != d.root(b.start.node)) {
            return Err(throw(
                vm,
                "WrongDocumentError",
                "The node provided and the Range are not in the same tree.",
            ));
        }
        check_point(vm, node, offset)?;
        let p = BoundaryPoint::new(node, offset);
        Ok(with_dom(vm, |d| {
            if d.compare_points(p, b.start) == Ordering::Less {
                -1
            } else if d.compare_points(p, b.end) == Ordering::Greater {
                1
            } else {
                0
            }
        }))
    }
    fn intersects_node(vm: &mut Vm, this: ObjRef, node: NodeId) -> JsResult<bool> {
        let b = live(vm, this)?.get();
        Ok(with_dom(vm, |d| {
            if d.root(node) != d.root(b.start.node) {
                return false;
            }
            let Some(parent) = d.parent(node) else {
                return true;
            };
            let i = d.index(node) as u32;
            d.compare_points(BoundaryPoint::new(parent, i), b.end) == Ordering::Less
                && d.compare_points(BoundaryPoint::new(parent, i + 1), b.start) == Ordering::Greater
        }))
    }
    fn create_contextual_fragment(vm: &mut Vm, this: ObjRef, string: String) -> JsResult<NodeId> {
        let b = live(vm, this)?.get();
        let ctx = with_dom(vm, |d| match d.node_type(b.start.node) {
            NodeType::Document | NodeType::DocumentFragment => None,
            NodeType::Element => Some(b.start.node),
            _ => d.parent_element(b.start.node),
        });
        let ctx = with_dom_mut(vm, |d| {
            let doc = d.node_document(b.start.node);
            match ctx {
                Some(e) if !(d.is_html_document(doc) && d.is_html_element(e, "html")) => e,
                _ => d.create_html_element(doc, "body"),
            }
        });
        let fragment = crate::dom::element::parse_fragment(vm, ctx, &string);
        // Unlike those of `innerHTML`, its scripts run when they are inserted.
        crate::trusted_types::note_parsed_scripts(vm, fragment);
        let scripts: Vec<NodeId> = with_dom(vm, |d| {
            d.descendants(fragment)
                .filter(|&n| crate::dom::mutation::is_script(d, n))
                .collect()
        });
        let env = crate::state::env(vm);
        let started = &mut env.state.borrow_mut().started_scripts;
        for n in scripts {
            started.remove(&n);
        }
        Ok(fragment)
    }
    fn stringifier(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        let b = live(vm, this)?.get();
        Ok(with_dom(vm, |d| range_text(d, &b)))
    }
}
