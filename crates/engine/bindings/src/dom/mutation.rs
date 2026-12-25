//! Tree mutations from scripts: the DOM algorithms (`rustomium_dom`) plus
//! mutation observer records and script-element insertion hooks.
//!
//! <https://dom.spec.whatwg.org/#mutation-algorithms>

use rustomium_dom::{Dom, Namespace, NodeData, NodeId, NodeType};

use crate::dom::mutation_observer as mo;
use crate::dom::node::{with_dom, with_dom_mut};
use crate::rt::{self, JsResult, Vm};
use crate::state::env;

/// Nodes inserted by `node` (its children if it is a fragment).
fn nodes_of(vm: &Vm, node: NodeId) -> Vec<NodeId> {
    with_dom(vm, |d| {
        if d.node_type(node) == NodeType::DocumentFragment {
            d.children(node).collect()
        } else {
            vec![node]
        }
    })
}

/// Shadow DOM and custom element steps after `nodes` were inserted into
/// `parent` (slot assignment, `connectedCallback`, upgrades).
fn shadow_and_custom_after_insert(vm: &mut Vm, parent: NodeId, nodes: &[NodeId]) {
    crate::dom::shadow::children_changed(vm, parent, nodes, &[]);
    crate::dom::custom_elements::after_insert(vm, nodes);
    crate::dom::custom_elements::forms_changed(vm, nodes);
}

/// Adoption steps for nodes moved into `parent`'s document.
fn adopt_steps(vm: &mut Vm, nodes: &[(NodeId, NodeId)]) {
    for &(n, old) in nodes {
        let new = with_dom(vm, |d| d.node_document(n));
        crate::dom::custom_elements::adopted(vm, n, old, new);
    }
}

fn documents_of(vm: &Vm, nodes: &[NodeId]) -> Vec<(NodeId, NodeId)> {
    with_dom(vm, |d| {
        nodes.iter().map(|&n| (n, d.node_document(n))).collect()
    })
}

/// Whether `n` is an HTML or SVG `script` element.
pub(crate) fn is_script(d: &Dom, n: NodeId) -> bool {
    d.element(n).is_some_and(|e| {
        &*e.local_name == "script" && matches!(e.namespace, Some(Namespace::Html | Namespace::Svg))
    })
}

/// A script that was inserted without a source, and without text, runs once
/// it gets one: `local` was not there before.
/// <https://html.spec.whatwg.org/#script-processing-model>
pub(crate) fn script_source_set(vm: &mut Vm, el: NodeId, local: &str) {
    let waits = with_dom(vm, |d| {
        is_script(d, el)
            && (local == "href") != d.is_html_element(el, "script")
            && d.is_connected(el)
    });
    if waits && let Some(h) = env(vm).hooks() {
        // (Errors in scripts are reported, not thrown.)
        let _ = h.script_connected(vm, el);
    }
}

/// Runs insertion steps for connected `script` elements among `nodes`
/// (and media elements' `<source>` insertion steps).
fn after_insert(vm: &mut Vm, nodes: &[NodeId]) -> JsResult<()> {
    let moving = env(vm).state.borrow().moving_nodes;
    crate::csp::nodes_inserted(vm, nodes);
    crate::media::nodes_inserted(vm, nodes);
    for &n in nodes {
        if with_dom(vm, |d| d.contains(n) && d.is_connected(n)) {
            crate::frames::connect_frames_in(vm, n);
        }
    }
    let mut sheets = Vec::new();
    let scripts: Vec<NodeId> = with_dom(vm, |d| {
        let mut out = Vec::new();
        for &n in nodes {
            if !d.contains(n) || !d.is_connected(n) {
                continue;
            }
            // A script that was inserted empty runs once it has some text.
            // (`moveBefore()` runs none.)
            if !moving
                && let Some(p) = d.parent(n)
                && is_script(d, p)
                && !out.contains(&p)
            {
                out.push(p);
            }
            for x in d.descendants(n) {
                if is_script(d, x) {
                    out.push(x);
                } else if d.is_html_element(x, "link") || d.is_html_element(x, "style") {
                    sheets.push(x);
                }
            }
        }
        out
    });
    if !sheets.is_empty() {
        env(vm).state.borrow_mut().scripted_sheets.extend(sheets);
    }
    if scripts.is_empty() {
        return Ok(());
    }
    crate::trusted_types::scripts_changed(vm, nodes);
    if let Some(h) = env(vm).hooks() {
        for s in scripts {
            h.script_connected(vm, s)?;
        }
    }
    Ok(())
}

/// Removes `node` from its old parent (queuing a record) before it is
/// inserted elsewhere.
fn detach_for_insert(vm: &mut Vm, node: NodeId) {
    if with_dom(vm, |d| d.node_type(node) == NodeType::DocumentFragment) {
        return;
    }
    if with_dom(vm, |d| d.parent(node)).is_some() {
        remove(vm, node);
    }
}

