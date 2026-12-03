//! Collections: `NodeList`, `HTMLCollection` (live, with cached results
//! invalidated by the DOM's mutation counter so that indexed loops stay
//! linear), `DOMTokenList` and `DOMStringMap`.

use std::cell::RefCell;

use rustomium_dom::{Dom, Namespace, NodeData, NodeId};

use crate::Imp;
use crate::dom::node::{with_dom, with_dom_mut};
use crate::generated::{
    DOM_STRING_MAP_CLASS, DOM_STRING_MAP_SPEC, DOM_TOKEN_LIST_CLASS, DOM_TOKEN_LIST_SPEC,
    DOMStringMapMethods, DOMTokenListMethods, HTML_COLLECTION_CLASS, HTML_COLLECTION_SPEC,
    HTMLCollectionMethods, NODE_LIST_CLASS, NODE_LIST_SPEC, NodeListMethods,
};
use crate::rt::{self, HostData, HostPayload, JsResult, ObjRef, ObjectKind, Value, Vm};

/// What a `NodeList` contains.
#[derive(Debug, Clone)]
pub enum ListKind {
    /// A static list (`querySelectorAll`).
    Static(Vec<NodeId>),
    /// The children of a node (live).
    ChildNodes(NodeId),
    /// Elements with a `name` attribute (live; `getElementsByName`).
    ByName(NodeId, String),
}

/// What an `HTMLCollection` contains (all live).
#[derive(Debug, Clone)]
pub enum CollectionKind {
    /// Element children.
    Children(NodeId),
    /// `getElementsByTagName`.
    TagName(NodeId, String),
    /// `getElementsByTagNameNS`.
    TagNameNs(NodeId, Option<String>, String),
    /// `getElementsByClassName`.
    ClassName(NodeId, Vec<String>),
    /// HTML elements with one of the given local names (document.images,
    /// forms, scripts, embeds…), optionally requiring an attribute.
    Html(NodeId, &'static [&'static str], Option<&'static str>),
    /// Form collections (`form.elements`, `select.options`, …).
    Forms(crate::dom::forms::FormCollection),
    /// The elements of a document named by a name (`Document`'s named
    /// getter with several such elements).
    DocumentNamed(NodeId, String),
}

impl CollectionKind {
    fn root(&self) -> NodeId {
        match self {
            CollectionKind::Children(r)
            | CollectionKind::TagName(r, _)
            | CollectionKind::TagNameNs(r, _, _)
            | CollectionKind::ClassName(r, _)
            | CollectionKind::Html(r, _, _)
            | CollectionKind::DocumentNamed(r, _) => *r,
            CollectionKind::Forms(f) => f.root(),
        }
    }
}

#[derive(Debug, Default)]
struct Cache {
    version: Option<u64>,
    items: Vec<NodeId>,
}

impl Cache {
    /// Brings the items up to date with `dom`. Lists whose membership
    /// depends only on the tree (`structural`: children, tag names) keep
    /// their items across changes of node data (attributes, text): scripts
    /// often walk a live collection and set an attribute or class of every
    /// item, which would otherwise recompute the whole list at every step.
    fn refresh(&mut self, dom: &Dom, structural: bool, compute: impl FnOnce() -> Vec<NodeId>) {
        let version = dom.version();
        if self.version == Some(version) {
            return;
        }
        if structural
            && let Some(old) = self.version
            && dom.changes_since(old).is_some_and(|changes| {
                changes
                    .iter()
                    .all(|(_, c)| matches!(c, rustomium_dom::DomChange::Data(_)))
            })
        {
            self.version = Some(version);
            return;
        }
        self.items = compute();
        self.version = Some(version);
    }
}

impl ListKind {
    /// Whether membership depends only on the tree (see [`Cache::refresh`]).
    fn structural(&self) -> bool {
        matches!(self, ListKind::ChildNodes(_))
    }
}

impl CollectionKind {
    /// Whether membership depends only on the tree (see [`Cache::refresh`]).
    fn structural(&self) -> bool {
        matches!(
            self,
            CollectionKind::Children(_)
                | CollectionKind::TagName(..)
                | CollectionKind::TagNameNs(..)
                | CollectionKind::Html(_, _, None)
        )
    }
}

