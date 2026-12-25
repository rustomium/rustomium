//! Attributes: the element attribute operations, `Attr` nodes and
//! `NamedNodeMap`.
//!
//! The element's attribute list (`ElementData::attributes`) is
//! authoritative. `Attr` nodes are created lazily and remembered in
//! `ElementData::attr_nodes`; when an attribute is removed its Attr node is
//! detached and keeps the last value.
//!
//! <https://dom.spec.whatwg.org/#interface-attr>

use rustomium_dom::{Attribute, Dom, Namespace, NodeData, NodeId};

use crate::Imp;
use crate::dom::mutation_observer as mo;
use crate::dom::node::{with_dom, with_dom_mut};
use crate::generated::{
    AttrMethods, NAMED_NODE_MAP_CLASS, NAMED_NODE_MAP_SPEC, NamedNodeMapMethods,
};
use crate::rt::{self, HostData, HostPayload, JsResult, ObjRef, ObjectKind, Value, Vm};

fn ns_str(ns: &Option<Namespace>) -> Option<String> {
    ns.as_ref().map(|n| n.url().to_owned())
}

/// The Attr node for attribute `index` of `el` (created on first use).
pub fn attr_node_at(dom: &mut Dom, el: NodeId, index: usize) -> Option<NodeId> {
    let e = dom.element(el)?;
    let a = e.attributes.get(index)?.clone();
    let existing = e.attr_nodes.iter().copied().find(|&n| match dom.data(n) {
        NodeData::Attr(x) => x.namespace == a.namespace && x.local_name == a.local_name,
        _ => false,
    });
    if let Some(n) = existing {
        // Keep the prefix in sync (setAttributeNS may change it).
        if let NodeData::Attr(x) = dom.data_mut(n) {
            x.prefix = a.prefix.clone();
        }
        return Some(n);
    }
    let doc = dom.node_document(el);
    let n = dom.create_attr(
        doc,
        a.namespace,
        a.prefix.as_deref(),
        &a.local_name,
        &a.value,
    );
    if let NodeData::Attr(x) = dom.data_mut(n) {
        x.owner = Some(el);
    }
    if let Some(e) = dom.element_mut(el) {
        e.attr_nodes.push(n);
    }
    Some(n)
}

/// Detaches the Attr node of the attribute `(ns, local)` (it keeps
/// `value`).
fn detach_attr_node(dom: &mut Dom, el: NodeId, ns: &Option<Namespace>, local: &str, value: &str) {
    let Some(e) = dom.element(el) else { return };
    let found = e.attr_nodes.iter().copied().find(|&n| match dom.data(n) {
        NodeData::Attr(x) => x.namespace == *ns && &*x.local_name == local,
        _ => false,
    });
    if let Some(n) = found {
        if let NodeData::Attr(x) = dom.data_mut(n) {
            x.owner = None;
            x.value = value.to_owned();
        }
        if let Some(e) = dom.element_mut(el) {
            e.attr_nodes.retain(|&m| m != n);
        }
    }
}

fn lower_if_html(dom: &Dom, el: NodeId, name: &str) -> String {
    if crate::dom::node::is_html_element_in_html_doc(dom, el) {
        name.to_ascii_lowercase()
    } else {
        name.to_owned()
    }
}

fn find_by_qname(dom: &Dom, el: NodeId, qname: &str) -> Option<usize> {
    dom.element(el)?
        .attributes
        .iter()
        .position(|a| a.qualified_name() == qname)
}

fn find_by_ns(dom: &Dom, el: NodeId, ns: &Option<Namespace>, local: &str) -> Option<usize> {
    dom.element(el)?
        .attributes
        .iter()
        .position(|a| a.namespace == *ns && &*a.local_name == local)
}

/// Runs the attribute change steps.
fn changed(vm: &mut Vm, el: NodeId, local: &str, ns: &Option<Namespace>, old: Option<&str>) {
    if ns.is_none() {
        crate::csp::attribute_changed(vm, el, local, false);
    }
    notify_changed(vm, el, local, ns, old);
}

