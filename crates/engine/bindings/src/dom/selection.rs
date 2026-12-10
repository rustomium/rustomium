//! The Selection API: `Selection`, `Document.getSelection()`,
//! `Window.getSelection()` and `selectionchange` events.
//!
//! <https://w3c.github.io/selection-api/>
//!
//! The selection state lives in the DOM arena
//! ([`rustomium_dom::SelectionData`]) so that the embedder (mouse
//! selection, highlight painting, copy, editing) shares it with scripts.
//! A `Selection` object remembers the `Range` object of the current range
//! so that `getRangeAt(0)` returns the same object (`addRange(r)` makes `r`
//! itself the selection's range).

use std::cmp::Ordering;

use rustomium_dom::{BoundaryPoint, LiveRange, NodeId, NodeType, RangeBounds, SelectionDirection};

use crate::Imp;
use crate::dom::node::{with_dom, with_dom_mut};
use crate::dom::range::{self as ranges};
use crate::generated::{
    SELECTION_CLASS, SELECTION_SPEC, SelectionMethods, unions::ShadowRootOrGetComposedRangesOptions,
};
use crate::rt::{self, HostData, HostPayload, JsResult, ObjRef, ObjectKind, Value, Vm};
use crate::state::env;

/// Payload of `Selection` objects.
#[derive(Debug)]
pub struct SelectionObject {
    document: NodeId,
    /// The `Range` object last returned for the current live range.
    range_object: Option<(LiveRange, Value)>,
}

impl HostPayload for SelectionObject {
    fn trace(&self, mark: &mut dyn FnMut(&Value)) {
        if let Some((_, v)) = &self.range_object {
            mark(v);
        }
    }
    fn externals(&self, report: &mut dyn FnMut(u64)) {
        report(self.document.to_bits());
    }
}

/// Whether `document` is the document of a browsing context (a window).
fn has_browsing_context(vm: &Vm, document: NodeId) -> bool {
    env(vm)
        .windows
        .borrow()
        .iter()
        .any(|w| w.document.get() == Some(document))
}

/// The `Selection` object of `document` (created on first use).
pub fn selection_object(vm: &mut Vm, document: NodeId) -> JsResult<ObjRef> {
    let v = rt::wrap::cached(vm, document, "selection", |vm| {
        let proto = rt::interface_proto(vm, &SELECTION_SPEC);
        let mut hd = HostData::new(&SELECTION_CLASS);
        hd.payload = Some(Box::new(SelectionObject {
            document,
            range_object: None,
        }));
        Ok(Value::Object(vm.new_object_with(
            Some(proto),
            ObjectKind::Host(Box::new(hd)),
        )))
    })?;
    match v.as_object() {
        Some(o) => Ok(o),
        None => Err(vm.type_error("no selection")),
    }
}

/// `getSelection()` for `document`: `null` without a browsing context.
pub fn get_selection(vm: &mut Vm, document: NodeId) -> JsResult<Option<ObjRef>> {
    if !has_browsing_context(vm, document) {
        return Ok(None);
    }
    selection_object(vm, document).map(Some)
}

fn document_of(vm: &mut Vm, this: ObjRef) -> JsResult<NodeId> {
    match vm
        .host_data(this)
        .and_then(|h| h.payload::<SelectionObject>())
    {
        Some(s) => Ok(s.document),
        None => Err(vm.type_error("Illegal invocation")),
    }
}

fn current(vm: &Vm, doc: NodeId) -> (Option<LiveRange>, SelectionDirection) {
    with_dom(vm, |d| match d.selection(doc) {
        Some(s) => (s.range.clone(), s.direction),
        None => (None, SelectionDirection::Directionless),
    })
}

fn bounds(vm: &Vm, doc: NodeId) -> Option<RangeBounds> {
    current(vm, doc).0.map(|l| l.get())
}

