//! `Node`, the `ParentNode` / `ChildNode` / `NonElementParentNode` mixins,
//! `DocumentFragment` and `DocumentType`.
//!
//! <https://dom.spec.whatwg.org/#interface-node>

use rustomium_dom::{Dom, NodeData, NodeId, NodeType};

use crate::Imp;
use crate::generated::{
    DocumentFragmentMethods, DocumentTypeMethods, NodeMethods, dicts, unions::NodeOrDomString,
};
use crate::rt::{self, JsResult, ObjRef, Vm};
use crate::state::env;

/// Runs `f` with the DOM borrowed.
pub fn with_dom<R>(vm: &Vm, f: impl FnOnce(&Dom) -> R) -> R {
    let e = env(vm);
    let d = e.dom.borrow();
    f(&d)
}

/// Runs `f` with the DOM borrowed mutably.
pub fn with_dom_mut<R>(vm: &Vm, f: impl FnOnce(&mut Dom) -> R) -> R {
    let e = env(vm);
    let mut d = e.dom.borrow_mut();
    f(&mut d)
}

/// Whether `id` is an HTML element in an HTML document.
pub fn is_html_element_in_html_doc(dom: &Dom, id: NodeId) -> bool {
    dom.element(id)
        .is_some_and(|e| e.namespace == Some(rustomium_dom::Namespace::Html))
        && dom.is_html_document(dom.node_document(id))
}

fn node_name(dom: &Dom, id: NodeId) -> String {
    match dom.data(id) {
        NodeData::Element(e) => {
            let q = e.qualified_name();
            if is_html_element_in_html_doc(dom, id) {
                q.to_ascii_uppercase()
            } else {
                q
            }
        }
        NodeData::Attr(a) => a.qualified_name(),
        NodeData::Text(_) => "#text".into(),
        NodeData::ProcessingInstruction { target, .. } => target.to_string(),
        NodeData::Comment(_) => "#comment".into(),
        NodeData::Document(_) => "#document".into(),
        NodeData::DocumentType { name, .. } => name.to_string(),
        NodeData::DocumentFragment { .. } => "#document-fragment".into(),
    }
}

/// The value of an Attr node or the data of a character data node.
pub fn node_value(dom: &Dom, id: NodeId) -> Option<String> {
    match dom.data(id) {
        NodeData::Attr(_) => dom.attr_value(id),
        _ => dom.character_data(id).map(str::to_owned),
    }
}

/// Sets an Attr node's value (through its owner element if any).
pub fn set_attr_value(vm: &mut Vm, attr: NodeId, value: &str) {
    let (owner, ns, local) = with_dom(vm, |dom| match dom.data(attr) {
        NodeData::Attr(a) => (a.owner, a.namespace.clone(), a.local_name.to_string()),
        _ => (None, None, String::new()),
    });
    match owner {
        Some(el) => crate::dom::attrs::set_value_ns(vm, el, ns, None, &local, value),
        None => with_dom_mut(vm, |dom| {
            if let NodeData::Attr(a) = dom.data_mut(attr) {
                a.value = value.to_owned();
            }
        }),
    }
}

/// "String replace all" with `text` within `parent`.
pub fn string_replace_all(vm: &mut Vm, parent: NodeId, text: &str) {
    let removed: Vec<NodeId> = with_dom(vm, |dom| dom.children(parent).collect());
    let added = if text.is_empty() {
        None
    } else {
        Some(with_dom_mut(vm, |dom| {
            let doc = dom.node_document(parent);
            dom.create_text(doc, text)
        }))
    };
    crate::dom::mutation::replace_all(vm, added, parent, removed);
}

fn is_inclusive_descendant(dom: &Dom, node: NodeId, of: NodeId) -> bool {
    dom.is_inclusive_ancestor(of, node)
}