/// Payload of `NodeList` objects.
#[derive(Debug)]
pub struct NodeListData {
    kind: ListKind,
    cache: RefCell<Cache>,
}

impl HostPayload for NodeListData {
    fn externals(&self, report: &mut dyn FnMut(u64)) {
        match &self.kind {
            ListKind::Static(v) => v.iter().for_each(|n| report(n.to_bits())),
            ListKind::ChildNodes(n) | ListKind::ByName(n, _) => report(n.to_bits()),
        }
    }
}

/// Payload of `HTMLCollection` objects.
#[derive(Debug)]
pub struct CollectionData {
    kind: CollectionKind,
    cache: RefCell<Cache>,
}

impl HostPayload for CollectionData {
    fn externals(&self, report: &mut dyn FnMut(u64)) {
        report(self.kind.root().to_bits());
    }
}

/// Creates a `NodeList`.
pub fn new_node_list(vm: &mut Vm, kind: ListKind) -> ObjRef {
    let proto = rt::interface_proto(vm, &NODE_LIST_SPEC);
    let mut hd = HostData::new(&NODE_LIST_CLASS);
    hd.payload = Some(Box::new(NodeListData {
        kind,
        cache: RefCell::new(Cache::default()),
    }));
    vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(hd)))
}

/// Creates an `HTMLCollection`.
pub fn new_html_collection(vm: &mut Vm, kind: CollectionKind) -> ObjRef {
    let proto = rt::interface_proto(vm, &HTML_COLLECTION_SPEC);
    let mut hd = HostData::new(&HTML_COLLECTION_CLASS);
    hd.payload = Some(Box::new(CollectionData {
        kind,
        cache: RefCell::new(Cache::default()),
    }));
    vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(hd)))
}

fn class_matches(dom: &Dom, el: NodeId, classes: &[String]) -> bool {
    let Some(attr) = dom.get_attribute(el, "class") else {
        return false;
    };
    let quirks = dom.document_mode(dom.node_document(el)) == rustomium_dom::DocumentMode::Quirks;
    let have: Vec<&str> = attr.split_ascii_whitespace().collect();
    classes.iter().all(|c| {
        have.iter().any(|h| {
            if quirks {
                h.eq_ignore_ascii_case(c)
            } else {
                h == c
            }
        })
    })
}

fn collection_items(dom: &Dom, kind: &CollectionKind) -> Vec<NodeId> {
    let root = kind.root();
    if !dom.contains(root) {
        return Vec::new();
    }
    match kind {
        CollectionKind::Children(p) => dom.element_children(*p).collect(),
        CollectionKind::TagName(r, name) => {
            let html_doc = dom.is_html_document(dom.node_document(*r));
            let lower = name.to_ascii_lowercase();
            dom.descendants(*r)
                .skip(1)
                .filter(|&n| match dom.element(n) {
                    Some(e) => {
                        name == "*"
                            || if html_doc && e.namespace == Some(Namespace::Html) {
                                e.qualified_name() == lower
                            } else {
                                e.qualified_name() == *name
                            }
                    }
                    None => false,
                })
                .collect()
        }
        CollectionKind::TagNameNs(r, ns, local) => dom
            .descendants(*r)
            .skip(1)
            .filter(|&n| match dom.element(n) {
                Some(e) => {
                    let ns_ok = match ns.as_deref() {
                        Some("*") => true,
                        Some(u) => e.namespace.as_ref().map(|x| x.url()) == Some(u),
                        None => e.namespace.is_none(),
                    };
                    ns_ok && (local == "*" || &*e.local_name == local)
                }
                None => false,
            })
            .collect(),
        CollectionKind::ClassName(r, classes) => {
            if classes.is_empty() {
                return Vec::new();
            }
            dom.descendants(*r)
                .skip(1)
                .filter(|&n| dom.element(n).is_some() && class_matches(dom, n, classes))
                .collect()
        }
        CollectionKind::Html(r, names, attr) => dom
            .descendants(*r)
            .skip(1)
            .filter(|&n| match dom.element(n) {
                Some(e) => {
                    e.namespace == Some(Namespace::Html)
                        && names.contains(&&*e.local_name)
                        && attr.is_none_or(|a| e.attribute(a).is_some())
                }
                None => false,
            })
            .collect(),
        CollectionKind::Forms(f) => f.items(dom),
        CollectionKind::DocumentNamed(r, name) => dom
            .descendants(*r)
            .skip(1)
            .filter(|&n| crate::dom::document::document_named(dom, n, name))
            .collect(),
    }
}

