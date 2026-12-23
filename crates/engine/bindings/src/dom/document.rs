//! `Document`, `XMLDocument` and `DOMImplementation`.
//!
//! <https://dom.spec.whatwg.org/#interface-document>

use rustomium_dom::{DocumentMode, Namespace, NodeData, NodeId, NodeType};

use crate::Imp;
use crate::dom::collections::{CollectionKind, ListKind, new_html_collection, new_node_list};
use crate::dom::element;
use crate::dom::names::{self, NameContext};
use crate::dom::node::{self as nodes, with_dom, with_dom_mut};
use crate::generated::{
    DOM_IMPLEMENTATION_CLASS, DOM_IMPLEMENTATION_SPEC, DOMImplementationMethods, DocumentMethods,
    XMLDocumentMethods, enums, unions,
};
use crate::rt::{self, HostData, HostPayload, JsResult, ObjRef, ObjectKind, Value, Vm};
use crate::state::env;

/// The document's URL.
pub fn document_url(vm: &Vm, doc: NodeId) -> String {
    with_dom(vm, |d| {
        d.document_data(doc)
            .and_then(|x| x.url.as_deref().map(str::to_owned))
            .unwrap_or_else(|| "about:blank".to_owned())
    })
}

/// The URL whose cookies `document.cookie` of `doc` reads and writes, or
/// `None` for a cookie-averse document (no browsing context, or not an
/// `http(s)` URL).
///
/// <https://html.spec.whatwg.org/multipage/dom.html#cookie-averse-document-object>
pub(crate) fn cookie_url(vm: &Vm, doc: NodeId) -> Option<String> {
    crate::frames::window_ids_for_document(&env(vm), doc)?;
    let url = document_url(vm, doc);
    (url.starts_with("https:") || url.starts_with("http:")).then_some(url)
}

/// `document.cookie`'s serialization: `name=value` pairs (just the value
/// for a nameless cookie) joined by `"; "`, in the given order.
pub(crate) fn serialize_cookies(list: &[crate::view::CookieInfo]) -> String {
    let mut out = String::new();
    for c in list {
        if !out.is_empty() {
            out.push_str("; ");
        }
        if !c.name.is_empty() {
            out.push_str(&c.name);
            out.push('=');
        }
        out.push_str(&c.value);
    }
    out
}

/// The `document.domain` setter: checks that `doc` has a browsing context
/// that is not sandboxed (the sandboxed `document.domain` browsing
/// context flag, set by any `sandbox` attribute up the frame chain), that
/// the `document-domain` permissions policy allows it, and that `value`
/// is the effective domain or a parent domain of it that is not a public
/// suffix; then sets the domain of the document's origin.
///
/// Agent clusters are site-keyed (see
/// [`crate::frames::same_origin_domain`]), so the domain always takes
/// effect: there is no origin-keyed bail-out (`Origin-Agent-Cluster`
/// response headers are not read).
///
/// <https://html.spec.whatwg.org/multipage/browsers.html#dom-document-domain>
pub(crate) fn set_document_domain(vm: &mut Vm, doc: NodeId, value: &str) -> JsResult<()> {
    let security = |vm: &mut Vm, msg: &str| {
        Err(rt::dom_exception(
            vm,
            "SecurityError",
            &format!("Failed to set the 'domain' property on 'Document': {msg}"),
        ))
    };
    let env = env(vm);
    let Some(w) = crate::frames::window_for_document(&env, doc) else {
        return security(vm, "The document has no browsing context.");
    };
    let mut cur = Some(w.clone());
    let mut depth = 0;
    while let Some(x) = cur {
        if x.sandbox.get().active {
            return security(vm, "Assignment is forbidden for sandboxed iframes.");
        }
        depth += 1;
        if depth > crate::frames::MAX_FRAME_DEPTH + 1 {
            break;
        }
        cur = x
            .parent
            .and_then(|p| crate::frames::window_for_global(&env, p));
    }
    // An out-of-process frame: its iframe's attributes come from the
    // browser.
    if crate::oopif::context(&env).is_some_and(|c| c.sandbox.is_some()) {
        return security(vm, "Assignment is forbidden for sandboxed iframes.");
    }
    if !crate::browser::document_domain_allowed(&env, doc) {
        return security(
            vm,
            "Access to 'document.domain' is disallowed by permissions policy.",
        );
    }
    let origin = w.origin.borrow().clone();
    let effective = crate::frames::window_domain(&w)
        .and_then(|d| crate::frames::origin_host(&format!("http://{d}")))
        .or_else(|| crate::frames::origin_host(&origin))
        .filter(|h| !h.is_empty());
    let Some(effective) = effective else {
        return security(vm, "The document's origin has no domain.");
    };
    let Some(host) = effective.registrable_domain_suffix(value) else {
        return security(vm, &format!("'{value}' is not a suffix of '{effective}'."));
    };
    // `about:blank` and `about:srcdoc` documents share their creator's
    // origin (the same origin object): the domain applies to the whole
    // group of such same-origin frames around this document.
    let windows = env.windows.borrow();
    let inherits = |x: &crate::state::WindowInfo| {
        *x.origin.borrow() == origin
            && x.document.get().is_some_and(|d| {
                with_dom(vm, |dom| {
                    dom.document_data(d).is_none_or(|data| {
                        data.url.as_deref().is_none_or(|u| u.starts_with("about:"))
                    })
                })
            })
    };
    let mut root = w.clone();
    for _ in 0..=crate::frames::MAX_FRAME_DEPTH {
        let Some(p) = root
            .parent
            .and_then(|p| windows.iter().find(|x| x.global == p))
        else {
            break;
        };
        if !inherits(&root) || *p.origin.borrow() != origin {
            break;
        }
        root = p.clone();
    }
    let mut group = vec![root.global];
    let mut i = 0;
    while i < group.len() && group.len() <= 64 {
        let g = group[i];
        for x in windows.iter() {
            if x.parent == Some(g) && inherits(x) && !group.contains(&x.global) {
                group.push(x.global);
            }
        }
        i += 1;
    }
    let host = host.to_string();
    for x in windows.iter().filter(|x| group.contains(&x.global)) {
        if let Some(d) = x.document.get() {
            *x.domain.borrow_mut() = Some((d, host.clone()));
        }
    }
    Ok(())
}