/// Converts `(Node or DOMString)...` into a single node.
///
/// <https://dom.spec.whatwg.org/#converting-nodes-into-a-node>
pub fn convert_nodes(vm: &mut Vm, doc: NodeId, nodes: Vec<NodeOrDomString>) -> JsResult<NodeId> {
    let mut ids = Vec::with_capacity(nodes.len());
    for n in nodes {
        ids.push(match n {
            NodeOrDomString::Node(id) => id,
            NodeOrDomString::DomString(s) => with_dom_mut(vm, |dom| dom.create_text(doc, &s)),
        });
    }
    if ids.len() == 1 {
        return Ok(ids[0]);
    }
    let frag = with_dom_mut(vm, |dom| dom.create_document_fragment(doc));
    for id in ids {
        crate::dom::mutation::append(vm, id, frag)?;
    }
    Ok(frag)
}

fn nodes_contain(nodes: &[NodeOrDomString], id: NodeId) -> bool {
    nodes
        .iter()
        .any(|n| matches!(n, NodeOrDomString::Node(x) if *x == id))
}

/// `ChildNode.before()`.
pub fn before(vm: &mut Vm, this: NodeId, nodes: Vec<NodeOrDomString>) -> JsResult<()> {
    let Some(parent) = with_dom(vm, |d| d.parent(this)) else {
        return Ok(());
    };
    let mut viable = with_dom(vm, |d| d.previous_sibling(this));
    while let Some(v) = viable {
        if !nodes_contain(&nodes, v) {
            break;
        }
        viable = with_dom(vm, |d| d.previous_sibling(v));
    }
    let doc = with_dom(vm, |d| d.node_document(this));
    let node = convert_nodes(vm, doc, nodes)?;
    let reference = with_dom(vm, |d| match viable {
        None => d.first_child(parent),
        Some(v) => d.next_sibling(v),
    });
    crate::dom::mutation::pre_insert(vm, node, parent, reference)?;
    Ok(())
}

/// `ChildNode.after()`.
pub fn after(vm: &mut Vm, this: NodeId, nodes: Vec<NodeOrDomString>) -> JsResult<()> {
    let Some(parent) = with_dom(vm, |d| d.parent(this)) else {
        return Ok(());
    };
    let mut viable = with_dom(vm, |d| d.next_sibling(this));
    while let Some(v) = viable {
        if !nodes_contain(&nodes, v) {
            break;
        }
        viable = with_dom(vm, |d| d.next_sibling(v));
    }
    let doc = with_dom(vm, |d| d.node_document(this));
    let node = convert_nodes(vm, doc, nodes)?;
    crate::dom::mutation::pre_insert(vm, node, parent, viable)?;
    Ok(())
}

/// `ChildNode.replaceWith()`.
pub fn replace_with(vm: &mut Vm, this: NodeId, nodes: Vec<NodeOrDomString>) -> JsResult<()> {
    let Some(parent) = with_dom(vm, |d| d.parent(this)) else {
        return Ok(());
    };
    let mut viable = with_dom(vm, |d| d.next_sibling(this));
    while let Some(v) = viable {
        if !nodes_contain(&nodes, v) {
            break;
        }
        viable = with_dom(vm, |d| d.next_sibling(v));
    }
    let doc = with_dom(vm, |d| d.node_document(this));
    let node = convert_nodes(vm, doc, nodes)?;
    if with_dom(vm, |d| d.parent(this)) == Some(parent) {
        crate::dom::mutation::replace(vm, node, this, parent)?;
    } else {
        crate::dom::mutation::pre_insert(vm, node, parent, viable)?;
    }
    Ok(())
}

/// `ChildNode.remove()`.
pub fn remove(vm: &mut Vm, this: NodeId) -> JsResult<()> {
    if with_dom(vm, |d| d.parent(this)).is_some() {
        crate::dom::mutation::remove(vm, this);
    }
    Ok(())
}

/// `ParentNode.prepend()`.
pub fn prepend(vm: &mut Vm, this: NodeId, nodes: Vec<NodeOrDomString>) -> JsResult<()> {
    let doc = owner_doc_of(vm, this);
    let node = convert_nodes(vm, doc, nodes)?;
    let first = with_dom(vm, |d| d.first_child(this));
    crate::dom::mutation::pre_insert(vm, node, this, first)?;
    Ok(())
}

/// `ParentNode.append()`.
pub fn append(vm: &mut Vm, this: NodeId, nodes: Vec<NodeOrDomString>) -> JsResult<()> {
    let doc = owner_doc_of(vm, this);
    let node = convert_nodes(vm, doc, nodes)?;
    crate::dom::mutation::append(vm, node, this)?;
    Ok(())
}

