//! `Element`: attributes, `innerHTML`/`outerHTML`, `insertAdjacent*`,
//! `getElementsBy*`, selectors.
//!
//! <https://dom.spec.whatwg.org/#interface-element>

use rustomium_dom::{Namespace, NodeData, NodeId, NodeType};

use crate::Imp;
use crate::dom::attrs;
use crate::dom::collections::{CollectionKind, new_html_collection};
use crate::dom::node::{self as nodes, with_dom, with_dom_mut};
use crate::generated::{ElementMethods, unions::NodeOrDomString};
use crate::rt::{self, JsResult, ObjRef, Vm};

fn ns_url(ns: &Option<Namespace>) -> Option<String> {
    ns.as_ref().map(|n| n.url().to_owned())
}

/// `getElementsByTagName` for `root`.
pub fn by_tag_name(vm: &mut Vm, root: NodeId, name: String) -> ObjRef {
    new_html_collection(vm, CollectionKind::TagName(root, name))
}

/// `getElementsByTagNameNS` for `root`.
pub fn by_tag_name_ns(vm: &mut Vm, root: NodeId, ns: Option<String>, local: String) -> ObjRef {
    let ns = ns.filter(|n| !n.is_empty());
    new_html_collection(vm, CollectionKind::TagNameNs(root, ns, local))
}

/// `getElementsByClassName` for `root`.
pub fn by_class_name(vm: &mut Vm, root: NodeId, names: &str) -> ObjRef {
    let mut classes: Vec<String> = Vec::new();
    for c in names.split(['\t', '\n', '\x0C', '\r', ' ']) {
        if !c.is_empty() && !classes.iter().any(|x| x == c) {
            classes.push(c.to_owned());
        }
    }
    new_html_collection(vm, CollectionKind::ClassName(root, classes))
}

/// The HTML fragment serialization of `node`'s children (template
/// contents for `template`).
pub fn inner_html(vm: &Vm, node: NodeId) -> String {
    with_dom(vm, |d| {
        let target = d.template_contents(node).unwrap_or(node);
        rustomium_dom::serialize_children(d, target)
    })
}

/// Parses `markup` as a fragment in the context of `context`.
pub fn parse_fragment(vm: &mut Vm, context: NodeId, markup: &str) -> NodeId {
    parse_fragment_with(vm, context, markup, false)
}

/// [`parse_fragment`], optionally with declarative shadow roots
/// (`setHTMLUnsafe()`).
pub fn parse_fragment_with(vm: &mut Vm, context: NodeId, markup: &str, dsd: bool) -> NodeId {
    let env = crate::state::env(vm);
    env.state.borrow_mut().parsing += 1;
    let f = with_dom_mut(vm, |d| {
        rustomium_dom::parse_fragment_with(d, context, markup, dsd)
    });
    // Scripts created by the fragment parser never run.
    let scripts: Vec<NodeId> = with_dom(vm, |d| {
        d.descendants(f)
            .filter(|&n| crate::dom::mutation::is_script(d, n))
            .collect()
    });
    let mut st = env.state.borrow_mut();
    st.parsing -= 1;
    st.started_scripts.extend(scripts);
    f
}

/// `innerHTML` setter for elements, documents and fragments.
pub fn set_inner_html(vm: &mut Vm, node: NodeId, markup: &str) -> JsResult<()> {
    let context = with_dom_mut(vm, |d| match d.data(node) {
        NodeData::Element(_) => node,
        _ => {
            let doc = d.node_document(node);
            d.create_html_element(doc, "body")
        }
    });
    let frag = parse_fragment(vm, context, markup);
    let target = with_dom(vm, |d| d.template_contents(node).unwrap_or(node));
    let removed: Vec<NodeId> = with_dom(vm, |d| d.children(target).collect());
    // (Script never sees the fragment: emptying it is not logged, only
    // the insertion of its children; see `Dom::stop_logging`.)
    with_dom_mut(vm, |d| d.stop_logging(frag));
    crate::dom::mutation::replace_all(vm, Some(frag), target, removed);
    with_dom_mut(vm, |d| d.resume_logging(frag));
    Ok(())
}