/// Runs the attribute change steps that scripts can observe.
fn notify_changed(vm: &mut Vm, el: NodeId, local: &str, ns: &Option<Namespace>, old: Option<&str>) {
    mo::queue_attribute_record(vm, el, local, ns_str(ns).as_deref(), old);
    crate::dom::custom_elements::attribute_changed(vm, el, local, ns.as_ref(), old);
    if ns.is_none() {
        crate::dom::custom_elements::form_attribute_changed(vm, el, local, old);
        crate::aria::attribute_changed(el, local);
        crate::dom::shadow::attribute_changed(vm, el, local);
        crate::frames::frame_attribute_changed(vm, el, local);
        crate::media::attribute_changed(vm, el, local);
    }
    if old.is_none() && matches!(local, "src" | "href") {
        crate::dom::mutation::script_source_set(vm, el, local);
    }
    if ns.is_none() && local.len() > 2 && local.starts_with("on") {
        crate::dom::events::content_handler_changed(vm, el, &local[2..]);
    }
}

/// "Change" / "append": sets attribute `(ns, local)` with `prefix`.
pub fn set_value_ns(
    vm: &mut Vm,
    el: NodeId,
    ns: Option<Namespace>,
    prefix: Option<&str>,
    local: &str,
    value: &str,
) {
    let old = with_dom_mut(vm, |dom| {
        let i = find_by_ns(dom, el, &ns, local);
        let e = element_mut_for(dom, el, &ns, local)?;
        match i {
            Some(i) => Some(Some(std::mem::replace(
                &mut e.attributes[i].value,
                value.to_owned(),
            ))),
            None => {
                e.attributes.push(Attribute {
                    namespace: ns.clone(),
                    prefix: prefix.map(Into::into),
                    local_name: local.into(),
                    value: value.to_owned(),
                });
                Some(None)
            }
        }
    });
    if let Some(old) = old {
        changed(vm, el, local, &ns, old.as_deref());
    }
}

/// `setAttribute(name, value)` without validation (for reflection).
pub fn set_attribute_value(vm: &mut Vm, el: NodeId, name: &str, value: &str) {
    let (name, idx) = with_dom(vm, |dom| {
        let n = lower_if_html(dom, el, name);
        let i = find_by_qname(dom, el, &n);
        (n, i)
    });
    match idx {
        Some(i) => {
            let (ns, local, old) = with_dom_mut(vm, |dom| {
                let style = dom
                    .element(el)
                    .and_then(|e| e.attributes.get(i))
                    .is_some_and(|a| a.namespace.is_none() && &*a.local_name == "style");
                let e = if style {
                    dom.style_attribute_mut(el)
                } else {
                    dom.element_mut(el)
                };
                let Some(e) = e else {
                    return (None, String::new(), None);
                };
                let a = &mut e.attributes[i];
                let old = std::mem::replace(&mut a.value, value.to_owned());
                (a.namespace.clone(), a.local_name.to_string(), Some(old))
            });
            changed(vm, el, &local, &ns, old.as_deref());
        }
        None => set_value_ns(vm, el, None, None, &name, value),
    }
}

/// Sets the `style` attribute (in no namespace) to `value`, as the CSSOM
/// does: logged as a change of that attribute alone (see
/// [`Dom::style_attribute_mut`]).
pub fn set_style_value(vm: &mut Vm, el: NodeId, value: String) {
    let old = with_dom_mut(vm, |dom| {
        let i = find_by_ns(dom, el, &None, "style");
        let e = dom.style_attribute_mut(el)?;
        Some(match i {
            Some(i) => Some(std::mem::replace(&mut e.attributes[i].value, value)),
            None => {
                e.attributes.push(Attribute {
                    namespace: None,
                    prefix: None,
                    local_name: "style".into(),
                    value,
                });
                None
            }
        })
    });
    if let Some(old) = old {
        crate::csp::attribute_changed(vm, el, "style", true);
        notify_changed(vm, el, "style", &None, old.as_deref());
    }
}