/// The document base URL: that of the first `<base href>`, unless a policy
/// refuses it, else the fallback base URL.
pub fn document_base_url(vm: &Vm, doc: NodeId) -> String {
    let fallback = fallback_base_url(vm, doc);
    crate::view::base_element_url(vm, doc, &fallback).unwrap_or(fallback)
}

/// The fallback base URL of `doc`.
pub(crate) fn fallback_base_url(vm: &Vm, doc: NodeId) -> String {
    let url = document_url(vm, doc);
    // The fallback base URL of `about:blank` / `about:srcdoc` frame
    // documents is their container document's base URL.
    if url == "about:blank" || url == "about:srcdoc" {
        let stored = with_dom(vm, |d| {
            d.document_data(doc)
                .and_then(|x| x.fallback_base_url.as_deref().map(str::to_owned))
        });
        if let Some(b) = stored {
            return b;
        }
        let env = crate::state::env(vm);
        let parent_doc = crate::frames::window_for_document(&env, doc)
            .and_then(|w| w.frame)
            .map(|f| env.dom.borrow().node_document(f));
        if let Some(p) = parent_doc
            && p != doc
        {
            return document_base_url(vm, p);
        }
    }
    url
}

/// Whether `doc`'s visibility state is `hidden`: documents of this
/// runtime's windows follow the page's (see [`crate::view::set_page_hidden`]);
/// documents without a browsing context (`createHTMLDocument`,
/// `DOMParser`) keep their initial state, `hidden`.
pub fn document_hidden(vm: &Vm, doc: NodeId) -> bool {
    let env = env(vm);
    if crate::frames::window_ids_for_document(&env, doc).is_none() {
        return true;
    }
    env.state.borrow().hidden
}

fn title_element(d: &rustomium_dom::Dom, doc: NodeId) -> Option<NodeId> {
    let root = d.document_element(doc)?;
    d.descendants(root).find(|&n| d.is_html_element(n, "title"))
}

fn html_child(d: &rustomium_dom::Dom, doc: NodeId, names: &[&str]) -> Option<NodeId> {
    let root = d.document_element(doc)?;
    if !d.is_html_element(root, "html") {
        return None;
    }
    d.element_children(root)
        .find(|&c| names.iter().any(|n| d.is_html_element(c, n)))
}

fn collection(vm: &mut Vm, doc: NodeId, key: &str, kind: CollectionKind) -> JsResult<ObjRef> {
    let v = rt::wrap::cached(vm, doc, key, |vm| {
        Ok(Value::Object(new_html_collection(vm, kind)))
    })?;
    rt::conv::object(vm, &v)
}

/// Payload of `DOMImplementation`: its document.
#[derive(Debug)]
pub struct ImplementationData {
    document: NodeId,
}

impl HostPayload for ImplementationData {
    fn externals(&self, report: &mut dyn FnMut(u64)) {
        report(self.document.to_bits());
    }
}

/// Creates a new document of the given kind.
pub fn new_document(vm: &mut Vm, xml: bool, content_type: &str) -> NodeId {
    let url: Option<Box<str>> = None;
    with_dom_mut(vm, |d| {
        let doc = d.create_document();
        if let Some(data) = d.document_data_mut(doc) {
            data.xml = xml;
            data.content_type = Some(content_type.into());
            data.url = url;
        }
        doc
    })
}

fn creation_is(options: unions::DomStringOrElementCreationOptions) -> Option<String> {
    match options {
        unions::DomStringOrElementCreationOptions::ElementCreationOptions(o) => o.is,
        unions::DomStringOrElementCreationOptions::DomString(_) => None,
    }
}

fn create_element(vm: &mut Vm, doc: NodeId, local: String, is: Option<String>) -> JsResult<NodeId> {
    if !names::valid_element_local_name(&local) {
        return Err(rt::dom_exception(
            vm,
            "InvalidCharacterError",
            &format!("'{local}' is not a valid element name."),
        ));
    }
    let (ns, local) = with_dom(vm, |d| {
        let html = d.is_html_document(doc);
        let xhtml = d.document_data(doc).and_then(|x| x.content_type.as_deref())
            == Some("application/xhtml+xml");
        let local = if html {
            local.to_ascii_lowercase()
        } else {
            local
        };
        ((html || xhtml).then_some(Namespace::Html), local)
    });
    crate::dom::custom_elements::create_element(vm, doc, ns, None, &local, is, true)
}

fn create_element_ns(
    vm: &mut Vm,
    doc: NodeId,
    ns: Option<String>,
    qname: &str,
    is: Option<String>,
) -> JsResult<NodeId> {
    let (ns, prefix, local) = names::validate_and_extract(vm, ns, qname, NameContext::Element)?;
    crate::dom::custom_elements::create_element(vm, doc, ns, prefix, &local, is, true)
}

