//! Shadow DOM bindings: `attachShadow()`, `ShadowRoot`, `HTMLSlotElement`,
//! slot change signalling, `getRootNode({composed})` and the shadow-aware
//! event path used by dispatch (retargeting, `composedPath()`).
//!
//! <https://dom.spec.whatwg.org/#shadow-trees>

use rustomium_dom::{
    NodeData, NodeId, NodeType, ShadowRootData, ShadowRootMode, SlotAssignmentMode,
};

use crate::Imp;
use crate::dom::node::{with_dom, with_dom_mut};
use crate::generated::{HTMLSlotElementMethods, ShadowRootMethods, dicts, enums, unions};
use crate::rt::{self, JsResult, ObjRef, Value, Vm};
use crate::state::env;

/// `Element.attachShadow(init)`.
///
/// <https://dom.spec.whatwg.org/#dom-element-attachshadow>
pub fn attach_shadow(vm: &mut Vm, el: NodeId, init: dicts::ShadowRootInit) -> JsResult<NodeId> {
    let valid = with_dom(vm, |d| d.valid_shadow_host(el));
    if !valid {
        return Err(rt::dom_exception(
            vm,
            "NotSupportedError",
            "This element does not support attachShadow",
        ));
    }
    let (is_custom_name, state) = with_dom(vm, |d| {
        (
            d.element(el)
                .is_some_and(|e| rustomium_dom::is_valid_custom_element_name(&e.local_name))
                || d.is_value(el).is_some(),
            d.custom_element_state(el),
        )
    });
    if is_custom_name && crate::dom::custom_elements::shadow_disabled(vm, el) {
        let _ = state;
        return Err(rt::dom_exception(
            vm,
            "NotSupportedError",
            "attachShadow() is disabled by disabledFeatures static field.",
        ));
    }
    let existing = with_dom(vm, |d| {
        d.shadow_root(el)
            .map(|r| (r, d.shadow_root_data(r).cloned()))
    });
    let mode = match init.mode {
        enums::ShadowRootMode::Open => ShadowRootMode::Open,
        enums::ShadowRootMode::Closed => ShadowRootMode::Closed,
    };
    if let Some((root, Some(data))) = existing {
        // A declarative shadow root of the same mode is reused (emptied).
        if data.declarative && data.mode == mode {
            let removed: Vec<NodeId> = with_dom(vm, |d| d.children(root).collect());
            crate::dom::mutation::replace_all(vm, None, root, removed);
            with_dom_mut(vm, |d| {
                if let Some(s) = d.shadow_root_data_mut(root) {
                    s.declarative = false;
                }
            });
            return Ok(root);
        }
        return Err(rt::dom_exception(
            vm,
            "NotSupportedError",
            "Shadow root cannot be created on a host which already hosts a shadow tree.",
        ));
    }
    let mut data = ShadowRootData::new(el, mode);
    data.delegates_focus = init.delegates_focus;
    data.clonable = init.clonable;
    data.serializable = init.serializable;
    data.slot_assignment = match init.slot_assignment {
        enums::SlotAssignmentMode::Manual => SlotAssignmentMode::Manual,
        enums::SlotAssignmentMode::Named => SlotAssignmentMode::Named,
    };
    data.available_to_element_internals = matches!(
        state,
        rustomium_dom::CustomElementState::Precustomized
            | rustomium_dom::CustomElementState::Custom
    );
    Ok(with_dom_mut(vm, |d| d.attach_shadow_root(el, data)))
}

/// `Element.shadowRoot` (open roots only).
pub fn shadow_root_of(vm: &Vm, el: NodeId) -> Option<NodeId> {
    with_dom(vm, |d| {
        let r = d.shadow_root(el)?;
        (d.shadow_root_data(r)?.mode == ShadowRootMode::Open).then_some(r)
    })
}

/// `Slottable.assignedSlot` (slots in open shadow roots only).
pub fn assigned_slot(vm: &Vm, node: NodeId) -> Option<NodeId> {
    with_dom(vm, |d| {
        if !d.has_shadow_roots() {
            return None;
        }
        let slot = d.find_slot(node, true)?;
        d.find_slottables(slot).contains(&node).then_some(slot)
    })
}

/// `Node.getRootNode(options)`.
pub fn get_root_node(vm: &Vm, node: NodeId, composed: bool) -> NodeId {
    with_dom(vm, |d| d.get_root_node(node, composed))
}

// ----------------------------------------------------------------------
// Slot change signalling
// ----------------------------------------------------------------------