/// Element data of `el`, mutably, for a change of attribute `(ns, local)`
/// (see [`Dom::style_attribute_mut`]).
fn element_mut_for<'a>(
    dom: &'a mut Dom,
    el: NodeId,
    ns: &Option<Namespace>,
    local: &str,
) -> Option<&'a mut rustomium_dom::ElementData> {
    if ns.is_none() && local == "style" {
        dom.style_attribute_mut(el)
    } else {
        dom.element_mut(el)
    }
}

/// Removes the attribute at `index`.
fn remove_at(vm: &mut Vm, el: NodeId, index: usize) -> Option<Attribute> {
    let removed = with_dom_mut(vm, |dom| {
        let a = dom.element(el)?.attributes.get(index)?;
        let (ns, local) = (a.namespace.clone(), a.local_name.clone());
        let a = element_mut_for(dom, el, &ns, &local)?
            .attributes
            .remove(index);
        detach_attr_node(dom, el, &a.namespace, &a.local_name, &a.value);
        if &*a.local_name == "disabled" && a.namespace.is_none() && dom.is_html_element(el, "link")
        {
            dom.set_link_enabled(el);
        }
        Some(a)
    })?;
    changed(
        vm,
        el,
        &removed.local_name,
        &removed.namespace,
        Some(&removed.value),
    );
    Some(removed)
}

/// `removeAttribute(name)`.
pub fn remove_attribute_by_name(vm: &mut Vm, el: NodeId, name: &str) {
    let idx = with_dom(vm, |dom| {
        let n = lower_if_html(dom, el, name);
        find_by_qname(dom, el, &n)
    });
    if let Some(i) = idx {
        remove_at(vm, el, i);
    }
}

/// `getAttribute(name)`.
pub fn get_attribute(vm: &Vm, el: NodeId, name: &str) -> Option<String> {
    with_dom(vm, |dom| {
        let n = lower_if_html(dom, el, name);
        let i = find_by_qname(dom, el, &n)?;
        Some(dom.element(el)?.attributes[i].value.clone())
    })
}

/// `getAttributeNS(namespace, localName)`.
pub fn get_attribute_ns(vm: &Vm, el: NodeId, ns: Option<String>, local: &str) -> Option<String> {
    let ns = ns
        .filter(|n| !n.is_empty())
        .map(|n| Namespace::from_url(&n));
    with_dom(vm, |dom| {
        let i = find_by_ns(dom, el, &ns, local)?;
        Some(dom.element(el)?.attributes[i].value.clone())
    })
}

/// `setAttribute(qualifiedName, value)`.
pub fn set_attribute(vm: &mut Vm, el: NodeId, name: &str, value: &str) -> JsResult<()> {
    if !crate::dom::names::valid_attribute_local_name(name) {
        return Err(rt::dom_exception(
            vm,
            "InvalidCharacterError",
            &format!("'{name}' is not a valid attribute name."),
        ));
    }
    if crate::trusted_types::may_be_sink(name) {
        let lower = with_dom(vm, |dom| lower_if_html(dom, el, name));
        if let Some(text) = crate::trusted_types::attribute_text(vm, el, &None, &lower, value)? {
            set_attribute_value(vm, el, name, &text);
            return Ok(());
        }
    }
    set_attribute_value(vm, el, name, value);
    Ok(())
}

/// `setAttributeNS(namespace, qualifiedName, value)`.
pub fn set_attribute_ns(
    vm: &mut Vm,
    el: NodeId,
    ns: Option<String>,
    qname: &str,
    value: &str,
) -> JsResult<()> {
    let (ns, prefix, local) = crate::dom::names::validate_and_extract(
        vm,
        ns,
        qname,
        crate::dom::names::NameContext::Attribute,
    )?;
    let trusted = crate::trusted_types::attribute_text(vm, el, &ns, &local, value)?;
    let value = trusted.as_deref().unwrap_or(value);
    set_value_ns(vm, el, ns, prefix.as_deref(), &local, value);
    Ok(())
}

/// `removeAttributeNS(namespace, localName)`.
pub fn remove_attribute_ns(vm: &mut Vm, el: NodeId, ns: Option<String>, local: &str) {
    let ns = ns
        .filter(|n| !n.is_empty())
        .map(|n| Namespace::from_url(&n));
    if let Some(i) = with_dom(vm, |dom| find_by_ns(dom, el, &ns, local)) {
        remove_at(vm, el, i);
    }
}