fn list_items(dom: &Dom, kind: &ListKind) -> Vec<NodeId> {
    match kind {
        ListKind::Static(v) => v.clone(),
        ListKind::ChildNodes(p) => {
            if dom.contains(*p) {
                dom.children(*p).collect()
            } else {
                Vec::new()
            }
        }
        ListKind::ByName(r, name) => {
            if !dom.contains(*r) {
                return Vec::new();
            }
            dom.descendants(*r)
                .filter(|&n| {
                    dom.element(n).is_some_and(|e| {
                        e.namespace == Some(Namespace::Html) && e.attribute("name") == Some(name)
                    })
                })
                .collect()
        }
    }
}

/// The current items of a collection or node list object (cached).
fn items(vm: &Vm, o: ObjRef) -> Option<Vec<NodeId>> {
    let h = vm.host_data(o)?;
    let env = crate::state::env(vm);
    let dom = env.dom.borrow();
    if let Some(l) = h.payload::<NodeListData>() {
        if let ListKind::Static(v) = &l.kind {
            return Some(v.clone());
        }
        let mut c = l.cache.borrow_mut();
        c.refresh(&dom, l.kind.structural(), || list_items(&dom, &l.kind));
        return Some(c.items.clone());
    }
    if let Some(l) = h.payload::<CollectionData>() {
        let mut c = l.cache.borrow_mut();
        c.refresh(&dom, l.kind.structural(), || {
            collection_items(&dom, &l.kind)
        });
        return Some(c.items.clone());
    }
    None
}

/// Item `i` and the length, without cloning the whole cache.
fn item_and_len(vm: &Vm, o: ObjRef, i: Option<u32>) -> (Option<NodeId>, u32) {
    let Some(h) = vm.host_data(o) else {
        return (None, 0);
    };
    let env = crate::state::env(vm);
    let dom = env.dom.borrow();
    let cache = if let Some(l) = h.payload::<NodeListData>() {
        if let ListKind::Static(v) = &l.kind {
            return (i.and_then(|i| v.get(i as usize).copied()), v.len() as u32);
        }
        l.cache
            .borrow_mut()
            .refresh(&dom, l.kind.structural(), || list_items(&dom, &l.kind));
        &l.cache
    } else if let Some(l) = h.payload::<CollectionData>() {
        l.cache.borrow_mut().refresh(&dom, l.kind.structural(), || {
            collection_items(&dom, &l.kind)
        });
        &l.cache
    } else {
        return (None, 0);
    };
    let c = cache.borrow();
    (
        i.and_then(|i| c.items.get(i as usize).copied()),
        c.items.len() as u32,
    )
}

impl NodeListMethods for Imp {
    fn length(vm: &mut Vm, this: ObjRef) -> JsResult<u32> {
        Ok(item_and_len(vm, this, None).1)
    }
    fn item(vm: &mut Vm, this: ObjRef, index: u32) -> JsResult<Option<NodeId>> {
        Ok(item_and_len(vm, this, Some(index)).0)
    }
    fn indexed_len(vm: &mut Vm, this: ObjRef) -> JsResult<u32> {
        Ok(item_and_len(vm, this, None).1)
    }
    fn indexed_get(vm: &mut Vm, this: ObjRef, index: u32) -> JsResult<Option<Value>> {
        Ok(item_and_len(vm, this, Some(index))
            .0
            .map(|n| Value::Object(rt::wrap_node(vm, n))))
    }
}