/// `ParentNode.replaceChildren()`.
pub fn replace_children(vm: &mut Vm, this: NodeId, nodes: Vec<NodeOrDomString>) -> JsResult<()> {
    let doc = owner_doc_of(vm, this);
    let node = convert_nodes(vm, doc, nodes)?;
    let valid = with_dom(vm, |d| d.ensure_pre_insert_validity(node, this, None));
    if let Err(e) = valid {
        return Err(rt::dom_error(vm, e));
    }
    let removed: Vec<NodeId> = with_dom(vm, |dom| dom.children(this).collect());
    crate::dom::mutation::replace_all(vm, Some(node), this, removed);
    Ok(())
}

/// The document that new nodes for `this` belong to.
pub fn owner_doc_of(vm: &Vm, this: NodeId) -> NodeId {
    with_dom(vm, |d| d.node_document(this))
}

/// `ParentNode.children`.
pub fn children(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
    let v = rt::wrap::cached(vm, this, "children", |vm| {
        Ok(rt::Value::Object(
            crate::dom::collections::new_html_collection(
                vm,
                crate::dom::collections::CollectionKind::Children(this),
            ),
        ))
    })?;
    rt::conv::object(vm, &v)
}

/// `ParentNode.firstElementChild`.
pub fn first_element_child(vm: &Vm, this: NodeId) -> Option<NodeId> {
    with_dom(vm, |d| d.element_children(this).next())
}

/// `ParentNode.lastElementChild`.
pub fn last_element_child(vm: &Vm, this: NodeId) -> Option<NodeId> {
    with_dom(vm, |d| {
        d.children(this).rev().find(|&c| d.element(c).is_some())
    })
}

/// `ParentNode.childElementCount`.
pub fn child_element_count(vm: &Vm, this: NodeId) -> u32 {
    with_dom(vm, |d| d.element_children(this).count() as u32)
}

/// `NonDocumentTypeChildNode.previousElementSibling`.
pub fn previous_element_sibling(vm: &Vm, this: NodeId) -> Option<NodeId> {
    with_dom(vm, |d| {
        let mut cur = d.previous_sibling(this);
        while let Some(c) = cur {
            if d.element(c).is_some() {
                return Some(c);
            }
            cur = d.previous_sibling(c);
        }
        None
    })
}

/// `NonDocumentTypeChildNode.nextElementSibling`.
pub fn next_element_sibling(vm: &Vm, this: NodeId) -> Option<NodeId> {
    with_dom(vm, |d| {
        let mut cur = d.next_sibling(this);
        while let Some(c) = cur {
            if d.element(c).is_some() {
                return Some(c);
            }
            cur = d.next_sibling(c);
        }
        None
    })
}

/// `NonElementParentNode.getElementById()`.
pub fn get_element_by_id(vm: &Vm, this: NodeId, id: &str) -> Option<NodeId> {
    if id.is_empty() {
        return None;
    }
    let env = env(vm);
    let dom = env.dom.borrow();
    if dom.node_type(this) != NodeType::Document {
        return dom
            .descendants(this)
            .skip(1)
            .find(|&n| dom.element(n).is_some() && dom.get_attribute(n, "id") == Some(id));
    }
    // Documents: an id map rebuilt only when the DOM changed, so repeated
    // lookups are not quadratic.
    let version = dom.version();
    let mut cache = env.id_cache.borrow_mut();
    let valid = matches!(&*cache, Some((v, root, _)) if *v == version && *root == this);
    if !valid {
        let mut map = std::collections::HashMap::new();
        for n in dom.descendants(this) {
            if let Some(e) = dom.element(n)
                && let Some(v) = e.attribute("id")
                && !v.is_empty()
            {
                map.entry(v.to_owned()).or_insert(n);
            }
        }
        *cache = Some((version, this, map));
    }
    cache.as_ref().and_then(|(_, _, m)| m.get(id).copied())
}