fn adjacent_context(vm: &mut Vm, this: NodeId, position: &str) -> JsResult<(NodeId, NodeId)> {
    let p = position.to_ascii_lowercase();
    let ctx = match p.as_str() {
        "beforebegin" | "afterend" => {
            let parent = with_dom(vm, |d| d.parent(this));
            match parent {
                Some(par) if with_dom(vm, |d| d.node_type(par)) != NodeType::Document => par,
                _ => {
                    return Err(rt::dom_exception(
                        vm,
                        "NoModificationAllowedError",
                        "The element has no parent.",
                    ));
                }
            }
        }
        "afterbegin" | "beforeend" => this,
        _ => {
            return Err(rt::dom_exception(
                vm,
                "SyntaxError",
                &format!("'{position}' is not a valid position."),
            ));
        }
    };
    let ctx = with_dom_mut(vm, |d| {
        let use_body = match d.element(ctx) {
            None => true,
            Some(e) => {
                d.is_html_document(d.node_document(ctx))
                    && e.namespace == Some(Namespace::Html)
                    && &*e.local_name == "html"
            }
        };
        if use_body {
            let doc = d.node_document(ctx);
            d.create_html_element(doc, "body")
        } else {
            ctx
        }
    });
    Ok((ctx, this))
}

/// "Insert adjacent".
fn insert_adjacent(
    vm: &mut Vm,
    this: NodeId,
    position: &str,
    node: NodeId,
) -> JsResult<Option<NodeId>> {
    match position.to_ascii_lowercase().as_str() {
        "beforebegin" => {
            let Some(parent) = with_dom(vm, |d| d.parent(this)) else {
                return Ok(None);
            };
            crate::dom::mutation::pre_insert(vm, node, parent, Some(this)).map(Some)
        }
        "afterbegin" => {
            let first = with_dom(vm, |d| d.first_child(this));
            crate::dom::mutation::pre_insert(vm, node, this, first).map(Some)
        }
        "beforeend" => crate::dom::mutation::pre_insert(vm, node, this, None).map(Some),
        "afterend" => {
            let Some(parent) = with_dom(vm, |d| d.parent(this)) else {
                return Ok(None);
            };
            let next = with_dom(vm, |d| d.next_sibling(this));
            crate::dom::mutation::pre_insert(vm, node, parent, next).map(Some)
        }
        _ => Err(rt::dom_exception(
            vm,
            "SyntaxError",
            &format!("'{position}' is not a valid position."),
        )),
    }
}

/// `setHTMLUnsafe(html)` for elements and shadow roots: replaces the
/// children (template contents) with `html` parsed in the context of
/// `context`, declarative shadow roots allowed.
pub fn set_html_unsafe(vm: &mut Vm, node: NodeId, context: NodeId, html: &str) {
    let frag = parse_fragment_with(vm, context, html, true);
    let target = with_dom(vm, |d| d.template_contents(node).unwrap_or(node));
    let removed: Vec<NodeId> = with_dom(vm, |d| d.children(target).collect());
    crate::dom::mutation::replace_all(vm, Some(frag), target, removed);
}

impl ElementMethods for Imp {
    fn custom_element_registry(vm: &mut Vm, this: NodeId) -> JsResult<Option<ObjRef>> {
        let doc = with_dom(vm, |d| d.node_document(this));
        Ok(crate::dom::custom_elements::document_registry(vm, doc))
    }
    fn move_before(vm: &mut Vm, this: NodeId, node: NodeId, child: Option<NodeId>) -> JsResult<()> {
        crate::dom::mutation::move_before(vm, node, this, child)
    }