/// Schedules a `selectionchange` event at `document` (coalesced).
pub fn schedule_selectionchange(vm: &mut Vm, document: NodeId) {
    let env = env(vm);
    {
        let mut st = env.state.borrow_mut();
        if st.selection_change_queued.contains(&document) {
            return;
        }
        st.selection_change_queued.push(document);
    }
    let f = vm.new_native("fireSelectionChange", 0, fire_selectionchange, false);
    crate::dom::window::add_timer(vm, Value::Object(f), Vec::new(), 0.0, false);
}

fn fire_selectionchange(vm: &mut Vm, _c: &rt::CallCtx<'_>) -> JsResult<Value> {
    let docs = std::mem::take(&mut env(vm).state.borrow_mut().selection_change_queued);
    for doc in docs {
        if !with_dom(vm, |d| d.contains(doc)) {
            continue;
        }
        let target = rt::wrap_node(vm, doc);
        crate::dom::events::fire_event(vm, target, "selectionchange", false, false)?;
    }
    Ok(Value::Undefined)
}

/// Replaces the selection of `doc` with `live` (already registered) or
/// empties it, and schedules `selectionchange`.
pub fn set_range(vm: &mut Vm, doc: NodeId, live: Option<LiveRange>, direction: SelectionDirection) {
    with_dom_mut(vm, |d| {
        let s = d.selection_mut(doc);
        s.range = live;
        s.direction = direction;
        s.version = s.version.wrapping_add(1);
    });
    schedule_selectionchange(vm, doc);
}

fn set_new_range(vm: &mut Vm, doc: NodeId, b: RangeBounds, direction: SelectionDirection) {
    let live = with_dom_mut(vm, |d| d.create_live_range(b));
    set_range(vm, doc, Some(live), direction);
}

/// Called after a `Range` was changed through its methods: if it is a
/// selection's range, that selection changed.
pub fn range_changed(vm: &mut Vm, live: &LiveRange) {
    let docs: Vec<NodeId> = with_dom(vm, |d| {
        d.selections()
            .filter(|(_, s)| s.range.as_ref().is_some_and(|r| r.ptr_eq(live)))
            .map(|(doc, _)| doc)
            .collect()
    });
    for doc in docs {
        with_dom_mut(vm, |d| {
            let s = d.selection_mut(doc);
            s.version = s.version.wrapping_add(1);
        });
        schedule_selectionchange(vm, doc);
    }
}

/// Whether `doc` is a shadow-including inclusive ancestor of `node`.
fn in_document(vm: &Vm, doc: NodeId, node: NodeId) -> bool {
    with_dom(vm, |d| {
        d.contains(node) && d.shadow_including_root(node) == doc
    })
}

fn check_point(vm: &mut Vm, node: NodeId, offset: u32) -> JsResult<()> {
    let (doctype, len) = with_dom(vm, |d| {
        (
            d.node_type(node) == NodeType::DocumentType,
            d.node_length(node),
        )
    });
    if doctype {
        return Err(rt::dom_exception(
            vm,
            "InvalidNodeTypeError",
            "The node provided is a DocumentType.",
        ));
    }
    if offset > len {
        return Err(rt::dom_exception(
            vm,
            "IndexSizeError",
            &format!("The offset {offset} is larger than the node's length ({len})."),
        ));
    }
    Ok(())
}

fn range_object(vm: &mut Vm, this: ObjRef, live: LiveRange) -> ObjRef {
    if let Some((l, Value::Object(o))) = vm
        .host_data(this)
        .and_then(|h| h.payload::<SelectionObject>())
        .and_then(|s| s.range_object.clone())
        && l.ptr_eq(&live)
    {
        return o;
    }
    let o = ranges::wrap_live_range(vm, live.clone());
    if let Some(s) = vm
        .host_data_mut(this)
        .and_then(|h| h.payload_mut::<SelectionObject>())
    {
        s.range_object = Some((live, Value::Object(o)));
    }
    o
}

/// Collapses the selection of `doc` at a point (embedder use).
pub fn collapse_at(vm: &mut Vm, doc: NodeId, p: BoundaryPoint) {
    set_new_range(
        vm,
        doc,
        RangeBounds::collapsed_at(p),
        SelectionDirection::Directionless,
    );
}