fn is_equal_node(dom: &Dom, a: NodeId, b: NodeId) -> bool {
    let mut work = vec![(a, b)];
    while let Some((a, b)) = work.pop() {
        let ok = match (dom.data(a), dom.data(b)) {
            (
                NodeData::DocumentType {
                    name: n1,
                    public_id: p1,
                    system_id: s1,
                },
                NodeData::DocumentType {
                    name: n2,
                    public_id: p2,
                    system_id: s2,
                },
            ) => n1 == n2 && p1 == p2 && s1 == s2,
            (NodeData::Element(e1), NodeData::Element(e2)) => {
                e1.namespace == e2.namespace
                    && e1.prefix == e2.prefix
                    && e1.local_name == e2.local_name
                    && e1.attributes.len() == e2.attributes.len()
                    && e1.attributes.iter().all(|x| {
                        e2.attributes.iter().any(|y| {
                            x.namespace == y.namespace
                                && x.local_name == y.local_name
                                && x.value == y.value
                        })
                    })
            }
            (NodeData::Attr(x), NodeData::Attr(y)) => {
                x.namespace == y.namespace
                    && x.local_name == y.local_name
                    && dom.attr_value(a) == dom.attr_value(b)
            }
            (
                NodeData::ProcessingInstruction {
                    target: t1,
                    data: d1,
                },
                NodeData::ProcessingInstruction {
                    target: t2,
                    data: d2,
                },
            ) => t1 == t2 && d1 == d2,
            (NodeData::Text(x), NodeData::Text(y))
            | (NodeData::Comment(x), NodeData::Comment(y)) => x == y,
            (NodeData::Document(_), NodeData::Document(_))
            | (NodeData::DocumentFragment { .. }, NodeData::DocumentFragment { .. }) => true,
            _ => false,
        };
        if !ok {
            return false;
        }
        let ca: Vec<NodeId> = dom.children(a).collect();
        let cb: Vec<NodeId> = dom.children(b).collect();
        if ca.len() != cb.len() {
            return false;
        }
        work.extend(ca.into_iter().zip(cb));
    }
    true
}

const DISCONNECTED: u16 = 0x01;
const PRECEDING: u16 = 0x02;
const FOLLOWING: u16 = 0x04;
const CONTAINS: u16 = 0x08;
const CONTAINED_BY: u16 = 0x10;
const IMPLEMENTATION_SPECIFIC: u16 = 0x20;

/// `compareDocumentPosition()`.
///
/// <https://dom.spec.whatwg.org/#dom-node-comparedocumentposition>
pub fn compare_document_position(dom: &Dom, this: NodeId, other: NodeId) -> u16 {
    if this == other {
        return 0;
    }
    let mut node1 = other;
    let mut node2 = this;
    let mut attr1 = None;
    let mut attr2 = None;
    let owner = |n: NodeId| match dom.data(n) {
        NodeData::Attr(a) => Some(a.owner),
        _ => None,
    };
    if let Some(o) = owner(node1) {
        attr1 = Some(node1);
        node1 = o.unwrap_or(node1);
    }
    if let Some(o) = owner(node2) {
        attr2 = Some(node2);
        node2 = o.unwrap_or(node2);
        if let Some(a1) = attr1
            && node1 == node2
            && owner(a1).flatten().is_some()
        {
            // Both attributes of the same element: order by attribute list.
            let pos = |attr: NodeId| -> Option<usize> {
                let NodeData::Attr(a) = dom.data(attr) else {
                    return None;
                };
                dom.element(node2)?
                    .attributes
                    .iter()
                    .position(|x| x.namespace == a.namespace && x.local_name == a.local_name)
            };
            if let (Some(p1), Some(p2)) = (pos(a1), pos(this)) {
                if p1 < p2 {
                    return IMPLEMENTATION_SPECIFIC | PRECEDING;
                }
                return IMPLEMENTATION_SPECIFIC | FOLLOWING;
            }
        }
    }
    let attr1_owned = attr1.is_some_and(|a| owner(a).flatten().is_some());
    let attr2_owned = attr2.is_some_and(|a| owner(a).flatten().is_some());
    let node1_valid = attr1.is_none() || attr1_owned;
    let node2_valid = attr2.is_none() || attr2_owned;
    if !node1_valid || !node2_valid || dom.root(node1) != dom.root(node2) {
        let (x, y) = (other.index(), this.index());
        return DISCONNECTED | IMPLEMENTATION_SPECIFIC | if x < y { PRECEDING } else { FOLLOWING };
    }
    if (dom.ancestors(node2).any(|a| a == node1) && attr1.is_none())
        || (node1 == node2 && attr2.is_some())
    {
        return CONTAINS | PRECEDING;
    }
    if (dom.ancestors(node1).any(|a| a == node2) && attr2.is_none())
        || (node1 == node2 && attr1.is_some())
    {
        return CONTAINED_BY | FOLLOWING;
    }
    if precedes(dom, node1, node2) {
        PRECEDING
    } else {
        FOLLOWING
    }
}