/// "Pre-insert" `node` into `parent` before `child`.
pub fn pre_insert(
    vm: &mut Vm,
    node: NodeId,
    parent: NodeId,
    child: Option<NodeId>,
) -> JsResult<NodeId> {
    if let Err(e) = with_dom(vm, |d| d.ensure_pre_insert_validity(node, parent, child)) {
        return Err(rt::dom_error(vm, e));
    }
    let mut reference = child;
    if reference == Some(node) {
        reference = with_dom(vm, |d| d.next_sibling(node));
    }
    insert(vm, node, parent, reference);
    Ok(node)
}

/// `moveBefore(node, child)` on `parent`
/// (<https://dom.spec.whatwg.org/#dom-parentnode-movebefore>): the "move"
/// validity checks, then an insert. The move is not state-preserving yet
/// (the node is removed and inserted, as with `insertBefore()`), which is
/// what pages fall back to without `moveBefore()`.
pub fn move_before(
    vm: &mut Vm,
    node: NodeId,
    parent: NodeId,
    child: Option<NodeId>,
) -> JsResult<()> {
    let check = with_dom(vm, |d| {
        let hierarchy = Err("HierarchyRequestError");
        if d.shadow_including_root(parent) != d.shadow_including_root(node)
            || d.is_host_including_inclusive_ancestor(node, parent)
        {
            return hierarchy;
        }
        if let Some(c) = child
            && d.parent(c) != Some(parent)
        {
            return Err("NotFoundError");
        }
        let node_type = d.node_type(node);
        if !matches!(
            node_type,
            NodeType::Element
                | NodeType::Text
                | NodeType::Comment
                | NodeType::ProcessingInstruction
        ) {
            return hierarchy;
        }
        let parent_is_document = d.node_type(parent) == NodeType::Document;
        if node_type == NodeType::Text && parent_is_document {
            return hierarchy;
        }
        if parent_is_document && node_type == NodeType::Element {
            let doctype = |n: NodeId| d.node_type(n) == NodeType::DocumentType;
            let has_element = d
                .children(parent)
                .any(|c| d.node_type(c) == NodeType::Element);
            let doctype_after = child.is_some_and(|c| {
                let mut cur = d.next_sibling(c);
                while let Some(n) = cur {
                    if doctype(n) {
                        return true;
                    }
                    cur = d.next_sibling(n);
                }
                false
            });
            if has_element || child.is_some_and(doctype) || doctype_after {
                return hierarchy;
            }
        }
        Ok(())
    });
    if let Err(name) = check {
        let message = if name == "NotFoundError" {
            "The node before which the new node is to be inserted is not a child of this node."
        } else {
            "The new child element cannot be moved here."
        };
        return Err(rt::dom_exception(vm, name, message));
    }
    let mut reference = child;
    if reference == Some(node) {
        reference = with_dom(vm, |d| d.next_sibling(node));
    }
    let env = env(vm);
    let outer = std::mem::replace(&mut env.state.borrow_mut().moving_nodes, true);
    insert(vm, node, parent, reference);
    env.state.borrow_mut().moving_nodes = outer;
    Ok(())
}

/// Appends `node` to `parent` (with validity checks).
pub fn append(vm: &mut Vm, node: NodeId, parent: NodeId) -> JsResult<NodeId> {
    pre_insert(vm, node, parent, None)
}

/// The "insert" algorithm (validity already checked).
pub fn insert(vm: &mut Vm, node: NodeId, parent: NodeId, reference: Option<NodeId>) {
    let nodes = nodes_of(vm, node);
    let is_fragment = with_dom(vm, |d| d.node_type(node) == NodeType::DocumentFragment);
    if is_fragment && !nodes.is_empty() {
        mo::queue_tree_record(vm, node, &[], &nodes, None, None);
    }
    detach_for_insert(vm, node);
    let prev = with_dom(vm, |d| match reference {
        Some(r) => d.previous_sibling(r),
        None => d.last_child(parent),
    });
    let docs = documents_of(vm, &nodes);
    // Children taken out of a connected fragment (a shadow root) are
    // disconnected first.
    let fragment_connected = is_fragment && with_dom(vm, |d| d.is_connected(node));
    with_dom_mut(vm, |d| d.insert(node, parent, reference));
    if fragment_connected {
        for &n in &nodes {
            crate::dom::custom_elements::after_remove(vm, n);
        }
    }
    adopt_steps(vm, &docs);
    if !nodes.is_empty() {
        mo::queue_tree_record(vm, parent, &nodes, &[], prev, reference);
    }
    shadow_and_custom_after_insert(vm, parent, &nodes);
    // Script insertion steps run after the tree is updated; errors in
    // scripts are reported, not thrown.
    if let Err(oxide_js::vm::Throw::Halt(_)) = after_insert(vm, &nodes) {
        // Halts propagate through the next JS boundary.
    }
}