/// `toggleAttribute(qualifiedName, force)`.
pub fn toggle_attribute(
    vm: &mut Vm,
    el: NodeId,
    name: &str,
    force: Option<bool>,
) -> JsResult<bool> {
    if !crate::dom::names::valid_attribute_local_name(name) {
        return Err(rt::dom_exception(
            vm,
            "InvalidCharacterError",
            &format!("'{name}' is not a valid attribute name."),
        ));
    }
    let (name, idx) = with_dom(vm, |dom| {
        let n = lower_if_html(dom, el, name);
        let i = find_by_qname(dom, el, &n);
        (n, i)
    });
    match idx {
        None => {
            if force != Some(false) {
                set_value_ns(vm, el, None, None, &name, "");
                return Ok(true);
            }
            Ok(false)
        }
        Some(i) => {
            if force != Some(true) {
                remove_at(vm, el, i);
                return Ok(false);
            }
            Ok(true)
        }
    }
}

/// `getAttributeNode(qualifiedName)`.
pub fn get_attribute_node(vm: &mut Vm, el: NodeId, name: &str) -> Option<NodeId> {
    with_dom_mut(vm, |dom| {
        let n = lower_if_html(dom, el, name);
        let i = find_by_qname(dom, el, &n)?;
        attr_node_at(dom, el, i)
    })
}

/// `getAttributeNodeNS(namespace, localName)`.
pub fn get_attribute_node_ns(
    vm: &mut Vm,
    el: NodeId,
    ns: Option<String>,
    local: &str,
) -> Option<NodeId> {
    let ns = ns
        .filter(|n| !n.is_empty())
        .map(|n| Namespace::from_url(&n));
    with_dom_mut(vm, |dom| {
        let i = find_by_ns(dom, el, &ns, local)?;
        attr_node_at(dom, el, i)
    })
}

/// `setAttributeNode(attr)` / `setAttributeNodeNS(attr)`.
pub fn set_attribute_node(vm: &mut Vm, el: NodeId, attr: NodeId) -> JsResult<Option<NodeId>> {
    let info = with_dom(vm, |dom| match dom.data(attr) {
        NodeData::Attr(a) => Some((
            a.owner,
            a.namespace.clone(),
            a.prefix.clone(),
            a.local_name.to_string(),
        )),
        _ => None,
    });
    let Some((mut owner, ns, prefix, local)) = info else {
        return Err(vm.type_error("parameter is not of type 'Attr'."));
    };
    let mut value = with_dom(vm, |dom| dom.attr_value(attr).unwrap_or_default());
    let trusted = crate::trusted_types::attribute_text(vm, el, &ns, &local, &value)?;
    if let Some(text) = &trusted {
        // (The default policy may have put it elsewhere.)
        owner = with_dom(vm, |dom| match dom.data(attr) {
            NodeData::Attr(a) => a.owner,
            _ => None,
        });
        value.clone_from(text);
    }
    if let Some(o) = owner
        && o != el
    {
        return Err(rt::dom_exception(
            vm,
            "InUseAttributeError",
            "The attribute is in use by another element.",
        ));
    }
    if owner == Some(el) {
        return Ok(Some(attr));
    }
    let old_index = with_dom(vm, |dom| find_by_ns(dom, el, &ns, &local));
    let old_attr = match old_index {
        Some(i) => with_dom_mut(vm, |dom| attr_node_at(dom, el, i)),
        None => None,
    };
    let old_value = old_index.and_then(|i| {
        with_dom(vm, |dom| {
            dom.element(el).map(|e| e.attributes[i].value.clone())
        })
    });
    with_dom_mut(vm, |dom| {
        if let Some(i) = old_index {
            let old_val = dom
                .element(el)
                .map(|e| e.attributes[i].value.clone())
                .unwrap_or_default();
            detach_attr_node(dom, el, &ns, &local, &old_val);
            if let Some(e) = dom.element_mut(el) {
                e.attributes[i] = Attribute {
                    namespace: ns.clone(),
                    prefix: prefix.clone(),
                    local_name: local.as_str().into(),
                    value: value.clone(),
                };
            }
        } else if let Some(e) = dom.element_mut(el) {
            e.attributes.push(Attribute {
                namespace: ns.clone(),
                prefix: prefix.clone(),
                local_name: local.as_str().into(),
                value: value.clone(),
            });
        }
        if let NodeData::Attr(a) = dom.data_mut(attr) {
            a.owner = Some(el);
        }
        if let Some(e) = dom.element_mut(el) {
            e.attr_nodes.push(attr);
        }
        let doc = dom.node_document(el);
        if dom.node_document(attr) != doc {
            dom.adopt(attr, doc);
        }
    });
    changed(vm, el, &local, &ns, old_value.as_deref());
    Ok(old_attr)
}