/// The names an element has on its document (HTML "named properties" of
/// `Document`): the `name` of `embed`, `form`, `iframe`, `img` and
/// `object` elements, the `id` of `object` elements, and the `id` of `img`
/// elements that also have a non-empty `name`. Ids first (the order of
/// the supported property names).
pub(crate) fn document_named_keys(e: &rustomium_dom::ElementData) -> [Option<&str>; 2] {
    if e.namespace != Some(Namespace::Html) {
        return [None, None];
    }
    let name = e.attribute("name");
    match &*e.local_name {
        "embed" | "form" | "iframe" => [None, name],
        "object" => [e.attribute("id"), name],
        "img" if name.is_some_and(|n| !n.is_empty()) => [e.attribute("id"), name],
        _ => [None, None],
    }
}

/// Whether the element `n` is named `name` on its document (see
/// [`document_named_keys`]).
pub(crate) fn document_named(d: &rustomium_dom::Dom, n: NodeId, name: &str) -> bool {
    !name.is_empty()
        && d.element(n)
            .is_some_and(|e| document_named_keys(e).contains(&Some(name)))
}

/// `Document`'s named getter: `undefined` (`None`) when no element is
/// named `name`, the content window of a lone `iframe`, a lone element,
/// or a live `HTMLCollection` of the elements so named.
///
/// <https://html.spec.whatwg.org/multipage/dom.html#dom-document-nameditem>
fn document_named_item(vm: &mut Vm, doc: NodeId, name: &str) -> Option<Value> {
    if name.is_empty() {
        return None;
    }
    let env = env(vm);
    let all = with_dom(vm, |d| {
        if !d.contains(doc) {
            return Vec::new();
        }
        // (A fast "no" for the names nothing has.)
        let first = crate::dom::idmap::lookup(
            &mut env.lookups.document_names.borrow_mut(),
            d,
            doc,
            document_named_keys,
            name,
        );
        if first.is_none() {
            return Vec::new();
        }
        d.descendants(doc)
            .filter(|&n| document_named(d, n, name))
            .take(2)
            .collect()
    });
    match all.as_slice() {
        [] => None,
        [one] => {
            let iframe = with_dom(vm, |d| d.is_html_element(*one, "iframe"));
            if iframe {
                // (A frame without a browsing context: `null`.)
                return Some(
                    crate::frames::frame_content_window(vm, *one)
                        .map_or(Value::Null, Value::Object),
                );
            }
            Some(Value::Object(rt::wrap_node(vm, *one)))
        }
        _ => Some(Value::Object(new_html_collection(
            vm,
            CollectionKind::DocumentNamed(doc, name.to_owned()),
        ))),
    }
}

/// The name of `doc`'s encoding (`document.characterSet`).
pub fn document_encoding(vm: &Vm, doc: NodeId) -> &'static str {
    with_dom(vm, |d| d.document_data(doc).and_then(|x| x.encoding)).unwrap_or("UTF-8")
}

/// The body element of `doc` if it is a `body` (not a `frameset`), whose
/// legacy colour attributes `document.fgColor` & co. reflect.
fn body_for_colors(vm: &Vm, doc: NodeId) -> Option<NodeId> {
    with_dom(vm, |d| {
        html_child(d, doc, &["body", "frameset"]).filter(|&b| d.is_html_element(b, "body"))
    })
}

/// `document.fgColor` & co. (<https://html.spec.whatwg.org/multipage/obsolete.html#dom-document-fgcolor>):
/// the body element's content attribute `attr`, or "".
fn body_color(vm: &mut Vm, doc: NodeId, attr: &str) -> String {
    body_for_colors(vm, doc)
        .and_then(|b| crate::dom::attrs::get_attribute(vm, b, attr))
        .unwrap_or_default()
}

/// Setter of `document.fgColor` & co.: sets the body element's attribute
/// (nothing without a `body` element).
fn set_body_color(vm: &mut Vm, doc: NodeId, attr: &str, value: &str) {
    if let Some(b) = body_for_colors(vm, doc) {
        crate::dom::attrs::set_attribute_value(vm, b, attr, value);
    }
}

impl DocumentMethods for Imp {
    /// `Document.parseHTMLUnsafe(html)`: a new HTML document parsed from
    /// `html` (scripting disabled, URL `about:blank`).
    fn parse_html_unsafe(
        vm: &mut Vm,
        html: String,
        _options: crate::generated::dicts::ParseHTMLUnsafeOptions,
    ) -> JsResult<NodeId> {
        let doc = with_dom_mut(vm, |d| {
            let doc = rustomium_dom::parse_document(
                d,
                &html,
                rustomium_dom::ParseOptions {
                    scripting: false,
                    iframe_srcdoc: false,
                },
            );
            if let Some(x) = d.document_data_mut(doc) {
                x.content_type = Some("text/html".into());
            }
            doc
        });
        crate::trusted_types::note_parsed_scripts(vm, doc);
        Ok(doc)
    }
    fn move_before(vm: &mut Vm, this: NodeId, node: NodeId, child: Option<NodeId>) -> JsResult<()> {
        crate::dom::mutation::move_before(vm, node, this, child)
    }
    /// `createNSResolver(nodeResolver)` (legacy): returns its argument.
    fn create_ns_resolver(_vm: &mut Vm, _this: NodeId, node_resolver: NodeId) -> JsResult<NodeId> {
        Ok(node_resolver)
    }