/// Shadow roots whose slot assignment may change when `parent`'s children
/// change.
fn affected_roots(d: &rustomium_dom::Dom, parent: NodeId, nodes: &[NodeId]) -> Vec<NodeId> {
    let mut roots = Vec::new();
    if let Some(r) = d.shadow_root(parent) {
        roots.push(r);
    }
    if let Some(r) = d.containing_shadow_root(parent) {
        roots.push(r);
    }
    for &n in nodes {
        if d.contains(n)
            && let Some(r) = d.containing_shadow_root(n)
            && !roots.contains(&r)
        {
            roots.push(r);
        }
    }
    roots
}

/// Recomputes slot assignments after `parent`'s children changed
/// (`inserted` were added, `removed` taken out) and signals slot changes.
pub fn children_changed(vm: &mut Vm, parent: NodeId, inserted: &[NodeId], removed: &[NodeId]) {
    let changed = with_dom_mut(vm, |d| {
        if !d.has_shadow_roots() || !d.contains(parent) {
            return Vec::new();
        }
        let mut changed = Vec::new();
        // Slots that left a shadow tree.
        for &r in removed {
            if !d.contains(r) {
                continue;
            }
            for s in d.descendants(r).collect::<Vec<_>>() {
                if d.is_html_element(s, "slot") && d.clear_slot_assignment(s) {
                    changed.push(s);
                }
            }
        }
        for root in affected_roots(d, parent, inserted) {
            changed.extend(d.update_slot_assignment(root));
        }
        changed
    });
    signal_slot_changes(vm, changed);
}

/// Slot assignment updates after an attribute change (`slot` on a
/// slottable, `name` on a slot).
pub fn attribute_changed(vm: &mut Vm, el: NodeId, local: &str) {
    if local != "slot" && local != "name" {
        return;
    }
    let changed = with_dom_mut(vm, |d| {
        if !d.has_shadow_roots() || !d.contains(el) {
            return Vec::new();
        }
        let mut roots = Vec::new();
        if local == "slot"
            && let Some(p) = d.parent(el)
            && let Some(r) = d.shadow_root(p)
        {
            roots.push(r);
        }
        if local == "name"
            && d.is_html_element(el, "slot")
            && let Some(r) = d.containing_shadow_root(el)
        {
            roots.push(r);
        }
        let mut changed = Vec::new();
        for r in roots {
            changed.extend(d.update_slot_assignment(r));
        }
        changed
    });
    signal_slot_changes(vm, changed);
}

/// "Signal a slot change": `slotchange` events fire at the slots in a
/// microtask.
fn signal_slot_changes(vm: &mut Vm, slots: Vec<NodeId>) {
    if slots.is_empty() {
        return;
    }
    let env = env(vm);
    let schedule = {
        let mut st = env.custom.borrow_mut();
        for s in slots {
            if !st.signal_slots.contains(&s) {
                st.signal_slots.push(s);
            }
        }
        !std::mem::replace(&mut st.slot_microtask, true)
    };
    if schedule {
        let f = vm.new_native_with_slots(
            "signalSlots",
            0,
            |vm, _c| {
                fire_slot_changes(vm);
                Ok(Value::Undefined)
            },
            false,
            Vec::new(),
        );
        vm.enqueue_job(oxide_js::vm::vm::Job::Callback {
            f: Value::Object(f),
            args: Vec::new(),
        });
    }
}

fn fire_slot_changes(vm: &mut Vm) {
    let slots = {
        let env = env(vm);
        let mut st = env.custom.borrow_mut();
        st.slot_microtask = false;
        std::mem::take(&mut st.signal_slots)
    };
    for s in slots {
        if !with_dom(vm, |d| d.contains(s)) {
            continue;
        }
        let target = rt::wrap_node(vm, s);
        let e = crate::dom::events::new_trusted_event(vm, "slotchange", true, false);
        if let Err(t) = crate::dom::events::dispatch(vm, target, e) {
            let _ = crate::dom::events::report_exception(vm, t);
        }
    }
}

// ----------------------------------------------------------------------
// Event paths
// ----------------------------------------------------------------------

/// One entry of an event path.
#[derive(Debug, Clone)]
pub struct PathItem {
    /// The invocation target.
    pub item: ObjRef,
    /// The shadow-adjusted target (`None` = null).
    pub target: Option<ObjRef>,
    /// The invocation target is a closed shadow root.
    pub root_closed: bool,
    /// Slot-in-closed-tree.
    pub slot_closed: bool,
    /// The event's `relatedTarget` retargeted against the invocation
    /// target.
    pub related: Value,
}