fn named_item(vm: &Vm, this: ObjRef, name: &str) -> Option<NodeId> {
    if name.is_empty() {
        return None;
    }
    let all = items(vm, this)?;
    with_dom(vm, |d| {
        all.iter().copied().find(|&n| {
            d.get_attribute(n, "id") == Some(name)
                || (d
                    .element(n)
                    .is_some_and(|e| e.namespace == Some(Namespace::Html))
                    && d.get_attribute(n, "name") == Some(name))
        })
    })
}

impl HTMLCollectionMethods for Imp {
    fn length(vm: &mut Vm, this: ObjRef) -> JsResult<u32> {
        Ok(item_and_len(vm, this, None).1)
    }
    fn item(vm: &mut Vm, this: ObjRef, index: u32) -> JsResult<Option<NodeId>> {
        Ok(item_and_len(vm, this, Some(index)).0)
    }
    fn named_item(vm: &mut Vm, this: ObjRef, name: String) -> JsResult<Option<NodeId>> {
        Ok(named_item(vm, this, &name))
    }
    fn indexed_len(vm: &mut Vm, this: ObjRef) -> JsResult<u32> {
        Ok(item_and_len(vm, this, None).1)
    }
    fn indexed_get(vm: &mut Vm, this: ObjRef, index: u32) -> JsResult<Option<Value>> {
        Ok(item_and_len(vm, this, Some(index))
            .0
            .map(|n| Value::Object(rt::wrap_node(vm, n))))
    }
    fn supported_names(vm: &mut Vm, this: ObjRef) -> JsResult<Vec<String>> {
        let all = items(vm, this).unwrap_or_default();
        Ok(with_dom(vm, |d| {
            let mut out: Vec<String> = Vec::new();
            for n in all {
                if let Some(id) = d.get_attribute(n, "id").filter(|s| !s.is_empty())
                    && !out.iter().any(|x| x == id)
                {
                    out.push(id.to_owned());
                }
                if d.element(n)
                    .is_some_and(|e| e.namespace == Some(Namespace::Html))
                    && let Some(name) = d.get_attribute(n, "name").filter(|s| !s.is_empty())
                    && !out.iter().any(|x| x == name)
                {
                    out.push(name.to_owned());
                }
            }
            out
        }))
    }
    fn named_get(vm: &mut Vm, this: ObjRef, name: &str) -> JsResult<Option<Value>> {
        Ok(named_item(vm, this, name).map(|n| Value::Object(rt::wrap_node(vm, n))))
    }
}

// ------------------------------------------------------------ DOMTokenList

/// Payload of `DOMTokenList` objects.
#[derive(Debug)]
pub struct TokenListData {
    element: NodeId,
    attr: &'static str,
}

impl HostPayload for TokenListData {
    fn externals(&self, report: &mut dyn FnMut(u64)) {
        report(self.element.to_bits());
    }
}

/// The `DOMTokenList` for `(el, attr)` (`[SameObject]`).
pub fn token_list_for(vm: &mut Vm, el: NodeId, attr: &'static str) -> JsResult<ObjRef> {
    let key = format!("tokens:{attr}");
    let v = rt::wrap::cached(vm, el, &key, |vm| {
        let proto = rt::interface_proto(vm, &DOM_TOKEN_LIST_SPEC);
        let mut hd = HostData::new(&DOM_TOKEN_LIST_CLASS);
        hd.payload = Some(Box::new(TokenListData { element: el, attr }));
        Ok(Value::Object(vm.new_object_with(
            Some(proto),
            ObjectKind::Host(Box::new(hd)),
        )))
    })?;
    rt::conv::object(vm, &v)
}

fn token_target(vm: &mut Vm, this: ObjRef) -> JsResult<(NodeId, &'static str)> {
    match vm
        .host_data(this)
        .and_then(|h| h.payload::<TokenListData>())
    {
        Some(d) => Ok((d.element, d.attr)),
        None => Err(vm.type_error("Illegal invocation")),
    }
}

/// The ordered set parser.
fn token_set(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in s.split(['\t', '\n', '\x0C', '\r', ' ']) {
        if !t.is_empty() && !out.iter().any(|x| x == t) {
            out.push(t.to_owned());
        }
    }
    out
}