/// `replaceChild(node, child)` on `parent`. Returns `child`.
pub fn replace(vm: &mut Vm, node: NodeId, child: NodeId, parent: NodeId) -> JsResult<NodeId> {
    // Validity (shares the DOM crate's checks by performing them on a
    // dry run: `replace_child` validates before mutating).
    let check = with_dom(vm, |d| {
        if !matches!(
            d.node_type(parent),
            NodeType::Document | NodeType::DocumentFragment | NodeType::Element
        ) {
            return Err(rustomium_dom::DomException::HierarchyRequestError);
        }
        if d.is_host_including_inclusive_ancestor(node, parent) {
            return Err(rustomium_dom::DomException::HierarchyRequestError);
        }
        if d.parent(child) != Some(parent) {
            return Err(rustomium_dom::DomException::NotFoundError);
        }
        Ok(())
    });
    if let Err(e) = check {
        return Err(rt::dom_error(vm, e));
    }
    let nodes = nodes_of(vm, node);
    let next = with_dom(vm, |d| {
        let n = d.next_sibling(child);
        if n == Some(node) {
            d.next_sibling(node)
        } else {
            n
        }
    });
    let prev = with_dom(vm, |d| {
        let p = d.previous_sibling(child);
        if p == Some(node) {
            d.previous_sibling(node)
        } else {
            p
        }
    });
    let old_parent_of_node = with_dom(vm, |d| d.parent(node));
    let node_prev_next = with_dom(vm, |d| (d.previous_sibling(node), d.next_sibling(node)));
    let docs = documents_of(vm, &nodes);
    let child_was_connected = with_dom(vm, |d| d.is_connected(child));
    let r = with_dom_mut(vm, |d| d.replace_child(parent, node, child));
    if let Err(e) = r {
        return Err(rt::dom_error(vm, e));
    }
    if node != child && child_was_connected {
        crate::dom::custom_elements::after_remove(vm, child);
    }
    if let Some(op) = old_parent_of_node
        && op != parent
    {
        crate::dom::shadow::children_changed(vm, op, &[], &[node]);
    }
    adopt_steps(vm, &docs);
    if let Some(op) = old_parent_of_node {
        mo::queue_tree_record(vm, op, &[], &[node], node_prev_next.0, node_prev_next.1);
    }
    let removed: Vec<NodeId> = if node == child {
        Vec::new()
    } else {
        vec![child]
    };
    mo::queue_tree_record(vm, parent, &nodes, &removed, prev, next);
    crate::dom::shadow::children_changed(vm, parent, &nodes, &removed);
    crate::dom::custom_elements::after_insert(vm, &nodes);
    crate::dom::custom_elements::forms_changed(vm, &nodes);
    crate::dom::custom_elements::forms_changed(vm, &[child]);
    let _ = after_insert(vm, &nodes);
    Ok(child)
}

/// The "remove" algorithm.
pub fn remove(vm: &mut Vm, node: NodeId) {
    let Some(parent) = with_dom(vm, |d| d.parent(node)) else {
        return;
    };
    let (prev, next) = with_dom(vm, |d| (d.previous_sibling(node), d.next_sibling(node)));
    mo::add_transient_observers(vm, parent, node);
    let was_connected = with_dom(vm, |d| d.is_connected(node));
    with_dom_mut(vm, |d| d.remove(node));
    mo::queue_tree_record(vm, parent, &[], &[node], prev, next);
    crate::dom::shadow::children_changed(vm, parent, &[], &[node]);
    if was_connected {
        crate::dom::custom_elements::after_remove(vm, node);
        crate::frames::disconnect_frames(vm);
        crate::media::connected_changed(vm);
    }
    crate::dom::custom_elements::forms_changed(vm, &[node]);
}

/// "Replace all" children of `parent` with `node` (or nothing).
pub fn replace_all(vm: &mut Vm, node: Option<NodeId>, parent: NodeId, removed: Vec<NodeId>) {
    let added = node.map(|n| nodes_of(vm, n)).unwrap_or_default();
    if let Some(n) = node
        && with_dom(vm, |d| d.node_type(n) == NodeType::DocumentFragment)
        && !added.is_empty()
    {
        mo::queue_tree_record(vm, n, &[], &added, None, None);
    }
    if let Some(n) = node
        && with_dom(vm, |d| d.parent(n)) != Some(parent)
    {
        detach_for_insert(vm, n);
    }
    for &r in &removed {
        mo::add_transient_observers(vm, parent, r);
    }
    let connected = with_dom(vm, |d| d.is_connected(parent));
    let docs = documents_of(vm, &added);
    with_dom_mut(vm, |d| d.replace_all(node, parent));
    adopt_steps(vm, &docs);
    if !added.is_empty() || !removed.is_empty() {
        mo::queue_tree_record(vm, parent, &added, &removed, None, None);
    }
    if connected {
        for &r in &removed {
            crate::dom::custom_elements::after_remove(vm, r);
        }
        if !removed.is_empty() {
            crate::media::connected_changed(vm);
        }
    }
    crate::dom::shadow::children_changed(vm, parent, &added, &removed);
    crate::dom::custom_elements::after_insert(vm, &added);
    crate::dom::custom_elements::forms_changed(vm, &removed);
    crate::dom::custom_elements::forms_changed(vm, &added);
    let _ = after_insert(vm, &added);
}

/// Whether `node` is a Text node.
pub fn is_text(vm: &Vm, node: NodeId) -> bool {
    with_dom(vm, |d| matches!(d.data(node), NodeData::Text(_)))
}