    fn supported_names(vm: &mut Vm, this: NodeId) -> JsResult<Vec<String>> {
        Ok(with_dom(vm, |d| {
            let mut out: Vec<String> = Vec::new();
            let mut seen = std::collections::HashSet::new();
            if !d.contains(this) {
                return out;
            }
            for n in d.descendants(this) {
                let Some(e) = d.element(n) else { continue };
                for v in document_named_keys(e).into_iter().flatten() {
                    if !v.is_empty() && seen.insert(v.to_owned()) {
                        out.push(v.to_owned());
                    }
                }
            }
            out
        }))
    }
    fn named_get(vm: &mut Vm, this: NodeId, name: &str) -> JsResult<Option<Value>> {
        Ok(document_named_item(vm, this, name))
    }
    fn create_range(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        Ok(crate::dom::range::new_range(
            vm,
            rustomium_dom::RangeBounds::collapsed_at(rustomium_dom::BoundaryPoint::new(this, 0)),
        ))
    }
    fn get_selection(vm: &mut Vm, this: NodeId) -> JsResult<Option<ObjRef>> {
        crate::dom::selection::get_selection(vm, this)
    }
    fn constructor(vm: &mut Vm, proto: ObjRef) -> JsResult<ObjRef> {
        let doc = new_document(vm, true, "application/xml");
        Ok(rt::wrap::wrap_node_with_proto(vm, doc, proto))
    }
    fn implementation(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        let v = rt::wrap::cached(vm, this, "implementation", |vm| {
            let proto = rt::interface_proto(vm, &DOM_IMPLEMENTATION_SPEC);
            let mut hd = HostData::new(&DOM_IMPLEMENTATION_CLASS);
            hd.payload = Some(Box::new(ImplementationData { document: this }));
            Ok(Value::Object(vm.new_object_with(
                Some(proto),
                ObjectKind::Host(Box::new(hd)),
            )))
        })?;
        rt::conv::object(vm, &v)
    }
    fn url(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(document_url(vm, this))
    }
    fn document_uri(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(document_url(vm, this))
    }
    fn compat_mode(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(match with_dom(vm, |d| d.document_mode(this)) {
            DocumentMode::Quirks => "BackCompat",
            _ => "CSS1Compat",
        }
        .to_owned())
    }
    fn character_set(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(document_encoding(vm, this).into())
    }
    fn charset(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(document_encoding(vm, this).into())
    }
    fn input_encoding(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(document_encoding(vm, this).into())
    }
    fn content_type(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(with_dom(vm, |d| {
            let data = d.document_data(this);
            match data.and_then(|x| x.content_type.as_deref()) {
                Some(c) => c.to_owned(),
                None if data.is_some_and(|x| x.xml) => "application/xml".into(),
                None => "text/html".into(),
            }
        }))
    }
    fn doctype(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(with_dom(vm, |d| d.doctype(this)))
    }
    fn document_element(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(with_dom(vm, |d| d.document_element(this)))
    }
    fn location(vm: &mut Vm, this: NodeId) -> JsResult<Option<ObjRef>> {
        match crate::frames::window_for_document(&env(vm), this) {
            Some(w) => crate::dom::window::location_object_of(vm, w.global).map(Some),
            None => Ok(None),
        }
    }
    // https://html.spec.whatwg.org/multipage/browsers.html#dom-document-domain
    fn domain(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(crate::frames::effective_domain(vm, this).unwrap_or_default())
    }
    fn set_domain(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        set_document_domain(vm, this, &value)
    }
    fn referrer(_vm: &mut Vm, _this: NodeId) -> JsResult<String> {
        Ok(String::new())
    }
    // https://html.spec.whatwg.org/multipage/dom.html#dom-document-cookie
    fn cookie(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        let Some(url) = cookie_url(vm, this) else {
            return Ok(String::new());
        };
        let Some(host) = crate::view::host_of(vm) else {
            return Ok(String::new());
        };
        Ok(serialize_cookies(&host.cookies(&url)))
    }
    fn set_cookie(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        if let Some(url) = cookie_url(vm, this)
            && let Some(host) = crate::view::host_of(vm)
        {
            host.set_cookie(&url, &value);
        }
        Ok(())
    }
    fn last_modified(_vm: &mut Vm, _this: NodeId) -> JsResult<String> {
        Ok("01/01/1970 00:00:00".into())
    }
    fn ready_state(vm: &mut Vm, this: NodeId) -> JsResult<enums::DocumentReadyState> {
        let s = env(vm).hooks().map_or("complete", |h| h.ready_state(this));
        Ok(enums::DocumentReadyState::parse(s).unwrap_or(enums::DocumentReadyState::Complete))
    }
    fn title(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(with_dom(vm, |d| {
            let Some(t) = title_element(d, this) else {
                return String::new();
            };
            let text = d.text_content(t).unwrap_or_default();
            text.split(['\t', '\n', '\x0C', '\r', ' '])
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        }))
    }
    fn set_title(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        let existing = with_dom(vm, |d| title_element(d, this));
        let target = match existing {
            Some(t) => t,
            None => {
                let Some(head) = with_dom(vm, |d| html_child(d, this, &["head"])) else {
                    return Ok(());
                };
                let t = with_dom_mut(vm, |d| d.create_html_element(this, "title"));
                crate::dom::mutation::append(vm, t, head)?;
                t
            }
        };
        nodes::string_replace_all(vm, target, &value);
        Ok(())
    }
    fn custom_element_registry(vm: &mut Vm, this: NodeId) -> JsResult<Option<ObjRef>> {
        Ok(crate::dom::custom_elements::document_registry(vm, this))
    }
    fn fg_color(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(body_color(vm, this, "text"))
    }
    fn set_fg_color(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        set_body_color(vm, this, "text", &value);
        Ok(())
    }
    fn link_color(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(body_color(vm, this, "link"))
    }
    fn set_link_color(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        set_body_color(vm, this, "link", &value);
        Ok(())
    }
    fn vlink_color(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(body_color(vm, this, "vlink"))
    }
    fn set_vlink_color(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        set_body_color(vm, this, "vlink", &value);
        Ok(())
    }
    fn alink_color(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(body_color(vm, this, "alink"))
    }
    fn set_alink_color(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        set_body_color(vm, this, "alink", &value);
        Ok(())
    }
    fn bg_color(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        Ok(body_color(vm, this, "bgcolor"))
    }
    fn set_bg_color(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        set_body_color(vm, this, "bgcolor", &value);
        Ok(())
    }
    fn dir(vm: &mut Vm, this: NodeId) -> JsResult<String> {
        let root = with_dom(vm, |d| d.document_element(this));
        Ok(root
            .and_then(|r| crate::dom::attrs::get_attribute(vm, r, "dir"))
            .unwrap_or_default())
    }
    fn set_dir(vm: &mut Vm, this: NodeId, value: String) -> JsResult<()> {
        if let Some(r) = with_dom(vm, |d| d.document_element(this)) {
            crate::dom::attrs::set_attribute_value(vm, r, "dir", &value);
        }
        Ok(())
    }
    fn body(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(with_dom(vm, |d| html_child(d, this, &["body", "frameset"])))
    }
    fn set_body(vm: &mut Vm, this: NodeId, value: Option<NodeId>) -> JsResult<()> {
        let ok = value.is_some_and(|v| {
            with_dom(vm, |d| {
                d.is_html_element(v, "body") || d.is_html_element(v, "frameset")
            })
        });
        let Some(new) = value.filter(|_| ok) else {
            return Err(rt::dom_exception(
                vm,
                "HierarchyRequestError",
                "The new body must be a body or frameset element.",
            ));
        };
        let old = with_dom(vm, |d| html_child(d, this, &["body", "frameset"]));
        if old == Some(new) {
            return Ok(());
        }
        match old {
            Some(old) => {
                let parent = with_dom(vm, |d| d.parent(old)).unwrap_or(this);
                crate::dom::mutation::replace(vm, new, old, parent)?;
            }
            None => {
                let Some(root) = with_dom(vm, |d| d.document_element(this)) else {
                    return Err(rt::dom_exception(
                        vm,
                        "HierarchyRequestError",
                        "There is no document element.",
                    ));
                };
                crate::dom::mutation::append(vm, new, root)?;
            }
        }
        Ok(())
    }
    fn head(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(with_dom(vm, |d| html_child(d, this, &["head"])))
    }
    fn images(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        collection(
            vm,
            this,
            "images",
            CollectionKind::Html(this, &["img"], None),
        )
    }
    fn embeds(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        collection(
            vm,
            this,
            "embeds",
            CollectionKind::Html(this, &["embed"], None),
        )
    }
    fn plugins(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        collection(
            vm,
            this,
            "embeds",
            CollectionKind::Html(this, &["embed"], None),
        )
    }
    fn links(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        collection(
            vm,
            this,
            "links",
            CollectionKind::Html(this, &["a", "area"], Some("href")),
        )
    }
    fn forms(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        collection(
            vm,
            this,
            "forms",
            CollectionKind::Html(this, &["form"], None),
        )
    }
    fn scripts(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        collection(
            vm,
            this,
            "scripts",
            CollectionKind::Html(this, &["script"], None),
        )
    }
    fn anchors(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        collection(
            vm,
            this,
            "anchors",
            CollectionKind::Html(this, &["a"], Some("name")),
        )
    }
    fn applets(vm: &mut Vm, this: NodeId) -> JsResult<ObjRef> {
        collection(vm, this, "applets", CollectionKind::Html(this, &[], None))
    }
    fn current_script(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        Ok(env(vm).hooks().and_then(|h| h.current_script(this)))
    }
    fn default_view(vm: &mut Vm, this: NodeId) -> JsResult<Option<ObjRef>> {
        Ok(crate::frames::window_ids_for_document(&env(vm), this).map(|(_, g)| g))
    }
    fn design_mode(_vm: &mut Vm, _this: NodeId) -> JsResult<String> {
        Ok("off".into())
    }
    fn set_design_mode(_vm: &mut Vm, _this: NodeId, _value: String) -> JsResult<()> {
        Ok(())
    }
    fn hidden(vm: &mut Vm, this: NodeId) -> JsResult<bool> {
        Ok(document_hidden(vm, this))
    }
    fn visibility_state(vm: &mut Vm, this: NodeId) -> JsResult<enums::DocumentVisibilityState> {
        Ok(if document_hidden(vm, this) {
            enums::DocumentVisibilityState::Hidden
        } else {
            enums::DocumentVisibilityState::Visible
        })
    }
    fn active_element(vm: &mut Vm, this: NodeId) -> JsResult<Option<NodeId>> {
        if crate::frames::window_ids_for_document(&env(vm), this).is_none() {
            return Ok(None);
        }
        if let Some(f) = crate::view::focused(vm)
            && with_dom(vm, |d| d.node_document(f) == this)
        {
            return Ok(Some(f));
        }
        Ok(with_dom(vm, |d| {
            html_child(d, this, &["body", "frameset"]).or_else(|| d.document_element(this))
        }))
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
    fn get_elements_by_tag_name(
        vm: &mut Vm,
        this: NodeId,
        qualified_name: String,
    ) -> JsResult<ObjRef> {
        Ok(element::by_tag_name(vm, this, qualified_name))
    }
    fn get_elements_by_tag_name_ns(
        vm: &mut Vm,
        this: NodeId,
        namespace: Option<String>,
        local_name: String,
    ) -> JsResult<ObjRef> {
        Ok(element::by_tag_name_ns(vm, this, namespace, local_name))
    }
    fn get_elements_by_class_name(
        vm: &mut Vm,
        this: NodeId,
        class_names: String,
    ) -> JsResult<ObjRef> {
        Ok(element::by_class_name(vm, this, &class_names))
    }
    fn create_element(
        vm: &mut Vm,
        this: NodeId,
        local_name: String,
        options: unions::DomStringOrElementCreationOptions,
    ) -> JsResult<NodeId> {
        create_element(vm, this, local_name, creation_is(options))
    }
    fn create_element_ns(
        vm: &mut Vm,
        this: NodeId,
        namespace: Option<String>,
        qualified_name: String,
        options: unions::DomStringOrElementCreationOptions,
    ) -> JsResult<NodeId> {
        create_element_ns(vm, this, namespace, &qualified_name, creation_is(options))
    }
    fn create_document_fragment(vm: &mut Vm, this: NodeId) -> JsResult<NodeId> {
        Ok(with_dom_mut(vm, |d| d.create_document_fragment(this)))
    }
    fn create_text_node(vm: &mut Vm, this: NodeId, data: String) -> JsResult<NodeId> {
        Ok(with_dom_mut(vm, |d| d.create_text(this, &data)))
    }
    fn create_cdata_section(vm: &mut Vm, this: NodeId, data: String) -> JsResult<NodeId> {
        if with_dom(vm, |d| d.is_html_document(this)) {
            return Err(rt::dom_exception(
                vm,
                "NotSupportedError",
                "CDATA sections are not supported in HTML documents.",
            ));
        }
        if data.contains("]]>") {
            return Err(rt::dom_exception(
                vm,
                "InvalidCharacterError",
                "The data contains ']]>'.",
            ));
        }
        Ok(with_dom_mut(vm, |d| d.create_text(this, &data)))
    }
    fn create_comment(vm: &mut Vm, this: NodeId, data: String) -> JsResult<NodeId> {
        Ok(with_dom_mut(vm, |d| d.create_comment(this, &data)))
    }
    fn create_processing_instruction(
        vm: &mut Vm,
        this: NodeId,
        target: String,
        data: String,
    ) -> JsResult<NodeId> {
        if !names::is_xml_name(&target) || data.contains("?>") {
            return Err(rt::dom_exception(
                vm,
                "InvalidCharacterError",
                "Invalid processing instruction target or data.",
            ));
        }
        Ok(with_dom_mut(vm, |d| {
            d.create_processing_instruction(this, &target, &data)
        }))
    }
    fn import_node(
        vm: &mut Vm,
        this: NodeId,
        node: NodeId,
        options: unions::BooleanOrImportNodeOptions,
    ) -> JsResult<NodeId> {
        let deep = match options {
            unions::BooleanOrImportNodeOptions::Boolean(b) => b,
            unions::BooleanOrImportNodeOptions::ImportNodeOptions(o) => !o.self_only,
        };
        if with_dom(vm, |d| d.node_type(node)) == NodeType::Document {
            return Err(rt::dom_exception(
                vm,
                "NotSupportedError",
                "Documents cannot be imported.",
            ));
        }
        if with_dom(vm, |d| d.is_shadow_root(node)) {
            return Err(rt::dom_exception(
                vm,
                "NotSupportedError",
                "ShadowRoot nodes are not clonable.",
            ));
        }
        let copy = with_dom_mut(vm, |d| {
            let copy = d.clone_node(node, deep);
            d.adopt(copy, this);
            copy
        });
        crate::csp::cloned(vm, node, copy);
        crate::trusted_types::scripts_cloned(vm, node, copy);
        crate::dom::custom_elements::after_clone(vm, copy);
        Ok(copy)
    }
    fn adopt_node(vm: &mut Vm, this: NodeId, node: NodeId) -> JsResult<NodeId> {
        match with_dom(vm, |d| d.data(node).clone()) {
            NodeData::Document(_) => {
                return Err(rt::dom_exception(
                    vm,
                    "NotSupportedError",
                    "Documents cannot be adopted.",
                ));
            }
            NodeData::DocumentFragment { .. } if with_dom(vm, |d| d.is_shadow_root(node)) => {
                return Err(rt::dom_exception(
                    vm,
                    "HierarchyRequestError",
                    "Shadow roots cannot be adopted.",
                ));
            }
            NodeData::DocumentFragment { host: Some(_) } => return Ok(node),
            _ => {}
        }
        if with_dom(vm, |d| d.parent(node)).is_some() {
            crate::dom::mutation::remove(vm, node);
        }
        let old = with_dom(vm, |d| d.node_document(node));
        with_dom_mut(vm, |d| d.adopt(node, this));
        crate::dom::custom_elements::adopted(vm, node, old, this);
        Ok(node)
    }
    fn create_attribute(vm: &mut Vm, this: NodeId, local_name: String) -> JsResult<NodeId> {
        if !names::valid_attribute_local_name(&local_name) {
            return Err(rt::dom_exception(
                vm,
                "InvalidCharacterError",
                &format!("'{local_name}' is not a valid attribute name."),
            ));
        }
        Ok(with_dom_mut(vm, |d| {
            let local = if d.is_html_document(this) {
                local_name.to_ascii_lowercase()
            } else {
                local_name
            };
            d.create_attr(this, None, None, &local, "")
        }))
    }
    fn create_attribute_ns(
        vm: &mut Vm,
        this: NodeId,
        namespace: Option<String>,
        qualified_name: String,
    ) -> JsResult<NodeId> {
        let (ns, prefix, local) =
            names::validate_and_extract(vm, namespace, &qualified_name, NameContext::Attribute)?;
        Ok(with_dom_mut(vm, |d| {
            d.create_attr(this, ns, prefix.as_deref(), &local, "")
        }))
    }
    fn create_event(vm: &mut Vm, _this: NodeId, interface: String) -> JsResult<ObjRef> {
        use crate::generated as g;
        let spec: &'static rt::InterfaceSpec = match interface.to_ascii_lowercase().as_str() {
            "beforeunloadevent" => &g::BEFORE_UNLOAD_EVENT_SPEC,
            "compositionevent" => &g::COMPOSITION_EVENT_SPEC,
            "customevent" => &g::CUSTOM_EVENT_SPEC,
            "event" | "events" | "htmlevents" | "svgevents" => &g::EVENT_SPEC,
            "focusevent" => &g::FOCUS_EVENT_SPEC,
            "hashchangeevent" => &g::HASH_CHANGE_EVENT_SPEC,
            "keyboardevent" => &g::KEYBOARD_EVENT_SPEC,
            "mouseevent" | "mouseevents" => &g::MOUSE_EVENT_SPEC,
            "uievent" | "uievents" => &g::UI_EVENT_SPEC,
            "textevent" => &g::COMPOSITION_EVENT_SPEC,
            // With a touch screen ("expose legacy touch event APIs").
            "touchevent" if crate::view::host(vm).is_some_and(|h| h.max_touch_points() > 0) => {
                if let Some(Value::Object(o)) = crate::view::call_hook(vm, "createTouchEvent", &[])?
                {
                    return Ok(o);
                }
                return Err(rt::dom_exception(
                    vm,
                    "NotSupportedError",
                    &format!("The provided event type ('{interface}') is invalid."),
                ));
            }
            _ => {
                return Err(rt::dom_exception(
                    vm,
                    "NotSupportedError",
                    &format!("The provided event type ('{interface}') is invalid."),
                ));
            }
        };
        Ok(crate::dom::events::create_uninitialized(vm, spec))
    }
    fn get_elements_by_name(vm: &mut Vm, this: NodeId, element_name: String) -> JsResult<ObjRef> {
        Ok(new_node_list(vm, ListKind::ByName(this, element_name)))
    }
    fn open(
        vm: &mut Vm,
        this: NodeId,
        _unused1: Option<String>,
        _unused2: Option<String>,
    ) -> JsResult<NodeId> {
        if !with_dom(vm, |d| d.is_html_document(this)) {
            return Err(rt::dom_exception(
                vm,
                "InvalidStateError",
                "Only HTML documents can be opened.",
            ));
        }
        if let Some(h) = env(vm).hooks() {
            h.document_open(vm, this)?;
        }
        Ok(this)
    }
    fn close(vm: &mut Vm, this: NodeId) -> JsResult<()> {
        if !with_dom(vm, |d| d.is_html_document(this)) {
            return Err(rt::dom_exception(
                vm,
                "InvalidStateError",
                "Only HTML documents can be closed.",
            ));
        }
        if let Some(h) = env(vm).hooks() {
            h.document_close(vm, this)?;
        }
        Ok(())
    }
    fn write(vm: &mut Vm, this: NodeId, text: Vec<String>) -> JsResult<()> {
        document_write(vm, this, text.concat())
    }
    fn writeln(vm: &mut Vm, this: NodeId, text: Vec<String>) -> JsResult<()> {
        let mut s = text.concat();
        s.push('\n');
        document_write(vm, this, s)
    }
    fn has_focus(_vm: &mut Vm, _this: NodeId) -> JsResult<bool> {
        Ok(false)
    }
    fn exec_command(
        _vm: &mut Vm,
        _this: NodeId,
        _command_id: String,
        _show_ui: bool,
        _value: String,
    ) -> JsResult<bool> {
        Ok(false)
    }
    fn query_command_enabled(_vm: &mut Vm, _this: NodeId, _c: String) -> JsResult<bool> {
        Ok(false)
    }
    fn query_command_indeterm(_vm: &mut Vm, _this: NodeId, _c: String) -> JsResult<bool> {
        Ok(false)
    }
    fn query_command_state(_vm: &mut Vm, _this: NodeId, _c: String) -> JsResult<bool> {
        Ok(false)
    }
    fn query_command_supported(_vm: &mut Vm, _this: NodeId, _c: String) -> JsResult<bool> {
        Ok(false)
    }
    fn query_command_value(_vm: &mut Vm, _this: NodeId, _c: String) -> JsResult<String> {
        Ok(String::new())
    }
    fn clear(_vm: &mut Vm, _this: NodeId) -> JsResult<()> {
        Ok(())
    }
    fn capture_events(_vm: &mut Vm, _this: NodeId) -> JsResult<()> {
        Ok(())
    }
    fn release_events(_vm: &mut Vm, _this: NodeId) -> JsResult<()> {
        Ok(())
    }
    fn get_element_by_id(
        vm: &mut Vm,
        this: NodeId,
        element_id: String,
    ) -> JsResult<Option<NodeId>> {
        Ok(nodes::get_element_by_id(vm, this, &element_id))
    }
    fn prepend(vm: &mut Vm, this: NodeId, n: Vec<unions::NodeOrDomString>) -> JsResult<()> {
        nodes::prepend(vm, this, n)
    }
    fn append(vm: &mut Vm, this: NodeId, n: Vec<unions::NodeOrDomString>) -> JsResult<()> {
        nodes::append(vm, this, n)
    }
    fn replace_children(
        vm: &mut Vm,
        this: NodeId,
        n: Vec<unions::NodeOrDomString>,
    ) -> JsResult<()> {
        nodes::replace_children(vm, this, n)
    }
    fn query_selector(vm: &mut Vm, this: NodeId, selectors: String) -> JsResult<Option<NodeId>> {
        crate::dom::selectors::query_selector(vm, this, &selectors)
    }
    fn query_selector_all(vm: &mut Vm, this: NodeId, selectors: String) -> JsResult<ObjRef> {
        crate::dom::selectors::query_selector_all(vm, this, &selectors)
    }
}