/// Retargets value `a` (a node, or any other event target) against `b`
/// (`None`: a target that is not a node).
///
/// <https://dom.spec.whatwg.org/#retarget>
pub fn retarget_value(vm: &mut Vm, a: &Value, b: Option<NodeId>) -> Value {
    let Some(mut n) = rt::wrap::node_of_value(vm, a) else {
        return a.clone();
    };
    let moved = with_dom(vm, |d| {
        if !d.contains(n) {
            return None;
        }
        let start = n;
        loop {
            let root = d.root(n);
            let Some(host) = d.shadow_host(root) else {
                break;
            };
            if b.is_some_and(|b| d.contains(b) && d.is_shadow_including_inclusive_ancestor(root, b))
            {
                break;
            }
            n = host;
        }
        (n != start).then_some(n)
    });
    match moved {
        Some(n) => Value::Object(rt::wrap_node(vm, n)),
        None => a.clone(),
    }
}

/// Builds the event path for dispatching `event_type` at `target`
/// (DOM §2.9 dispatch steps 5.4–5.13).
pub fn event_path(
    vm: &mut Vm,
    target: ObjRef,
    event_type: &str,
    composed: bool,
    related: &Value,
) -> Vec<PathItem> {
    let node = rt::wrap::node_of_value(vm, &Value::Object(target));
    let first_related = retarget_value(vm, related, node);
    let mut path = vec![PathItem {
        item: target,
        target: Some(target),
        root_closed: false,
        slot_closed: false,
        related: first_related,
    }];
    let Some(node) = node else {
        return path;
    };
    let related_node = rt::wrap::node_of_value(vm, related);
    let env = env(vm);
    // (node, shadow-adjusted target node or None, root_closed, slot_closed)
    let mut entries: Vec<(NodeId, Option<NodeId>, bool, bool)> = Vec::new();
    let mut window_last = None;
    {
        let dom = env.dom.borrow();
        if !dom.contains(node) {
            return path;
        }
        let closed_root = |n: NodeId| {
            dom.shadow_root_data(n)
                .is_some_and(|s| s.mode == ShadowRootMode::Closed)
        };
        path[0].root_closed = closed_root(node);
        let first_root = dom.root(node);
        let get_parent = |n: NodeId| -> Option<NodeId> {
            if let Some(host) = dom.shadow_host(n) {
                if !composed && n == first_root {
                    return None;
                }
                return Some(host);
            }
            if dom.has_shadow_roots()
                && let Some(s) = dom.assigned_slot(n)
            {
                return Some(s);
            }
            dom.parent(n)
        };
        let is_assigned = |n: NodeId| dom.has_shadow_roots() && dom.assigned_slot(n).is_some();
        let mut cur_target = node;
        let mut slottable = is_assigned(node).then_some(node);
        let mut slot_closed = false;
        let mut parent = get_parent(node);
        let mut last = node;
        while let Some(p) = parent {
            if slottable.is_some() {
                slottable = None;
                if dom.containing_shadow_root(p).is_some_and(closed_root) {
                    slot_closed = true;
                }
            }
            if is_assigned(p) {
                slottable = Some(p);
            }
            let target_root = dom.root(cur_target);
            if dom.is_shadow_including_inclusive_ancestor(target_root, p) {
                entries.push((p, None, closed_root(p), slot_closed));
            } else if related_node
                .filter(|&r| dom.contains(r))
                .is_some_and(|r| dom.retarget(r, p) == p)
            {
                // The path stops at the (retargeted) related target.
                last = p;
                window_last = None;
                break;
            } else {
                cur_target = p;
                entries.push((p, Some(p), closed_root(p), slot_closed));
            }
            last = p;
            parent = get_parent(p);
            slot_closed = false;
        }
        if parent.is_none() && dom.node_type(last) == NodeType::Document && event_type != "load" {
            window_last = Some(last);
        }
    }
    for (n, t, rc, sc) in entries {
        let w = rt::wrap_node(vm, n);
        vm.root(&Value::Object(w));
        let rel = retarget_value(vm, related, Some(n));
        path.push(PathItem {
            item: w,
            target: t.map(|_| w),
            root_closed: rc,
            slot_closed: sc,
            related: rel,
        });
    }
    if let Some(doc) = window_last
        && let Some(w) = crate::frames::window_for_document(&env, doc)
    {
        let rel = retarget_value(vm, related, None);
        path.push(PathItem {
            item: w.global,
            target: None,
            root_closed: false,
            slot_closed: false,
            related: rel,
        });
    }
    path
}