/// Whether `a` precedes `b` in tree order (same tree).
pub fn precedes(dom: &Dom, a: NodeId, b: NodeId) -> bool {
    let pa: Vec<NodeId> = std::iter::once(a).chain(dom.ancestors(a)).collect();
    let pb: Vec<NodeId> = std::iter::once(b).chain(dom.ancestors(b)).collect();
    let (mut i, mut j) = (pa.len(), pb.len());
    while i > 0 && j > 0 && pa[i - 1] == pb[j - 1] {
        i -= 1;
        j -= 1;
    }
    if i == 0 {
        return true; // a is an ancestor of b
    }
    if j == 0 {
        return false;
    }
    // pa[i-1] and pb[j-1] are siblings.
    let (x, y) = (pa[i - 1], pb[j - 1]);
    let mut cur = dom.next_sibling(x);
    while let Some(c) = cur {
        if c == y {
            return true;
        }
        cur = dom.next_sibling(c);
    }
    false
}

fn ns_url(ns: &Option<rustomium_dom::Namespace>) -> Option<String> {
    ns.as_ref().map(|n| n.url().to_owned())
}

/// The element used by the namespace lookup algorithms for `node`.
fn lookup_element(dom: &Dom, node: NodeId) -> Option<NodeId> {
    match dom.data(node) {
        NodeData::Element(_) => Some(node),
        NodeData::Document(_) => dom.document_element(node),
        NodeData::DocumentType { .. } | NodeData::DocumentFragment { .. } => None,
        NodeData::Attr(a) => a.owner,
        _ => dom.parent_element(node),
    }
}

/// "Locate a namespace" for `prefix`.
pub fn locate_namespace(dom: &Dom, node: NodeId, prefix: Option<&str>) -> Option<String> {
    let mut el = lookup_element(dom, node)?;
    loop {
        let e = dom.element(el)?;
        if prefix == Some("xml") {
            return Some(rustomium_dom::Namespace::Xml.url().to_owned());
        }
        if prefix == Some("xmlns") {
            return Some(rustomium_dom::Namespace::Xmlns.url().to_owned());
        }
        if e.namespace.is_some() && e.prefix.as_deref() == prefix {
            return ns_url(&e.namespace);
        }
        let xmlns = Some(rustomium_dom::Namespace::Xmlns);
        for a in &e.attributes {
            let hit = match prefix {
                Some(p) => {
                    a.namespace == xmlns
                        && a.prefix.as_deref() == Some("xmlns")
                        && &*a.local_name == p
                }
                None => a.namespace == xmlns && a.prefix.is_none() && &*a.local_name == "xmlns",
            };
            if hit {
                return if a.value.is_empty() {
                    None
                } else {
                    Some(a.value.clone())
                };
            }
        }
        el = dom.parent_element(el)?;
    }
}

/// "Locate a namespace prefix" for `namespace`.
fn locate_prefix(dom: &Dom, el: NodeId, namespace: &str) -> Option<String> {
    let mut cur = Some(el);
    while let Some(c) = cur {
        let e = dom.element(c)?;
        if e.namespace.as_ref().map(|n| n.url()) == Some(namespace)
            && let Some(p) = &e.prefix
        {
            return Some(p.to_string());
        }
        for a in &e.attributes {
            if a.prefix.as_deref() == Some("xmlns") && a.value == namespace {
                return Some(a.local_name.to_string());
            }
        }
        cur = dom.parent_element(c);
    }
    None
}