/// `removeAttributeNode(attr)`.
pub fn remove_attribute_node(vm: &mut Vm, el: NodeId, attr: NodeId) -> JsResult<NodeId> {
    let idx = with_dom(vm, |dom| match dom.data(attr) {
        NodeData::Attr(a) if a.owner == Some(el) => {
            find_by_ns(dom, el, &a.namespace, &a.local_name)
        }
        _ => None,
    });
    let Some(i) = idx else {
        return Err(rt::dom_exception(
            vm,
            "NotFoundError",
            "The attribute is not owned by this element.",
        ));
    };
    remove_at(vm, el, i);
    Ok(attr)
}

impl AttrMethods for Imp {
    fn namespace_uri(vm: &mut Vm, this: NodeId) -> JsResult<Option<String>> {
        Ok(with_dom(vm, |d| match d.data(this) {
            NodeData::Attr(a) => ns_str(&a.namespace),
            _ => None,
        }))
    }
    fn prefix(vm: &mut Vm, this: NodeId) -> JsResult<Option<String>> {
        Ok(with_dom(vm, |d| match d.data(this) {
            NodeData::Attr(a) => a.prefix.as_deref().map(str::to_owned),
            _ => None,
        }))
    }
    fn local_name(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(with_dom(vm, |d| match d.data(this) {
            NodeData::Attr(a) => a.local_name.to_string(),
            _ => String::new(),
        }))
    }
    fn name(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(with_dom(vm, |d| match d.data(this) {
            NodeData::Attr(a) => a.qualified_name(),
            _ => String::new(),
        }))
    }
    fn value_(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(with_dom(vm, |d| d.attr_value(this).unwrap_or_default()))
    }
    fn set_value(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        crate::dom::node::set_attr_value(vm, this, &value)
    }
    fn owner_element(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(with_dom(vm, |d| match d.data(this) {
            NodeData::Attr(a) => a.owner,
            _ => None,
        }))
    }
    fn specified(_vm: &mut Vm, _this: NodeId) -> JsResult<bool> {
        Ok(true)
    }
}

/// Payload of `NamedNodeMap` objects: the element.
#[derive(Debug)]
pub struct NamedNodeMapData {
    element: NodeId,
}

impl HostPayload for NamedNodeMapData {
    fn externals(&self, report: &mut dyn FnMut(u64)) {
        report(self.element.to_bits());
    }
}

/// `Element.attributes` (`[SameObject]`).
pub fn named_node_map(vm: &mut Vm, el: NodeId) -> JsResult<ObjRef> {
    let v = rt::wrap::cached(vm, el, "attributes", |vm| {
        let proto = rt::interface_proto(vm, &NAMED_NODE_MAP_SPEC);
        let mut hd = HostData::new(&NAMED_NODE_MAP_CLASS);
        hd.payload = Some(Box::new(NamedNodeMapData { element: el }));
        Ok(Value::Object(vm.new_object_with(
            Some(proto),
            ObjectKind::Host(Box::new(hd)),
        )))
    })?;
    rt::conv::object(vm, &v)
}

fn map_element(vm: &mut Vm, this: ObjRef) -> JsResult<NodeId> {
    match vm
        .host_data(this)
        .and_then(|h| h.payload::<NamedNodeMapData>())
    {
        Some(d) => Ok(d.element),
        None => Err(vm.type_error("Illegal invocation")),
    }
}