/// `Event.composedPath()` from the stored path, hiding closed shadow trees
/// the current target cannot see.
///
/// <https://dom.spec.whatwg.org/#dom-event-composedpath>
pub fn composed_path(path: &[Value], flags: &[(bool, bool)], current: &Value) -> Vec<ObjRef> {
    let Value::Object(cur) = current else {
        return Vec::new();
    };
    if path.is_empty() {
        return Vec::new();
    }
    let flag = |i: usize| flags.get(i).copied().unwrap_or((false, false));
    let mut out_front: Vec<ObjRef> = Vec::new();
    let mut out = vec![*cur];
    let mut cur_index = 0usize;
    let mut hidden: i32 = 0;
    let mut index = path.len() as isize - 1;
    while index >= 0 {
        let i = index as usize;
        if flag(i).0 {
            hidden += 1;
        }
        if matches!(path[i], Value::Object(o) if o == *cur) {
            cur_index = i;
            break;
        }
        if flag(i).1 {
            hidden -= 1;
        }
        index -= 1;
    }
    let (mut level, mut max) = (hidden, hidden);
    let mut index = cur_index as isize - 1;
    while index >= 0 {
        let i = index as usize;
        if flag(i).0 {
            level += 1;
        }
        if level <= max
            && let Value::Object(o) = path[i]
        {
            out_front.push(o);
        }
        if flag(i).1 {
            level -= 1;
            if level < max {
                max = level;
            }
        }
        index -= 1;
    }
    let (mut level, mut max) = (hidden, hidden);
    for (i, v) in path.iter().enumerate().skip(cur_index + 1) {
        if flag(i).1 {
            level += 1;
        }
        if level <= max
            && let Value::Object(o) = v
        {
            out.push(*o);
        }
        if flag(i).0 {
            level -= 1;
            if level < max {
                max = level;
            }
        }
    }
    out_front.reverse();
    out_front.extend(out);
    out_front
}

/// Whether a node target should be cleared after dispatch (its root is a
/// shadow root).
pub fn in_shadow_tree(vm: &Vm, target: &Value) -> bool {
    match rt::wrap::node_of_value(vm, target) {
        Some(n) => with_dom(vm, |d| d.contains(n) && d.in_shadow_tree(n)),
        None => false,
    }
}

// ----------------------------------------------------------------------
// ShadowRoot
// ----------------------------------------------------------------------