impl NodeMethods for Imp {
    fn node_type(vm: &mut Vm, this: NodeId) -> JsResult<u16> {
        Ok(with_dom(vm, |d| d.node_type(this) as u16))
    }
    fn node_name(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(with_dom(vm, |d| node_name(d, this)))
    }
    fn base_uri(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        let doc = owner_doc_of(vm, this);
        Ok(crate::dom::document::document_base_url(vm, doc))
    }
    fn is_connected(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        Ok(with_dom(vm, |d| d.is_connected(this)))
    }
    fn owner_document(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(with_dom(vm, |d| {
            (d.node_type(this) != NodeType::Document).then(|| d.node_document(this))
        }))
    }
    fn parent_node(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(with_dom(vm, |d| d.parent(this)))
    }
    fn parent_element(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(with_dom(vm, |d| d.parent_element(this)))
    }
    fn child_nodes(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        let v = rt::wrap::cached(vm, this, "childNodes", |vm| {
            Ok(rt::Value::Object(crate::dom::collections::new_node_list(
                vm,
                crate::dom::collections::ListKind::ChildNodes(this),
            )))
        })?;
        rt::conv::object(vm, &v)
    }
    fn first_child(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(with_dom(vm, |d| d.first_child(this)))
    }
    fn last_child(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(with_dom(vm, |d| d.last_child(this)))
    }
    fn previous_sibling(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(with_dom(vm, |d| d.previous_sibling(this)))
    }
    fn next_sibling(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(with_dom(vm, |d| d.next_sibling(this)))
    }
    fn node_value(vm: &mut Vm, this: NodeId) -> JsResult<Option<String>> {
        Ok(with_dom(vm, |d| node_value(d, this)))
    }
    fn set_node_value(vm: &mut Vm, this: NodeId, value: Option<String>) -> JsResult<()> {
        let value = value.unwrap_or_default();
        match with_dom(vm, |d| d.node_type(this)) {
            NodeType::Attribute => set_attr_value(vm, this, &value),
            NodeType::Text | NodeType::Comment | NodeType::ProcessingInstruction => {
                crate::dom::chardata::replace_data(vm, this, 0, u32::MAX, &value)?;
            }
            _ => {}
        }
        Ok(())
    }
    fn text_content(vm: &mut Vm, this: NodeId) -> JsResult<Option<String>> {
        Ok(with_dom(vm, |d| d.text_content(this)))
    }
    fn set_text_content(vm: &mut Vm, this: NodeId, value: Option<String>) -> JsResult<()> {
        let value = value.unwrap_or_default();
        match with_dom(vm, |d| d.node_type(this)) {
            NodeType::DocumentFragment | NodeType::Element => string_replace_all(vm, this, &value),
            NodeType::Attribute => set_attr_value(vm, this, &value),
            NodeType::Text | NodeType::Comment | NodeType::ProcessingInstruction => {
                crate::dom::chardata::replace_data(vm, this, 0, u32::MAX, &value)?;
            }
            _ => {}
        }
        Ok(())
    }
    fn get_root_node(
        vm: &mut Vm,
        this: NodeId,
        options: dicts::GetRootNodeOptions,
    ) -> JsResult<NodeId> {
        Ok(crate::dom::shadow::get_root_node(
            vm,
            this,
            options.composed,
        ))
    }
    fn has_child_nodes(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        Ok(with_dom(vm, |d| d.has_children(this)))
    }
    fn normalize(vm: &mut Vm, this: NodeId) -> JsResult<()> {
        let texts: Vec<NodeId> = with_dom(vm, |d| {
            d.descendants(this)
                .filter(|&n| matches!(d.data(n), NodeData::Text(_)))
                .collect()
        });
        for node in texts {
            let alive = with_dom(vm, |d| d.contains(node) && d.parent(node).is_some());
            if !alive && with_dom(vm, |d| d.parent(node).is_none()) && node != this {
                continue;
            }
            let len = with_dom(vm, |d| d.character_data(node).map_or(0, str::len));
            if len == 0 {
                crate::dom::mutation::remove(vm, node);
                continue;
            }
            // Concatenate the following contiguous exclusive Text nodes.
            let mut data = String::new();
            let mut cur = with_dom(vm, |d| d.next_sibling(node));
            let mut to_remove = Vec::new();
            while let Some(c) = cur {
                match with_dom(vm, |d| match d.data(c) {
                    NodeData::Text(t) => Some(t.clone()),
                    _ => None,
                }) {
                    Some(t) => {
                        data.push_str(&t);
                        to_remove.push(c);
                        cur = with_dom(vm, |d| d.next_sibling(c));
                    }
                    None => break,
                }
            }
            if !data.is_empty() {
                let len16 = with_dom(vm, |d| {
                    d.character_data(node)
                        .map_or(0, |s| s.encode_utf16().count())
                });
                crate::dom::chardata::replace_data(vm, node, len16 as u32, 0, &data)?;
            }
            // Live ranges move into `node` as each sibling is merged.
            let mut length = with_dom(vm, |d| {
                d.character_data(node)
                    .map_or(0, |s| s.encode_utf16().count() as u32)
                    .saturating_sub(rustomium_dom::utf16_len(&data))
            });
            for &r in &to_remove {
                with_dom_mut(vm, |d| d.merge_text_ranges(node, r, length));
                length += with_dom(vm, |d| d.node_length(r));
            }
            for r in to_remove {
                crate::dom::mutation::remove(vm, r);
            }
        }
        Ok(())
    }
    fn clone_node(vm: &mut Vm, this: NodeId, subtree: bool) -> JsResult<NodeId> {
        if with_dom(vm, |d| d.is_shadow_root(this)) {
            return Err(rt::dom_exception(
                vm,
                "NotSupportedError",
                "ShadowRoot nodes are not clonable.",
            ));
        }
        let copy = with_dom_mut(vm, |d| d.clone_node(this, subtree));
        // A cloned about:blank document keeps the computed base URL.
        if with_dom(vm, |d| d.document_data(this).is_some()) {
            let base = crate::dom::document::document_base_url(vm, this);
            with_dom_mut(vm, |d| {
                if let Some(data) = d.document_data_mut(copy)
                    && data.url.as_deref().is_none_or(|u| u.starts_with("about:"))
                {
                    data.fallback_base_url = Some(base.into());
                }
            });
        }
        crate::dom::custom_elements::after_clone(vm, copy);
        Ok(copy)
    }
    fn is_equal_node(vm: &mut Vm, this: NodeId, other_node: Option<NodeId>) -> JsResult<bool> {
        Ok(match other_node {
            Some(o) => with_dom(vm, |d| is_equal_node(d, this, o)),
            None => false,
        })
    }
    fn is_same_node(_vm: &mut Vm, this: NodeId, other_node: Option<NodeId>) -> JsResult<bool> {
        Ok(other_node == Some(this))
    }
    fn compare_document_position(vm: &mut Vm, this: NodeId, other: NodeId) -> JsResult<u16> {
        Ok(with_dom(vm, |d| compare_document_position(d, this, other)))
    }
    fn contains(vm: &mut Vm, this: NodeId, other: Option<NodeId>) -> JsResult<bool> {
        Ok(other.is_some_and(|o| with_dom(vm, |d| is_inclusive_descendant(d, o, this))))
    }
    fn lookup_prefix(
        vm: &mut Vm,
        this: NodeId,
        namespace: Option<String>,
    ) -> JsResult<Option<String>> {
        let Some(ns) = namespace.filter(|n| !n.is_empty()) else {
            return Ok(None);
        };
        Ok(with_dom(vm, |d| {
            let el = lookup_element(d, this)?;
            locate_prefix(d, el, &ns)
        }))
    }
    fn lookup_namespace_uri(
        vm: &mut Vm,
        this: NodeId,
        prefix: Option<String>,
    ) -> JsResult<Option<String>> {
        let prefix = prefix.filter(|p| !p.is_empty());
        Ok(with_dom(vm, |d| {
            locate_namespace(d, this, prefix.as_deref())
        }))
    }
    fn is_default_namespace(
        vm: &mut Vm,
        this: NodeId,
        namespace: Option<String>,
    ) -> JsResult<bool> {
        let ns = namespace.filter(|n| !n.is_empty());
        Ok(with_dom(vm, |d| locate_namespace(d, this, None)) == ns)
    }
    fn insert_before(
        vm: &mut Vm,
        this: NodeId,
        node: NodeId,
        child: Option<NodeId>,
    ) -> JsResult<NodeId> {
        crate::dom::mutation::pre_insert(vm, node, this, child)
    }
    fn append_child(vm: &mut Vm, this: NodeId, node: NodeId) -> JsResult<NodeId> {
        crate::dom::mutation::append(vm, node, this)
    }
    fn replace_child(vm: &mut Vm, this: NodeId, node: NodeId, child: NodeId) -> JsResult<NodeId> {
        crate::dom::mutation::replace(vm, node, child, this)
    }
    fn remove_child(vm: &mut Vm, this: NodeId, child: NodeId) -> JsResult<NodeId> {
        if with_dom(vm, |d| d.parent(child)) != Some(this) {
            return Err(rt::dom_exception(
                vm,
                "NotFoundError",
                "The node to be removed is not a child of this node.",
            ));
        }
        crate::dom::mutation::remove(vm, child);
        Ok(child)
    }
}