fn tokens(vm: &mut Vm, this: ObjRef) -> JsResult<(NodeId, &'static str, Vec<String>)> {
    let (el, attr) = token_target(vm, this)?;
    let v = with_dom(vm, |d| d.get_attribute(el, attr).map(str::to_owned));
    Ok((el, attr, token_set(&v.unwrap_or_default())))
}

fn update(vm: &mut Vm, el: NodeId, attr: &str, set: &[String]) {
    let has = with_dom(vm, |d| d.get_attribute(el, attr).is_some());
    if !has && set.is_empty() {
        return;
    }
    crate::dom::attrs::set_attribute_value(vm, el, attr, &set.join(" "));
}

fn validate_token(vm: &mut Vm, t: &str) -> JsResult<()> {
    if t.is_empty() {
        return Err(rt::dom_exception(
            vm,
            "SyntaxError",
            "The token must not be empty.",
        ));
    }
    if t.contains(['\t', '\n', '\x0C', '\r', ' ']) {
        return Err(rt::dom_exception(
            vm,
            "InvalidCharacterError",
            "The token must not contain HTML space characters.",
        ));
    }
    Ok(())
}

impl DOMTokenListMethods for Imp {
    fn length(vm: &mut Vm, this: ObjRef) -> JsResult<u32> {
        Ok(tokens(vm, this)?.2.len() as u32)
    }
    fn value_(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        let (el, attr) = token_target(vm, this)?;
        Ok(with_dom(vm, |d| {
            d.get_attribute(el, attr).unwrap_or("").to_owned()
        }))
    }
    fn set_value(vm: &mut Vm, this: ObjRef, value: String) -> JsResult<()> {
        let (el, attr) = token_target(vm, this)?;
        crate::dom::attrs::set_attribute_value(vm, el, attr, &value);
        Ok(())
    }
    fn item(vm: &mut Vm, this: ObjRef, index: u32) -> JsResult<Option<String>> {
        Ok(tokens(vm, this)?.2.into_iter().nth(index as usize))
    }
    fn contains(vm: &mut Vm, this: ObjRef, token: String) -> JsResult<bool> {
        Ok(tokens(vm, this)?.2.contains(&token))
    }
    fn add(vm: &mut Vm, this: ObjRef, new: Vec<String>) -> JsResult<()> {
        for t in &new {
            validate_token(vm, t)?;
        }
        let (el, attr, mut set) = tokens(vm, this)?;
        for t in new {
            if !set.contains(&t) {
                set.push(t);
            }
        }
        update(vm, el, attr, &set);
        Ok(())
    }
    fn remove(vm: &mut Vm, this: ObjRef, old: Vec<String>) -> JsResult<()> {
        for t in &old {
            validate_token(vm, t)?;
        }
        let (el, attr, mut set) = tokens(vm, this)?;
        set.retain(|t| !old.contains(t));
        update(vm, el, attr, &set);
        Ok(())
    }
    fn toggle(vm: &mut Vm, this: ObjRef, token: String, force: Option<bool>) -> JsResult<bool> {
        validate_token(vm, &token)?;
        let (el, attr, mut set) = tokens(vm, this)?;
        if set.contains(&token) {
            if force != Some(true) {
                set.retain(|t| *t != token);
                update(vm, el, attr, &set);
                return Ok(false);
            }
            return Ok(true);
        }
        if force != Some(false) {
            set.push(token);
            update(vm, el, attr, &set);
            return Ok(true);
        }
        Ok(false)
    }
    fn replace(vm: &mut Vm, this: ObjRef, token: String, new_token: String) -> JsResult<bool> {
        validate_token(vm, &token)?;
        validate_token(vm, &new_token)?;
        let (el, attr, set) = tokens(vm, this)?;
        if !set.contains(&token) {
            return Ok(false);
        }
        let mut placed = false;
        let mut out = Vec::with_capacity(set.len());
        for t in set {
            if t == token || t == new_token {
                if !placed {
                    out.push(new_token.clone());
                    placed = true;
                }
            } else {
                out.push(t);
            }
        }
        let set = out;
        update(vm, el, attr, &set);
        Ok(true)
    }
    fn supports(vm: &mut Vm, this: ObjRef, token: String) -> JsResult<bool> {
        let (_, attr) = token_target(vm, this)?;
        let supported: &[&str] = match attr {
            "rel" => &[
                "alternate",
                "stylesheet",
                "icon",
                "next",
                "prev",
                "preload",
                "prefetch",
                "modulepreload",
                "noopener",
                "noreferrer",
                "opener",
                "dns-prefetch",
                "preconnect",
                "search",
                "help",
                "license",
                "author",
                "bookmark",
                "external",
                "nofollow",
                "tag",
                "manifest",
                "expect",
            ],
            "sandbox" => &[
                "allow-downloads",
                "allow-forms",
                "allow-modals",
                "allow-orientation-lock",
                "allow-pointer-lock",
                "allow-popups",
                "allow-popups-to-escape-sandbox",
                "allow-presentation",
                "allow-same-origin",
                "allow-scripts",
                "allow-top-navigation",
                "allow-top-navigation-by-user-activation",
                "allow-top-navigation-to-custom-protocols",
            ],
            _ => {
                return Err(vm.type_error(&format!(
                    "DOMTokenList has no supported tokens for the '{attr}' attribute."
                )));
            }
        };
        let t = token.to_ascii_lowercase();
        Ok(supported.contains(&t.as_str()))
    }
    fn indexed_len(vm: &mut Vm, this: ObjRef) -> JsResult<u32> {
        <Imp as DOMTokenListMethods>::length(vm, this)
    }
    fn indexed_get(vm: &mut Vm, this: ObjRef, index: u32) -> JsResult<Option<Value>> {
        Ok(tokens(vm, this)?
            .2
            .into_iter()
            .nth(index as usize)
            .map(|s| Value::str(&s)))
    }
}