impl NamedNodeMapMethods for Imp {
    fn length(vm: &mut Vm, this: ObjRef) -> JsResult<u32> {
        let el = map_element(vm, this)?;
        Ok(with_dom(vm, |d| {
            d.element(el).map_or(0, |e| e.attributes.len() as u32)
        }))
    }
    fn item(vm: &mut Vm, this: ObjRef, index: u32) -> JsResult<Option<NodeId>> {
        let el = map_element(vm, this)?;
        Ok(with_dom_mut(vm, |d| attr_node_at(d, el, index as usize)))
    }
    fn get_named_item(
        vm: &mut Vm,
        this: ObjRef,
        qualified_name: String,
    ) -> JsResult<Option<NodeId>> {
        let el = map_element(vm, this)?;
        Ok(get_attribute_node(vm, el, &qualified_name))
    }
    fn get_named_item_ns(
        vm: &mut Vm,
        this: ObjRef,
        namespace: Option<String>,
        local_name: String,
    ) -> JsResult<Option<NodeId>> {
        let el = map_element(vm, this)?;
        Ok(get_attribute_node_ns(vm, el, namespace, &local_name))
    }
    fn set_named_item(vm: &mut Vm, this: ObjRef, attr: NodeId) -> JsResult<Option<NodeId>> {
        let el = map_element(vm, this)?;
        set_attribute_node(vm, el, attr)
    }
    fn set_named_item_ns(vm: &mut Vm, this: ObjRef, attr: NodeId) -> JsResult<Option<NodeId>> {
        let el = map_element(vm, this)?;
        set_attribute_node(vm, el, attr)
    }
    fn remove_named_item(vm: &mut Vm, this: ObjRef, qualified_name: String) -> JsResult<NodeId> {
        let el = map_element(vm, this)?;
        match get_attribute_node(vm, el, &qualified_name) {
            Some(a) => remove_attribute_node(vm, el, a),
            None => Err(rt::dom_exception(vm, "NotFoundError", "No such attribute.")),
        }
    }
    fn remove_named_item_ns(
        vm: &mut Vm,
        this: ObjRef,
        namespace: Option<String>,
        local_name: String,
    ) -> JsResult<NodeId> {
        let el = map_element(vm, this)?;
        match get_attribute_node_ns(vm, el, namespace, &local_name) {
            Some(a) => remove_attribute_node(vm, el, a),
            None => Err(rt::dom_exception(vm, "NotFoundError", "No such attribute.")),
        }
    }
    fn indexed_len(vm: &mut Vm, this: ObjRef) -> JsResult<u32> {
        <Imp as NamedNodeMapMethods>::length(vm, this)
    }
    fn indexed_get(vm: &mut Vm, this: ObjRef, index: u32) -> JsResult<Option<Value>> {
        let n = <Imp as NamedNodeMapMethods>::item(vm, this, index)?;
        Ok(n.map(|n| Value::Object(rt::wrap_node(vm, n))))
    }
    fn supported_names(vm: &mut Vm, this: ObjRef) -> JsResult<Vec<String>> {
        let el = map_element(vm, this)?;
        Ok(with_dom(vm, |d| {
            let html = crate::dom::node::is_html_element_in_html_doc(d, el);
            let mut names: Vec<String> = Vec::new();
            for a in d
                .element(el)
                .map(|e| e.attributes.as_slice())
                .unwrap_or_default()
            {
                let q = a.qualified_name();
                if html && q.chars().any(|c| c.is_ascii_uppercase()) {
                    continue;
                }
                if !names.contains(&q) {
                    names.push(q);
                }
            }
            names
        }))
    }
    fn named_get(vm: &mut Vm, this: ObjRef, name: &str) -> JsResult<Option<Value>> {
        let el = map_element(vm, this)?;
        let n = with_dom_mut(vm, |d| {
            let i = find_by_qname(d, el, name)?;
            attr_node_at(d, el, i)
        });
        Ok(n.map(|n| Value::Object(rt::wrap_node(vm, n))))
    }
}