/// Prelude native `adoptSheets(documentOrShadowRoot, texts)`: sets the CSS
/// texts of `adoptedStyleSheets` for the style system.
pub(crate) fn n_adopt_sheets(vm: &mut Vm, c: &rt::CallCtx<'_>) -> JsResult<Value> {
    let Some(node) = rt::wrap::node_of_value(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let list = c.arg(1);
    let items = if list.is_object() {
        vm.iterate_to_list(&list)?
    } else {
        Vec::new()
    };
    let mut texts = Vec::new();
    for i in items {
        texts.push(vm.to_string(&i)?.to_rust_string());
    }
    with_dom_mut(vm, |d| d.set_adopted_style_sheets(node, texts));
    Ok(Value::Undefined)
}

fn root_data(vm: &Vm, this: NodeId) -> ShadowRootData {
    with_dom(vm, |d| {
        d.shadow_root_data(this)
            .cloned()
            .unwrap_or_else(|| ShadowRootData::new(this, ShadowRootMode::Open))
    })
}

impl ShadowRootMethods for Imp {
    fn mode(vm: &mut Vm, this: NodeId) -> JsResult<enums::ShadowRootMode> {
        Ok(match root_data(vm, this).mode {
            ShadowRootMode::Open => enums::ShadowRootMode::Open,
            ShadowRootMode::Closed => enums::ShadowRootMode::Closed,
        })
    }
    fn delegates_focus(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        Ok(root_data(vm, this).delegates_focus)
    }
    fn serializable(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        Ok(root_data(vm, this).serializable)
    }
    fn slot_assignment(vm: &mut Vm, this: NodeId) -> JsResult<enums::SlotAssignmentMode> {
        Ok(match root_data(vm, this).slot_assignment {
            SlotAssignmentMode::Manual => enums::SlotAssignmentMode::Manual,
            SlotAssignmentMode::Named => enums::SlotAssignmentMode::Named,
        })
    }
    fn clonable(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        Ok(root_data(vm, this).clonable)
    }
    fn host(vm: &mut Vm, this: NodeId) -> JsResult<NodeId> {
        Ok(root_data(vm, this).host)
    }
    fn inner_html(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(crate::dom::element::inner_html(vm, this))
    }
    fn set_inner_html(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        let host = root_data(vm, this).host;
        let frag = crate::dom::element::parse_fragment(vm, host, &value);
        let removed: Vec<NodeId> = with_dom(vm, |d| d.children(this).collect());
        crate::dom::mutation::replace_all(vm, Some(frag), this, removed);
        Ok(())
    }
    fn custom_element_registry(vm: &mut Vm, this: NodeId) -> JsResult<Option<ObjRef>> {
        let doc = with_dom(vm, |d| d.node_document(this));
        let env = env(vm);
        let Some(w) = crate::frames::window_for_document(&env, doc) else {
            return Ok(None);
        };
        Ok(Some(crate::dom::custom_elements::registry_for_global(
            vm, w.global,
        )))
    }
    fn active_element(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        let focused = env(vm).state.borrow().focused;
        Ok(focused.and_then(|f| {
            with_dom(vm, |d| {
                if !d.contains(f) {
                    return None;
                }
                let r = d.retarget(f, this);
                (d.root(r) == this).then_some(r)
            })
        }))
    }
    fn set_html_unsafe(
        vm: &mut Vm,
        this: NodeId,
        html: String,
        _options: dicts::SetHTMLUnsafeOptions,
    ) -> JsResult<()> {
        let host = root_data(vm, this).host;
        crate::dom::element::set_html_unsafe(vm, this, host, &html);
        Ok(())
    }
    fn get_html(vm: &mut Vm, this: NodeId, options: dicts::GetHTMLOptions) -> JsResult<String> {
        Ok(with_dom(vm, |d| {
            rustomium_dom::serialize_children_with_shadow_roots(
                d,
                this,
                options.serializable_shadow_roots,
                &options.shadow_roots,
            )
        }))
    }
}

// ----------------------------------------------------------------------
// HTMLSlotElement
// ----------------------------------------------------------------------

fn assigned(vm: &Vm, slot: NodeId, flatten: bool) -> Vec<NodeId> {
    with_dom(vm, |d| {
        if !d.has_shadow_roots() {
            return Vec::new();
        }
        if flatten {
            d.find_flattened_slottables(slot)
        } else if d.is_slot(slot) {
            d.find_slottables(slot)
        } else {
            Vec::new()
        }
    })
}

impl HTMLSlotElementMethods for Imp {
    fn name(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(rt::reflect::get_string(vm, this, "name"))
    }
    fn set_name(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        rt::reflect::set_string(vm, this, "name", &value)
    }
    fn assigned_nodes(
        vm: &mut Vm,
        this: NodeId,
        options: dicts::AssignedNodesOptions,
    ) -> JsResult<Vec<NodeId>> {
        Ok(assigned(vm, this, options.flatten))
    }
    fn assigned_elements(
        vm: &mut Vm,
        this: NodeId,
        options: dicts::AssignedNodesOptions,
    ) -> JsResult<Vec<NodeId>> {
        let nodes = assigned(vm, this, options.flatten);
        Ok(with_dom(vm, |d| {
            nodes
                .into_iter()
                .filter(|&n| matches!(d.data(n), NodeData::Element(_)))
                .collect()
        }))
    }
    fn assign(vm: &mut Vm, this: NodeId, nodes: Vec<unions::ElementOrText>) -> JsResult<()> {
        let mut list: Vec<NodeId> = Vec::new();
        for n in nodes {
            let id = match n {
                unions::ElementOrText::Element(e) => e,
                unions::ElementOrText::Text(t) => t,
            };
            if !list.contains(&id) {
                list.push(id);
            }
        }
        let root = with_dom_mut(vm, |d| {
            d.set_manually_assigned_nodes(this, list);
            d.containing_shadow_root(this)
        });
        // Assignment changes in every root a node may have been assigned in.
        let changed = with_dom_mut(vm, |d| {
            let mut roots: Vec<NodeId> = Vec::new();
            roots.extend(root);
            let all: Vec<NodeId> = d.manually_assigned_nodes(this);
            for n in all {
                if let Some(p) = d.parent(n)
                    && let Some(r) = d.shadow_root(p)
                    && !roots.contains(&r)
                {
                    roots.push(r);
                }
            }
            let mut changed = Vec::new();
            for r in roots {
                changed.extend(d.update_slot_assignment(r));
            }
            changed
        });
        signal_slot_changes(vm, changed);
        Ok(())
    }
}