// ------------------------------------------------------------ DOMStringMap

/// Payload of `DOMStringMap` objects (`dataset`).
#[derive(Debug)]
pub struct StringMapData {
    element: NodeId,
}

impl HostPayload for StringMapData {
    fn externals(&self, report: &mut dyn FnMut(u64)) {
        report(self.element.to_bits());
    }
}

/// `HTMLElement.dataset`.
pub fn dataset(vm: &mut Vm, el: NodeId) -> JsResult<ObjRef> {
    let v = rt::wrap::cached(vm, el, "dataset", |vm| {
        let proto = rt::interface_proto(vm, &DOM_STRING_MAP_SPEC);
        let mut hd = HostData::new(&DOM_STRING_MAP_CLASS);
        hd.payload = Some(Box::new(StringMapData { element: el }));
        Ok(Value::Object(vm.new_object_with(
            Some(proto),
            ObjectKind::Host(Box::new(hd)),
        )))
    })?;
    rt::conv::object(vm, &v)
}

fn map_el(vm: &mut Vm, this: ObjRef) -> JsResult<NodeId> {
    match vm
        .host_data(this)
        .and_then(|h| h.payload::<StringMapData>())
    {
        Some(d) => Ok(d.element),
        None => Err(vm.type_error("Illegal invocation")),
    }
}

/// `data-foo-bar` → `fooBar`.
fn attr_to_prop(name: &str) -> Option<String> {
    let rest = name.strip_prefix("data-")?;
    if rest.chars().any(|c| c.is_ascii_uppercase()) {
        return None;
    }
    let mut out = String::new();
    let mut chars = rest.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '-'
            && let Some(&n) = chars.peek()
            && n.is_ascii_lowercase()
        {
            out.push(n.to_ascii_uppercase());
            chars.next();
        } else {
            out.push(c);
        }
    }
    Some(out)
}