impl DocumentFragmentMethods for Imp {
    fn children(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        children(vm, this)
    }
    fn first_element_child(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(first_element_child(vm, this))
    }
    fn last_element_child(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(last_element_child(vm, this))
    }
    fn child_element_count(vm: &mut Vm, this: NodeId) -> JsResult<u32> {
        Ok(child_element_count(vm, this))
    }
    fn get_element_by_id(
        vm: &mut Vm,
        this: NodeId,
        element_id: String,
    ) -> JsResult<Option<NodeId>> {
        Ok(get_element_by_id(vm, this, &element_id))
    }
    fn prepend(vm: &mut Vm, this: NodeId, nodes: Vec<NodeOrDomString>) -> JsResult<()> {
        prepend(vm, this, nodes)
    }
    fn append(vm: &mut Vm, this: NodeId, nodes: Vec<NodeOrDomString>) -> JsResult<()> {
        append(vm, this, nodes)
    }
    fn replace_children(vm: &mut Vm, this: NodeId, nodes: Vec<NodeOrDomString>) -> JsResult<()> {
        replace_children(vm, this, nodes)
    }
    fn query_selector(vm: &mut Vm, this: NodeId, selectors: String) -> JsResult<Option<NodeId>> {
        crate::dom::selectors::query_selector(vm, this, &selectors)
    }
    fn query_selector_all(vm: &mut Vm, this: NodeId, selectors: String) -> JsResult<ObjRef> {
        crate::dom::selectors::query_selector_all(vm, this, &selectors)
    }
    fn constructor(vm: &mut Vm, proto: ObjRef) -> JsResult<ObjRef> {
        let doc = crate::dom::window::current_document(vm)?;
        let id = with_dom_mut(vm, |d| d.create_document_fragment(doc));
        Ok(rt::wrap::wrap_node_with_proto(vm, id, proto))
    }
}

impl DocumentTypeMethods for Imp {
    fn name(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(with_dom(vm, |d| match d.data(this) {
            NodeData::DocumentType { name, .. } => name.to_string(),
            _ => String::new(),
        }))
    }
    fn public_id(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(with_dom(vm, |d| match d.data(this) {
            NodeData::DocumentType { public_id, .. } => public_id.to_string(),
            _ => String::new(),
        }))
    }
    fn system_id(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(with_dom(vm, |d| match d.data(this) {
            NodeData::DocumentType { system_id, .. } => system_id.to_string(),
            _ => String::new(),
        }))
    }
    fn before(vm: &mut Vm, this: NodeId, nodes: Vec<NodeOrDomString>) -> JsResult<()> {
        before(vm, this, nodes)
    }
    fn after(vm: &mut Vm, this: NodeId, nodes: Vec<NodeOrDomString>) -> JsResult<()> {
        after(vm, this, nodes)
    }
    fn replace_with(vm: &mut Vm, this: NodeId, nodes: Vec<NodeOrDomString>) -> JsResult<()> {
        replace_with(vm, this, nodes)
    }
    fn remove(vm: &mut Vm, this: NodeId) -> JsResult<()> {
        remove(vm, this)
    }
}