    fn set_html_unsafe(
        vm: &mut Vm,
        this: NodeId,
        html: String,
        _options: crate::generated::dicts::SetHTMLUnsafeOptions,
    ) -> JsResult<()> {
        set_html_unsafe(vm, this, this, &html);
        Ok(())
    }
    fn get_html(
        vm: &mut Vm,
        this: NodeId,
        options: crate::generated::dicts::GetHTMLOptions,
    ) -> JsResult<String> {
        Ok(with_dom(vm, |d| {
            rustomium_dom::serialize_children_with_shadow_roots(
                d,
                this,
                options.serializable_shadow_roots,
                &options.shadow_roots,
            )
        }))
    }
    fn attach_shadow(
        vm: &mut Vm,
        this: NodeId,
        init: crate::generated::dicts::ShadowRootInit,
    ) -> JsResult<NodeId> {
        crate::dom::shadow::attach_shadow(vm, this, init)
    }
    fn shadow_root(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(crate::dom::shadow::shadow_root_of(vm, this))
    }
    fn assigned_slot(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(crate::dom::shadow::assigned_slot(vm, this))
    }
    fn namespace_uri(vm: &mut Vm, this: NodeId) -> JsResult<Option<String>> {
        Ok(with_dom(vm, |d| {
            d.element(this).and_then(|e| ns_url(&e.namespace))
        }))
    }
    fn prefix(vm: &mut Vm, this: NodeId) -> JsResult<Option<String>> {
        Ok(with_dom(vm, |d| {
            d.element(this)
                .and_then(|e| e.prefix.as_deref().map(str::to_owned))
        }))
    }
    fn local_name(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(with_dom(vm, |d| {
            d.element(this)
                .map(|e| e.local_name.to_string())
                .unwrap_or_default()
        }))
    }
    fn tag_name(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(with_dom(vm, |d| {
            let q = d
                .element(this)
                .map(|e| e.qualified_name())
                .unwrap_or_default();
            if nodes::is_html_element_in_html_doc(d, this) {
                q.to_ascii_uppercase()
            } else {
                q
            }
        }))
    }
    fn id(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(attrs::get_attribute_ns(vm, this, None, "id").unwrap_or_default())
    }
    fn set_id(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        attrs::set_value_ns(vm, this, None, None, "id", &value);
        Ok(())
    }
    fn class_name(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(attrs::get_attribute_ns(vm, this, None, "class").unwrap_or_default())
    }
    fn set_class_name(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        attrs::set_value_ns(vm, this, None, None, "class", &value);
        Ok(())
    }
    fn class_list(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        crate::dom::collections::token_list_for(vm, this, "class")
    }
    fn slot(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(attrs::get_attribute_ns(vm, this, None, "slot").unwrap_or_default())
    }
    fn set_slot(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        attrs::set_value_ns(vm, this, None, None, "slot", &value);
        Ok(())
    }
    fn attributes(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        attrs::named_node_map(vm, this)
    }
    fn inner_html(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(inner_html(vm, this))
    }
    fn set_inner_html(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        set_inner_html(vm, this, &value)
    }
    fn outer_html(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(with_dom(vm, |d| rustomium_dom::serialize_node(d, this)))
    }
    fn set_outer_html(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        let Some(parent) = with_dom(vm, |d| d.parent(this)) else {
            return Ok(());
        };
        let ctx = with_dom_mut(vm, |d| match d.node_type(parent) {
            NodeType::Document => None,
            NodeType::DocumentFragment => {
                let doc = d.node_document(parent);
                Some(d.create_html_element(doc, "body"))
            }
            _ => Some(parent),
        });
        let Some(ctx) = ctx else {
            return Err(rt::dom_exception(
                vm,
                "NoModificationAllowedError",
                "The element's parent is a document.",
            ));
        };
        let frag = parse_fragment(vm, ctx, &value);
        crate::dom::mutation::replace(vm, frag, this, parent)?;
        Ok(())
    }
    fn insert_adjacent_html(
        vm: &mut Vm,
        this: NodeId,
        position: String,
        string: String,
    ) -> JsResult<()> {
        let (ctx, _) = adjacent_context(vm, this, &position)?;
        let frag = parse_fragment(vm, ctx, &string);
        insert_adjacent(vm, this, &position, frag)?;
        Ok(())
    }
    fn insert_adjacent_element(
        vm: &mut Vm,
        this: NodeId,
        where_: String,
        element: NodeId,
    ) -> JsResult<Option<NodeId>> {
        insert_adjacent(vm, this, &where_, element)
    }
    fn insert_adjacent_text(
        vm: &mut Vm,
        this: NodeId,
        where_: String,
        data: String,
    ) -> JsResult<()> {
        let t = with_dom_mut(vm, |d| {
            let doc = d.node_document(this);
            d.create_text(doc, &data)
        });
        insert_adjacent(vm, this, &where_, t)?;
        Ok(())
    }
    fn children(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        nodes::children(vm, this)
    }
    fn first_element_child(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(nodes::first_element_child(vm, this))
    }
    fn last_element_child(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(nodes::last_element_child(vm, this))
    }
    fn child_element_count(vm: &mut Vm, this: NodeId) -> JsResult<u32> {
        Ok(nodes::child_element_count(vm, this))
    }
    fn previous_element_sibling(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(nodes::previous_element_sibling(vm, this))
    }
    fn next_element_sibling(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(nodes::next_element_sibling(vm, this))
    }
    fn has_attributes(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        Ok(with_dom(vm, |d| {
            d.element(this).is_some_and(|e| !e.attributes.is_empty())
        }))
    }
    fn get_attribute_names(vm: &mut Vm, this: NodeId) -> JsResult<Vec<String>> {
        Ok(with_dom(vm, |d| {
            d.element(this)
                .map(|e| e.attributes.iter().map(|a| a.qualified_name()).collect())
                .unwrap_or_default()
        }))
    }
    fn get_attribute(
        vm: &mut Vm,
        this: NodeId,
        qualified_name: String,
    ) -> JsResult<Option<String>> {
        Ok(attrs::get_attribute(vm, this, &qualified_name))
    }
    fn get_attribute_ns(
        vm: &mut Vm,
        this: NodeId,
        namespace: Option<String>,
        local_name: String,
    ) -> JsResult<Option<String>> {
        Ok(attrs::get_attribute_ns(vm, this, namespace, &local_name))
    }
    fn set_attribute(
        vm: &mut Vm,
        this: NodeId,
        qualified_name: String,
        value_: String,
    ) -> JsResult<()> {
        attrs::set_attribute(vm, this, &qualified_name, &value_)
    }
    fn set_attribute_ns(
        vm: &mut Vm,
        this: NodeId,
        namespace: Option<String>,
        qualified_name: String,
        value_: String,
    ) -> JsResult<()> {
        attrs::set_attribute_ns(vm, this, namespace, &qualified_name, &value_)
    }
    fn remove_attribute(vm: &mut Vm, this: NodeId, qualified_name: String) -> JsResult<()> {
        attrs::remove_attribute_by_name(vm, this, &qualified_name);
        Ok(())
    }
    fn remove_attribute_ns(
        vm: &mut Vm,
        this: NodeId,
        namespace: Option<String>,
        local_name: String,
    ) -> JsResult<()> {
        attrs::remove_attribute_ns(vm, this, namespace, &local_name);
        Ok(())
    }
    fn toggle_attribute(
        vm: &mut Vm,
        this: NodeId,
        qualified_name: String,
        force: Option<bool>,
    ) -> JsResult<bool> {
        attrs::toggle_attribute(vm, this, &qualified_name, force)
    }
    fn has_attribute(vm: &mut Vm, this: NodeId, qualified_name: String) -> JsResult<bool> {
        Ok(attrs::get_attribute(vm, this, &qualified_name).is_some())
    }
    fn has_attribute_ns(
        vm: &mut Vm,
        this: NodeId,
        namespace: Option<String>,
        local_name: String,
    ) -> JsResult<bool> {
        Ok(attrs::get_attribute_ns(vm, this, namespace, &local_name).is_some())
    }
    fn get_attribute_node(
        vm: &mut Vm,
        this: NodeId,
        qualified_name: String,
    ) -> JsResult<Option<NodeId>> {
        Ok(attrs::get_attribute_node(vm, this, &qualified_name))
    }
    fn get_attribute_node_ns(
        vm: &mut Vm,
        this: NodeId,
        namespace: Option<String>,
        local_name: String,
    ) -> JsResult<Option<NodeId>> {
        Ok(attrs::get_attribute_node_ns(
            vm,
            this,
            namespace,
            &local_name,
        ))
    }
    fn set_attribute_node(vm: &mut Vm, this: NodeId, attr: NodeId) -> JsResult<Option<NodeId>> {
        attrs::set_attribute_node(vm, this, attr)
    }
    fn set_attribute_node_ns(vm: &mut Vm, this: NodeId, attr: NodeId) -> JsResult<Option<NodeId>> {
        attrs::set_attribute_node(vm, this, attr)
    }
    fn remove_attribute_node(vm: &mut Vm, this: NodeId, attr: NodeId) -> JsResult<NodeId> {
        attrs::remove_attribute_node(vm, this, attr)
    }
    fn closest(vm: &mut Vm, this: NodeId, selectors: String) -> JsResult<Option<NodeId>> {
        crate::dom::selectors::closest(vm, this, &selectors)
    }
    fn matches(vm: &mut Vm, this: NodeId, selectors: String) -> JsResult<bool> {
        crate::dom::selectors::matches(vm, this, &selectors)
    }
    fn webkit_matches_selector(vm: &mut Vm, this: NodeId, selectors: String) -> JsResult<bool> {
        crate::dom::selectors::matches(vm, this, &selectors)
    }
    fn get_elements_by_tag_name(
        vm: &mut Vm,
        this: NodeId,
        qualified_name: String,
    ) -> JsResult<ObjRef> {
        Ok(by_tag_name(vm, this, qualified_name))
    }
    fn get_elements_by_tag_name_ns(
        vm: &mut Vm,
        this: NodeId,
        namespace: Option<String>,
        local_name: String,
    ) -> JsResult<ObjRef> {
        Ok(by_tag_name_ns(vm, this, namespace, local_name))
    }
    fn get_elements_by_class_name(
        vm: &mut Vm,
        this: NodeId,
        class_names: String,
    ) -> JsResult<ObjRef> {
        Ok(by_class_name(vm, this, &class_names))
    }
    fn prepend(vm: &mut Vm, this: NodeId, n: Vec<NodeOrDomString>) -> JsResult<()> {
        nodes::prepend(vm, this, n)
    }
    fn append(vm: &mut Vm, this: NodeId, n: Vec<NodeOrDomString>) -> JsResult<()> {
        nodes::append(vm, this, n)
    }
    fn replace_children(vm: &mut Vm, this: NodeId, n: Vec<NodeOrDomString>) -> JsResult<()> {
        nodes::replace_children(vm, this, n)
    }
    fn query_selector(vm: &mut Vm, this: NodeId, selectors: String) -> JsResult<Option<NodeId>> {
        crate::dom::selectors::query_selector(vm, this, &selectors)
    }
    fn query_selector_all(vm: &mut Vm, this: NodeId, selectors: String) -> JsResult<ObjRef> {
        crate::dom::selectors::query_selector_all(vm, this, &selectors)
    }
    fn before(vm: &mut Vm, this: NodeId, n: Vec<NodeOrDomString>) -> JsResult<()> {
        nodes::before(vm, this, n)
    }
    fn after(vm: &mut Vm, this: NodeId, n: Vec<NodeOrDomString>) -> JsResult<()> {
        nodes::after(vm, this, n)
    }
    fn replace_with(vm: &mut Vm, this: NodeId, n: Vec<NodeOrDomString>) -> JsResult<()> {
        nodes::replace_with(vm, this, n)
    }
    fn remove(vm: &mut Vm, this: NodeId) -> JsResult<()> {
        nodes::remove(vm, this)
    }
}