impl DOMStringMapMethods for Imp {
    fn supported_names(vm: &mut Vm, this: ObjRef) -> JsResult<Vec<String>> {
        let el = map_el(vm, this)?;
        Ok(with_dom(vm, |d| {
            d.element(el)
                .map(|e| {
                    e.attributes
                        .iter()
                        .filter(|a| a.namespace.is_none())
                        .filter_map(|a| attr_to_prop(&a.local_name))
                        .collect()
                })
                .unwrap_or_default()
        }))
    }
    fn named_get(vm: &mut Vm, this: ObjRef, name: &str) -> JsResult<Option<Value>> {
        let el = map_el(vm, this)?;
        Ok(with_dom(vm, |d| {
            d.element(el).and_then(|e| {
                e.attributes
                    .iter()
                    .filter(|a| a.namespace.is_none())
                    .find(|a| attr_to_prop(&a.local_name).as_deref() == Some(name))
                    .map(|a| Value::str(&a.value))
            })
        }))
    }
    fn named_set(vm: &mut Vm, this: ObjRef, name: &str, value: &Value) -> JsResult<()> {
        let el = map_el(vm, this)?;
        let bytes = name.as_bytes();
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'-' && bytes.get(i + 1).is_some_and(u8::is_ascii_lowercase) {
                return Err(rt::dom_exception(
                    vm,
                    "SyntaxError",
                    "'-' followed by a lowercase letter is not allowed.",
                ));
            }
        }
        let mut attr = String::from("data-");
        for c in name.chars() {
            if c.is_ascii_uppercase() {
                attr.push('-');
                attr.push(c.to_ascii_lowercase());
            } else {
                attr.push(c);
            }
        }
        let v = rt::conv::dom_string(vm, value, false)?;
        // `[CEReactions]` legacy named setter.
        rt::ce_reactions(vm, |vm| crate::dom::attrs::set_attribute(vm, el, &attr, &v))
    }
    fn named_delete(vm: &mut Vm, this: ObjRef, name: &str) -> JsResult<bool> {
        let el = map_el(vm, this)?;
        let mut attr = String::from("data-");
        for c in name.chars() {
            if c.is_ascii_uppercase() {
                attr.push('-');
                attr.push(c.to_ascii_lowercase());
            } else {
                attr.push(c);
            }
        }
        rt::ce_reactions(vm, |vm| {
            crate::dom::attrs::remove_attribute_by_name(vm, el, &attr);
            Ok(true)
        })
    }
}

/// Helper used by `getElementsBy*` implementations.
pub fn collection(vm: &mut Vm, kind: CollectionKind) -> ObjRef {
    new_html_collection(vm, kind)
}

/// Creates a live collection with a derived interface
/// (`HTMLFormControlsCollection`, `HTMLOptionsCollection`).
pub fn new_collection_of(
    vm: &mut Vm,
    kind: CollectionKind,
    spec: &'static rt::InterfaceSpec,
    class: &'static rt::HostClass,
) -> ObjRef {
    let proto = rt::interface_proto(vm, spec);
    let mut hd = HostData::new(class);
    hd.payload = Some(Box::new(CollectionData {
        kind,
        cache: RefCell::new(Cache::default()),
    }));
    vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(hd)))
}

/// The kind of a collection object.
pub fn kind_of(vm: &Vm, o: ObjRef) -> Option<CollectionKind> {
    vm.host_data(o)?
        .payload::<CollectionData>()
        .map(|c| c.kind.clone())
}

/// A static `RadioNodeList` (form named access with several matches).
pub fn new_radio_node_list(vm: &mut Vm, nodes: Vec<NodeId>) -> ObjRef {
    let proto = rt::interface_proto(vm, &crate::generated::RADIO_NODE_LIST_SPEC);
    let mut hd = HostData::new(&crate::generated::RADIO_NODE_LIST_CLASS);
    hd.payload = Some(Box::new(NodeListData {
        kind: ListKind::Static(nodes),
        cache: RefCell::new(Cache::default()),
    }));
    vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(hd)))
}

/// The nodes of a static node list object.
pub fn static_nodes(vm: &Vm, o: ObjRef) -> Vec<NodeId> {
    match vm.host_data(o).and_then(|h| h.payload::<NodeListData>()) {
        Some(NodeListData {
            kind: ListKind::Static(v),
            ..
        }) => v.clone(),
        _ => Vec::new(),
    }
}

/// Whether `node` is an element.
pub fn is_element(vm: &Vm, node: NodeId) -> bool {
    with_dom(vm, |d| matches!(d.data(node), NodeData::Element(_)))
}

/// Mutable DOM access for collections that create nodes.
pub fn touch(vm: &Vm) {
    with_dom_mut(vm, |d| d.bump_version());
}