pub(crate) fn document_write(vm: &mut Vm, this: NodeId, text: String) -> JsResult<()> {
    if !with_dom(vm, |d| d.is_html_document(this)) {
        return Err(rt::dom_exception(
            vm,
            "InvalidStateError",
            "Only HTML documents support document.write().",
        ));
    }
    match env(vm).hooks() {
        Some(h) => h.document_write(vm, this, &text),
        None => Ok(()),
    }
}

impl XMLDocumentMethods for Imp {}

fn impl_document(vm: &mut Vm, this: ObjRef) -> JsResult<NodeId> {
    match vm
        .host_data(this)
        .and_then(|h| h.payload::<ImplementationData>())
    {
        Some(d) => Ok(d.document),
        None => Err(vm.type_error("Illegal invocation")),
    }
}

impl DOMImplementationMethods for Imp {
    fn create_document_type(
        vm: &mut Vm,
        this: ObjRef,
        name: String,
        public_id: String,
        system_id: String,
    ) -> JsResult<NodeId> {
        let doc = impl_document(vm, this)?;
        if !names::valid_doctype_name(&name) {
            return Err(rt::dom_exception(
                vm,
                "InvalidCharacterError",
                &format!("'{name}' is not a valid doctype name."),
            ));
        }
        Ok(with_dom_mut(vm, |d| {
            d.create_document_type(doc, &name, &public_id, &system_id)
        }))
    }
    fn create_document(
        vm: &mut Vm,
        _this: ObjRef,
        namespace: Option<String>,
        qualified_name: String,
        doctype: Option<NodeId>,
    ) -> JsResult<NodeId> {
        let ct = match namespace.as_deref() {
            Some("http://www.w3.org/1999/xhtml") => "application/xhtml+xml",
            Some("http://www.w3.org/2000/svg") => "image/svg+xml",
            _ => "application/xml",
        };
        let doc = new_document(vm, true, ct);
        with_dom_mut(vm, |d| {
            if let Some(x) = d.document_data_mut(doc) {
                x.xml_document_interface = true;
            }
        });
        let el = if qualified_name.is_empty() {
            None
        } else {
            Some(create_element_ns(
                vm,
                doc,
                namespace,
                &qualified_name,
                None,
            )?)
        };
        if let Some(dt) = doctype {
            crate::dom::mutation::append(vm, dt, doc)?;
        }
        if let Some(el) = el {
            crate::dom::mutation::append(vm, el, doc)?;
        }
        Ok(doc)
    }
    fn create_html_document(vm: &mut Vm, _this: ObjRef, title: Option<String>) -> JsResult<NodeId> {
        let doc = new_document(vm, false, "text/html");
        with_dom_mut(vm, |d| {
            let dt = d.create_document_type(doc, "html", "", "");
            let _ = d.append_child(doc, dt);
            let html = d.create_html_element(doc, "html");
            let _ = d.append_child(doc, html);
            let head = d.create_html_element(doc, "head");
            let _ = d.append_child(html, head);
            if let Some(t) = &title {
                let te = d.create_html_element(doc, "title");
                let _ = d.append_child(head, te);
                let tx = d.create_text(doc, t);
                let _ = d.append_child(te, tx);
            }
            let body = d.create_html_element(doc, "body");
            let _ = d.append_child(html, body);
        });
        Ok(doc)
    }
    fn has_feature(_vm: &mut Vm, _this: ObjRef) -> JsResult<bool> {
        Ok(true)
    }
}

impl crate::generated::DOMParserMethods for Imp {
    fn constructor(vm: &mut Vm, proto: ObjRef) -> JsResult<ObjRef> {
        let hd = HostData::new(&crate::generated::DOM_PARSER_CLASS);
        Ok(vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(hd))))
    }
    fn parse_from_string(
        vm: &mut Vm,
        _this: ObjRef,
        string: String,
        type_: enums::DOMParserSupportedType,
    ) -> JsResult<NodeId> {
        let url = crate::dom::window::current_document(vm)
            .ok()
            .and_then(|d| with_dom(vm, |dom| dom.document_data(d).and_then(|x| x.url.clone())));
        let ct = type_.as_str();
        let doc = with_dom_mut(vm, |d| {
            let doc = if ct == "text/html" {
                rustomium_dom::parse_document(
                    d,
                    &string,
                    rustomium_dom::ParseOptions {
                        scripting: false,
                        iframe_srcdoc: false,
                    },
                )
            } else {
                rustomium_dom::parse_xml_document(d, &string, ct).0
            };
            if let Some(x) = d.document_data_mut(doc) {
                x.url = url;
                x.content_type = Some(ct.into());
                x.xml_document_interface = ct != "text/html";
            }
            doc
        });
        Ok(doc)
    }
}