fn word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Moves a point by one character or word within text nodes (document
/// order), for `Selection.modify()` and caret navigation.
pub fn move_point(
    d: &rustomium_dom::Dom,
    p: BoundaryPoint,
    forward: bool,
    word: bool,
) -> BoundaryPoint {
    use rustomium_dom::NodeData;
    let doc = d.node_document(p.node);
    let texts: Vec<NodeId> = d
        .descendants(doc)
        .filter(|&n| matches!(d.data(n), NodeData::Text(t) if !t.trim().is_empty()))
        .collect();
    if texts.is_empty() {
        return p;
    }
    // Flatten into (node, utf16 offset, char) positions.
    let mut chars: Vec<(NodeId, u32, char)> = Vec::new();
    for &t in &texts {
        let mut off = 0u32;
        for c in d.character_data(t).unwrap_or("").chars() {
            chars.push((t, off, c));
            off += c.len_utf16() as u32;
        }
        chars.push((t, off, '\u{0}'));
    }
    let pos = chars
        .iter()
        .position(|&(n, o, _)| {
            n == p.node && o >= p.offset
                || d.compare_points(BoundaryPoint::new(n, o), p) != Ordering::Less
        })
        .unwrap_or(chars.len().saturating_sub(1));
    let mut i = pos;
    let real = |i: usize| chars.get(i).is_some_and(|c| c.2 != '\u{0}');
    if forward {
        if word {
            while i < chars.len() && !(real(i) && word_char(chars[i].2)) {
                i += 1;
            }
            while i < chars.len() && real(i) && word_char(chars[i].2) {
                i += 1;
            }
        } else {
            if !real(i) {
                i += 1;
            }
            i += 1;
        }
        i = i.min(chars.len() - 1);
    } else {
        let mut j = i;
        if word {
            while j > 0 && !(real(j - 1) && word_char(chars[j - 1].2)) {
                j -= 1;
            }
            while j > 0 && real(j - 1) && word_char(chars[j - 1].2) {
                j -= 1;
            }
        } else {
            j = j.saturating_sub(1);
            while j > 0 && !real(j) {
                j -= 1;
            }
        }
        i = j;
    }
    let (n, o, _) = chars[i.min(chars.len() - 1)];
    BoundaryPoint::new(n, o)
}

impl SelectionMethods for Imp {
    fn anchor_node(vm: &mut Vm, this: ObjRef) -> JsResult<Option<NodeId>> {
        let doc = document_of(vm, this)?;
        Ok(with_dom(vm, |d| {
            d.selection(doc).and_then(|s| s.anchor()).map(|p| p.node)
        }))
    }
    fn anchor_offset(vm: &mut Vm, this: ObjRef) -> JsResult<u32> {
        let doc = document_of(vm, this)?;
        Ok(with_dom(vm, |d| {
            d.selection(doc)
                .and_then(|s| s.anchor())
                .map_or(0, |p| p.offset)
        }))
    }
    fn focus_node(vm: &mut Vm, this: ObjRef) -> JsResult<Option<NodeId>> {
        let doc = document_of(vm, this)?;
        Ok(with_dom(vm, |d| {
            d.selection(doc).and_then(|s| s.focus()).map(|p| p.node)
        }))
    }
    fn focus_offset(vm: &mut Vm, this: ObjRef) -> JsResult<u32> {
        let doc = document_of(vm, this)?;
        Ok(with_dom(vm, |d| {
            d.selection(doc)
                .and_then(|s| s.focus())
                .map_or(0, |p| p.offset)
        }))
    }
    fn is_collapsed(vm: &mut Vm, this: ObjRef) -> JsResult<bool> {
        let doc = document_of(vm, this)?;
        Ok(bounds(vm, doc).is_none_or(|b| b.is_collapsed()))
    }
    fn range_count(vm: &mut Vm, this: ObjRef) -> JsResult<u32> {
        let doc = document_of(vm, this)?;
        Ok(u32::from(bounds(vm, doc).is_some()))
    }
    fn type_(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        let doc = document_of(vm, this)?;
        Ok(match bounds(vm, doc) {
            None => "None",
            Some(b) if b.is_collapsed() => "Caret",
            Some(_) => "Range",
        }
        .to_owned())
    }
    fn direction(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        let doc = document_of(vm, this)?;
        let (r, dir) = current(vm, doc);
        Ok(match (r, dir) {
            (None, _) | (_, SelectionDirection::Directionless) => "none",
            (_, SelectionDirection::Forwards) => "forward",
            (_, SelectionDirection::Backwards) => "backward",
        }
        .to_owned())
    }
    fn get_range_at(vm: &mut Vm, this: ObjRef, index: u32) -> JsResult<ObjRef> {
        let doc = document_of(vm, this)?;
        match current(vm, doc).0 {
            Some(live) if index == 0 => Ok(range_object(vm, this, live)),
            _ => Err(rt::dom_exception(
                vm,
                "IndexSizeError",
                &format!(
                    "The index provided ({index}) is greater than or equal to the maximum bound."
                ),
            )),
        }
    }
    fn add_range(vm: &mut Vm, this: ObjRef, range: ObjRef) -> JsResult<()> {
        let doc = document_of(vm, this)?;
        let Some(live) = ranges::live_range(vm, range) else {
            return Err(vm.type_error("parameter 1 is not of type 'Range'."));
        };
        let b = live.get();
        if with_dom(vm, |d| {
            !d.contains(b.start.node) || d.root(b.start.node) != doc
        }) {
            return Ok(());
        }
        if current(vm, doc).0.is_some() {
            return Ok(());
        }
        if let Some(s) = vm
            .host_data_mut(this)
            .and_then(|h| h.payload_mut::<SelectionObject>())
        {
            s.range_object = Some((live.clone(), Value::Object(range)));
        }
        set_range(vm, doc, Some(live), SelectionDirection::Directionless);
        Ok(())
    }
    fn remove_range(vm: &mut Vm, this: ObjRef, range: ObjRef) -> JsResult<()> {
        let doc = document_of(vm, this)?;
        let live = ranges::live_range(vm, range);
        let cur = current(vm, doc).0;
        match (live, cur) {
            (Some(l), Some(c)) if l.ptr_eq(&c) => {
                set_range(vm, doc, None, SelectionDirection::Directionless);
                Ok(())
            }
            _ => Err(rt::dom_exception(
                vm,
                "NotFoundError",
                "The given range isn't in document.",
            )),
        }
    }
    fn remove_all_ranges(vm: &mut Vm, this: ObjRef) -> JsResult<()> {
        let doc = document_of(vm, this)?;
        if current(vm, doc).0.is_some() {
            set_range(vm, doc, None, SelectionDirection::Directionless);
        }
        Ok(())
    }
    fn empty(vm: &mut Vm, this: ObjRef) -> JsResult<()> {
        Self::remove_all_ranges(vm, this)
    }
    fn get_composed_ranges(
        vm: &mut Vm,
        this: ObjRef,
        _options: ShadowRootOrGetComposedRangesOptions,
        _shadow_roots: Vec<NodeId>,
    ) -> JsResult<Vec<ObjRef>> {
        let doc = document_of(vm, this)?;
        Ok(match bounds(vm, doc) {
            Some(b) => vec![ranges::new_static_range(vm, b)],
            None => Vec::new(),
        })
    }
    fn collapse(vm: &mut Vm, this: ObjRef, node: Option<NodeId>, offset: u32) -> JsResult<()> {
        let doc = document_of(vm, this)?;
        let Some(node) = node else {
            return Self::remove_all_ranges(vm, this);
        };
        check_point(vm, node, offset)?;
        if !in_document(vm, doc, node) {
            return Ok(());
        }
        collapse_at(vm, doc, BoundaryPoint::new(node, offset));
        Ok(())
    }
    fn set_position(vm: &mut Vm, this: ObjRef, node: Option<NodeId>, offset: u32) -> JsResult<()> {
        Self::collapse(vm, this, node, offset)
    }
    fn collapse_to_start(vm: &mut Vm, this: ObjRef) -> JsResult<()> {
        let doc = document_of(vm, this)?;
        match bounds(vm, doc) {
            Some(b) => {
                collapse_at(vm, doc, b.start);
                Ok(())
            }
            None => Err(rt::dom_exception(
                vm,
                "InvalidStateError",
                "There is no selection to collapse.",
            )),
        }
    }
    fn collapse_to_end(vm: &mut Vm, this: ObjRef) -> JsResult<()> {
        let doc = document_of(vm, this)?;
        match bounds(vm, doc) {
            Some(b) => {
                collapse_at(vm, doc, b.end);
                Ok(())
            }
            None => Err(rt::dom_exception(
                vm,
                "InvalidStateError",
                "There is no selection to collapse.",
            )),
        }
    }
    fn extend(vm: &mut Vm, this: ObjRef, node: NodeId, offset: u32) -> JsResult<()> {
        let doc = document_of(vm, this)?;
        if !in_document(vm, doc, node) {
            return Ok(());
        }
        let Some(b) = bounds(vm, doc) else {
            return Err(rt::dom_exception(
                vm,
                "InvalidStateError",
                "This Selection object doesn't have any Ranges.",
            ));
        };
        check_point(vm, node, offset)?;
        let anchor = with_dom(vm, |d| d.selection(doc).and_then(|s| s.anchor())).unwrap_or(b.start);
        let focus = BoundaryPoint::new(node, offset);
        let (nb, dir) = with_dom(vm, |d| {
            if d.root(node) != d.root(b.start.node) {
                (
                    RangeBounds::collapsed_at(focus),
                    SelectionDirection::Forwards,
                )
            } else if d.compare_points(anchor, focus) != Ordering::Greater {
                (
                    RangeBounds {
                        start: anchor,
                        end: focus,
                    },
                    SelectionDirection::Forwards,
                )
            } else {
                (
                    RangeBounds {
                        start: focus,
                        end: anchor,
                    },
                    SelectionDirection::Backwards,
                )
            }
        });
        set_new_range(vm, doc, nb, dir);
        Ok(())
    }
    fn set_base_and_extent(
        vm: &mut Vm,
        this: ObjRef,
        anchor_node: NodeId,
        anchor_offset: u32,
        focus_node: NodeId,
        focus_offset: u32,
    ) -> JsResult<()> {
        let doc = document_of(vm, this)?;
        check_point(vm, anchor_node, anchor_offset)?;
        check_point(vm, focus_node, focus_offset)?;
        if !in_document(vm, doc, anchor_node) || !in_document(vm, doc, focus_node) {
            return Ok(());
        }
        let anchor = BoundaryPoint::new(anchor_node, anchor_offset);
        let focus = BoundaryPoint::new(focus_node, focus_offset);
        let (nb, dir) = with_dom(vm, |d| {
            if d.root(anchor_node) != d.root(focus_node) {
                (
                    RangeBounds::collapsed_at(focus),
                    SelectionDirection::Forwards,
                )
            } else if d.compare_points(anchor, focus) != Ordering::Greater {
                (
                    RangeBounds {
                        start: anchor,
                        end: focus,
                    },
                    SelectionDirection::Forwards,
                )
            } else {
                (
                    RangeBounds {
                        start: focus,
                        end: anchor,
                    },
                    SelectionDirection::Backwards,
                )
            }
        });
        set_new_range(vm, doc, nb, dir);
        Ok(())
    }
    fn select_all_children(vm: &mut Vm, this: ObjRef, node: NodeId) -> JsResult<()> {
        let doc = document_of(vm, this)?;
        if with_dom(vm, |d| d.node_type(node) == NodeType::DocumentType) {
            return Err(rt::dom_exception(
                vm,
                "InvalidNodeTypeError",
                "The node provided is a DocumentType.",
            ));
        }
        if !in_document(vm, doc, node) {
            return Ok(());
        }
        let n = with_dom(vm, |d| d.child_count(node) as u32);
        set_new_range(
            vm,
            doc,
            RangeBounds {
                start: BoundaryPoint::new(node, 0),
                end: BoundaryPoint::new(node, n),
            },
            SelectionDirection::Forwards,
        );
        Ok(())
    }
    fn modify(
        vm: &mut Vm,
        this: ObjRef,
        alter: Option<String>,
        direction: Option<String>,
        granularity: Option<String>,
    ) -> JsResult<()> {
        let doc = document_of(vm, this)?;
        let alter = alter.unwrap_or_default().to_ascii_lowercase();
        let direction = direction.unwrap_or_default().to_ascii_lowercase();
        let granularity = granularity.unwrap_or_default().to_ascii_lowercase();
        let extend = match alter.as_str() {
            "move" => false,
            "extend" => true,
            _ => return Ok(()),
        };
        let forward = match direction.as_str() {
            "forward" | "right" => true,
            "backward" | "left" => false,
            _ => return Ok(()),
        };
        let word = match granularity.as_str() {
            "character" => false,
            "word" => true,
            _ => return Ok(()),
        };
        let (Some(anchor), Some(focus)) = with_dom(vm, |d| {
            d.selection(doc)
                .map_or((None, None), |s| (s.anchor(), s.focus()))
        }) else {
            return Ok(());
        };
        let new_focus = with_dom(vm, |d| move_point(d, focus, forward, word));
        if extend {
            let (nb, dir) = with_dom(vm, |d| {
                if d.compare_points(anchor, new_focus) != Ordering::Greater {
                    (
                        RangeBounds {
                            start: anchor,
                            end: new_focus,
                        },
                        SelectionDirection::Forwards,
                    )
                } else {
                    (
                        RangeBounds {
                            start: new_focus,
                            end: anchor,
                        },
                        SelectionDirection::Backwards,
                    )
                }
            });
            set_new_range(vm, doc, nb, dir);
        } else {
            collapse_at(vm, doc, new_focus);
        }
        Ok(())
    }
    fn delete_from_document(vm: &mut Vm, this: ObjRef) -> JsResult<()> {
        let doc = document_of(vm, this)?;
        if let Some(live) = current(vm, doc).0 {
            ranges::delete_contents(vm, &live)?;
        }
        Ok(())
    }
    fn contains_node(
        vm: &mut Vm,
        this: ObjRef,
        node: NodeId,
        allow_partial_containment: bool,
    ) -> JsResult<bool> {
        let doc = document_of(vm, this)?;
        let Some(b) = bounds(vm, doc) else {
            return Ok(false);
        };
        Ok(with_dom(vm, |d| {
            if !d.contains(node) || d.root(node) != doc || d.root(b.start.node) != doc {
                return false;
            }
            let first = BoundaryPoint::new(node, 0);
            let last = BoundaryPoint::new(node, d.node_length(node));
            if allow_partial_containment {
                d.compare_points(b.start, last) != Ordering::Greater
                    && d.compare_points(b.end, first) != Ordering::Less
            } else {
                d.compare_points(b.start, first) != Ordering::Greater
                    && d.compare_points(b.end, last) != Ordering::Less
            }
        }))
    }
    fn stringifier(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        let doc = document_of(vm, this)?;
        let Some(b) = bounds(vm, doc) else {
            return Ok(String::new());
        };
        // Inert text is not selectable: it is left out.
        let inert = with_dom(vm, |d| {
            let root = d.root(b.start.node);
            d.contains(root)
                && d.descendants(root).any(|n| {
                    d.character_data(n).is_some()
                        && (n == b.start.node || n == b.end.node || ranges::contains_node(d, &b, n))
                        && d.is_inert(n)
                })
        });
        if inert {
            return Ok(with_dom(vm, |d| {
                ranges::range_text_where(d, &b, |n| !d.is_inert(n))
            }));
        }
        // The rendered text when laid out (line breaks between blocks), as
        // browsers do; the range's text otherwise.
        if let Some(h) = crate::view::host_of(vm) {
            let env = env(vm);
            let d = env.dom.borrow();
            if let Some(t) = h.selection_text(&d, doc)
                && !t.is_empty()
            {
                return Ok(t);
            }
        }
        Ok(with_dom(vm, |d| ranges::range_text(d, &b)))
    }
}
