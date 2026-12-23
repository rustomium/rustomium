//! HTML parsing into the DOM: the [`TreeSink`] implementation and the
//! document / fragment parsing entry points.
//!
//! <https://html.spec.whatwg.org/multipage/parsing.html>

use rustomium_html_parser::{
    DeclarativeShadowRoot, ElementName, FragmentContext, NsAttribute, QuirksMode,
    TreeBuilderOptions, TreeSink,
};

use crate::node::{Attribute, Dom, Namespace, NodeData, NodeId, NodeType};

/// Options for [`parse_document`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseOptions {
    /// Whether scripting is enabled for the document (the parser's
    /// scripting flag; affects `<noscript>`).
    pub scripting: bool,
    /// The document is an iframe srcdoc document.
    pub iframe_srcdoc: bool,
}

impl Default for ParseOptions {
    fn default() -> Self {
        Self {
            scripting: true,
            iframe_srcdoc: false,
        }
    }
}

/// Gives a [`GenericDomSink`] access to the [`Dom`] it builds into.
///
/// Implemented for `&mut Dom` (a borrowed DOM, [`DomSink`]), `Dom` (an
/// owned DOM, [`OwnedDomSink`]) and `Rc<RefCell<Dom>>`; embedders that share
/// the DOM differently (e.g. with a script runtime while the parser is
/// paused) implement it for their own handle. Each call borrows the DOM
/// only for its duration.
pub trait DomHolder {
    /// Runs `f` with shared access to the DOM.
    fn with_dom<R>(&self, f: impl FnOnce(&Dom) -> R) -> R;
    /// Runs `f` with exclusive access to the DOM.
    fn with_dom_mut<R>(&mut self, f: impl FnOnce(&mut Dom) -> R) -> R;
}

impl DomHolder for &mut Dom {
    fn with_dom<R>(&self, f: impl FnOnce(&Dom) -> R) -> R {
        f(self)
    }
    fn with_dom_mut<R>(&mut self, f: impl FnOnce(&mut Dom) -> R) -> R {
        f(self)
    }
}

impl DomHolder for Dom {
    fn with_dom<R>(&self, f: impl FnOnce(&Dom) -> R) -> R {
        f(self)
    }
    fn with_dom_mut<R>(&mut self, f: impl FnOnce(&mut Dom) -> R) -> R {
        f(self)
    }
}

impl DomHolder for std::rc::Rc<std::cell::RefCell<Dom>> {
    fn with_dom<R>(&self, f: impl FnOnce(&Dom) -> R) -> R {
        f(&self.borrow())
    }
    fn with_dom_mut<R>(&mut self, f: impl FnOnce(&mut Dom) -> R) -> R {
        f(&mut self.borrow_mut())
    }
}

/// Builds DOM nodes for the HTML tree builder, accessing the DOM through
/// a [`DomHolder`].
#[derive(Debug)]
pub struct GenericDomSink<H> {
    holder: H,
    document: NodeId,
    /// Set once a `selectedcontent` element was created: only then do
    /// option/selectedcontent insertions and pops need any work.
    saw_selectedcontent: bool,
    /// Whether `<template shadowrootmode>` attaches declarative shadow
    /// roots (off by default; on for documents loaded for navigation).
    declarative_shadow_roots: bool,
}

/// A sink borrowing the DOM for its lifetime.
pub type DomSink<'a> = GenericDomSink<&'a mut Dom>;

/// A sink that owns the DOM (get it back with [`GenericDomSink::into_holder`]
/// or use it meanwhile through [`GenericDomSink::holder_mut`]), so an
/// incremental loader can keep the parser and the DOM together.
pub type OwnedDomSink = GenericDomSink<Dom>;

impl<H: DomHolder> GenericDomSink<H> {
    /// A sink that parses into `document`.
    pub fn new(holder: H, document: NodeId) -> Self {
        Self {
            holder,
            document,
            saw_selectedcontent: false,
            declarative_shadow_roots: false,
        }
    }

    /// Enables declarative shadow roots (`<template shadowrootmode>`), the
    /// document's "allow declarative shadow roots" flag.
    pub fn with_declarative_shadow_roots(mut self, allow: bool) -> Self {
        self.declarative_shadow_roots = allow;
        self
    }

    /// The DOM holder.
    pub fn holder(&self) -> &H {
        &self.holder
    }

    /// The DOM holder, mutably (e.g. to run scripts while the parser is
    /// paused).
    pub fn holder_mut(&mut self) -> &mut H {
        &mut self.holder
    }

    /// Consumes the sink, returning the DOM holder.
    pub fn into_holder(self) -> H {
        self.holder
    }

    /// The document being parsed into.
    pub fn document_id(&self) -> NodeId {
        self.document
    }

    fn inner<R>(&mut self, f: impl FnOnce(&mut Inner<'_>) -> R) -> R {
        let document = self.document;
        let mut saw = self.saw_selectedcontent;
        let r = self.holder.with_dom_mut(|dom| {
            let mut inner = Inner {
                dom,
                document,
                saw_selectedcontent: saw,
            };
            let r = f(&mut inner);
            saw = inner.saw_selectedcontent;
            r
        });
        self.saw_selectedcontent = saw;
        r
    }
}

impl GenericDomSink<Dom> {
    /// The owned DOM.
    pub fn dom(&self) -> &Dom {
        &self.holder
    }

    /// The owned DOM, mutably.
    pub fn dom_mut(&mut self) -> &mut Dom {
        &mut self.holder
    }

    /// Consumes the sink, returning the DOM.
    pub fn into_dom(self) -> Dom {
        self.holder
    }
}

struct Inner<'a> {
    dom: &'a mut Dom,
    document: NodeId,
    saw_selectedcontent: bool,
}

fn convert_attribute(a: NsAttribute) -> Attribute {
    Attribute {
        namespace: a.namespace.map(Namespace::from),
        prefix: a.prefix.map(Into::into),
        local_name: a.local_name.into(),
        value: a.value,
    }
}

impl Dom {
    /// Inserts on behalf of the parser: moves `node` (removing it from any
    /// old parent) into `parent` before `reference`. Silently refuses
    /// insertions that would create a cycle or a second document element,
    /// so malformed input can never corrupt the tree.
    fn parser_insert(&mut self, parent: NodeId, reference: Option<NodeId>, node: NodeId) {
        if reference.is_some_and(|r| self.parent(r) != Some(parent)) {
            return;
        }
        // A childless node (whose template contents, if any, are empty)
        // cannot be an ancestor of `parent` unless it is `parent` itself;
        // skip the O(depth) walk in that common case.
        let may_contain = self.has_children(node)
            || self
                .template_contents(node)
                .is_some_and(|c| self.has_children(c));
        if node == parent
            || (may_contain && self.is_host_including_inclusive_ancestor(node, parent))
        {
            return;
        }
        if self.node_type(parent) == NodeType::Document {
            let t = self.node_type(node);
            if t == NodeType::Text
                || (t == NodeType::Element && self.document_element(parent).is_some())
            {
                return;
            }
        }
        let document = self.node_document(parent);
        self.adopt(node, document);
        self.link_before(node, parent, reference);
    }
}

impl Inner<'_> {
    fn create_element(&mut self, name: ElementName, attributes: Vec<NsAttribute>) -> NodeId {
        if name.namespace == rustomium_html_parser::Namespace::Html
            && name.local_name == "selectedcontent"
        {
            self.saw_selectedcontent = true;
        }
        let attributes = attributes.into_iter().map(convert_attribute).collect();
        self.dom.create_element(
            self.document,
            Some(name.namespace.into()),
            None,
            &name.local_name,
            attributes,
        )
    }

    fn create_comment(&mut self, data: String) -> NodeId {
        self.dom.create_comment(self.document, &data)
    }

    fn create_processing_instruction(&mut self, target: String, data: String) -> NodeId {
        self.dom
            .create_processing_instruction(self.document, &target, &data)
    }

    fn create_doctype(&mut self, name: String, public_id: String, system_id: String) -> NodeId {
        self.dom
            .create_document_type(self.document, &name, &public_id, &system_id)
    }

    fn insert(&mut self, parent: &NodeId, reference: Option<&NodeId>, node: &NodeId) {
        self.dom.parser_insert(*parent, reference.copied(), *node);
        if self.saw_selectedcontent && self.dom.parent(*node) == Some(*parent) {
            crate::html_elements::inserted(self.dom, *node);
        }
    }

    fn element_popped(&mut self, element: &NodeId) {
        if self.saw_selectedcontent && self.dom.is_html_element(*element, "option") {
            crate::html_elements::option_children_parsed(self.dom, *element);
        }
    }

    fn insert_text(&mut self, parent: &NodeId, reference: Option<&NodeId>, text: &str) {
        let (parent, reference) = (*parent, reference.copied());
        if reference.is_some_and(|r| self.dom.parent(r) != Some(parent))
            || self.dom.node_type(parent) == NodeType::Document
        {
            return;
        }
        let previous = match reference {
            Some(r) => self.dom.previous_sibling(r),
            None => self.dom.last_child(parent),
        };
        if let Some(previous) = previous
            && let NodeData::Text(data) = self.dom.data_mut(previous)
        {
            data.push_str(text);
            return;
        }
        let document = self.dom.node_document(parent);
        let node = self.dom.create_text(document, text);
        self.dom.link_before(node, parent, reference);
    }

    fn remove(&mut self, node: &NodeId) {
        self.dom.remove(*node);
    }

    fn reparent_children(&mut self, from: &NodeId, to: &NodeId) {
        if self.dom.is_host_including_inclusive_ancestor(*from, *to) {
            return;
        }
        let document = self.dom.node_document(*to);
        while let Some(child) = self.dom.first_child(*from) {
            self.dom.unlink(child);
            self.dom.adopt(child, document);
            self.dom.link_before(child, *to, None);
        }
    }

    fn template_contents(&mut self, template: &NodeId) -> NodeId {
        match self.dom.template_contents(*template) {
            Some(contents) => contents,
            // Not a template (cannot happen for parser-created elements):
            // fall back to the element itself.
            None => *template,
        }
    }

    fn set_quirks_mode(&mut self, mode: QuirksMode) {
        self.dom.set_document_mode(self.document, mode.into());
    }

    fn add_attributes_if_missing(&mut self, element: &NodeId, attributes: Vec<NsAttribute>) {
        let Some(e) = self.dom.element_mut(*element) else {
            return;
        };
        for a in attributes {
            let a = convert_attribute(a);
            let name = a.qualified_name();
            if e.attribute(&name).is_none() {
                e.attributes.push(a);
            }
        }
    }
}

impl<H: DomHolder> TreeSink for GenericDomSink<H> {
    type Handle = NodeId;

    fn document(&self) -> NodeId {
        self.document
    }

    fn create_element(&mut self, name: ElementName, attributes: Vec<NsAttribute>) -> NodeId {
        self.inner(|s| s.create_element(name, attributes))
    }

    fn had_duplicate_attributes(&mut self, element: &NodeId) {
        self.holder
            .with_dom_mut(|dom| dom.note_duplicate_attributes(*element));
    }

    fn create_comment(&mut self, data: String) -> NodeId {
        self.inner(|s| s.create_comment(data))
    }

    fn create_processing_instruction(&mut self, target: String, data: String) -> NodeId {
        self.inner(|s| s.create_processing_instruction(target, data))
    }

    fn create_doctype(&mut self, name: String, public_id: String, system_id: String) -> NodeId {
        self.inner(|s| s.create_doctype(name, public_id, system_id))
    }

    fn insert(&mut self, parent: &NodeId, reference: Option<&NodeId>, node: &NodeId) {
        self.inner(|s| s.insert(parent, reference, node))
    }

    fn element_popped(&mut self, element: &NodeId) {
        self.inner(|s| s.element_popped(element))
    }

    fn insert_text(&mut self, parent: &NodeId, reference: Option<&NodeId>, text: &str) {
        self.inner(|s| s.insert_text(parent, reference, text))
    }

    fn parent(&self, node: &NodeId) -> Option<NodeId> {
        self.holder.with_dom(|dom| dom.parent(*node))
    }

    fn remove(&mut self, node: &NodeId) {
        self.inner(|s| s.remove(node))
    }

    fn reparent_children(&mut self, from: &NodeId, to: &NodeId) {
        self.inner(|s| s.reparent_children(from, to))
    }

    fn template_contents(&mut self, template: &NodeId) -> NodeId {
        self.inner(|s| s.template_contents(template))
    }

    fn set_quirks_mode(&mut self, mode: QuirksMode) {
        self.inner(|s| s.set_quirks_mode(mode))
    }

    fn add_attributes_if_missing(&mut self, element: &NodeId, attributes: Vec<NsAttribute>) {
        self.inner(|s| s.add_attributes_if_missing(element, attributes))
    }

    fn attach_declarative_shadow_root(
        &mut self,
        host: &NodeId,
        template: &NodeId,
        options: DeclarativeShadowRoot,
    ) -> bool {
        if !self.declarative_shadow_roots {
            return false;
        }
        let (host, template) = (*host, *template);
        self.holder.with_dom_mut(|dom| {
            if !dom.valid_shadow_host(host) || dom.shadow_root(host).is_some() {
                return false;
            }
            let mut data = crate::shadow::ShadowRootData::new(
                host,
                if options.closed {
                    crate::shadow::ShadowRootMode::Closed
                } else {
                    crate::shadow::ShadowRootMode::Open
                },
            );
            data.clonable = options.clonable;
            data.serializable = options.serializable;
            data.delegates_focus = options.delegates_focus;
            data.declarative = true;
            data.available_to_element_internals = true;
            let root = dom.attach_shadow_root(host, data);
            let old = dom
                .element_mut(template)
                .and_then(|e| e.template_contents.replace(root));
            if let Some(old) = old
                && !dom.has_children(old)
            {
                dom.free_node(old);
            }
            true
        })
    }
}

/// Parses `input` as a new HTML document in `dom` and returns the Document.
///
/// <https://html.spec.whatwg.org/multipage/parsing.html#parsing>
pub fn parse_document(dom: &mut Dom, input: &str, options: ParseOptions) -> NodeId {
    let document = dom.create_document();
    dom.set_scripting_enabled(document, options.scripting);
    let opts = TreeBuilderOptions {
        scripting: options.scripting,
        iframe_srcdoc: options.iframe_srcdoc,
        pause_on_scripts: false,
    };
    rustomium_html_parser::parse_document(DomSink::new(dom, document), input, opts);
    document
}

/// Runs the HTML fragment parsing algorithm with `context` as the context
/// element and returns a new DocumentFragment (in the context element's
/// node document) holding the result.
///
/// Context elements outside the HTML, SVG and MathML namespaces are parsed
/// as if they were HTML elements.
///
/// <https://html.spec.whatwg.org/multipage/parsing.html#html-fragment-parsing-algorithm>
pub fn parse_fragment(dom: &mut Dom, context: NodeId, input: &str) -> NodeId {
    parse_fragment_with(dom, context, input, false)
}

/// [`parse_fragment`] with declarative shadow roots allowed or not
/// (`setHTMLUnsafe()` allows them; `innerHTML` does not).
pub fn parse_fragment_with(
    dom: &mut Dom,
    context: NodeId,
    input: &str,
    declarative_shadow_roots: bool,
) -> NodeId {
    let context_document = dom.node_document(context);
    if is_plain_text_fragment(dom, context, input) {
        return text_fragment(dom, context_document, input);
    }
    let scripting = dom.scripting_enabled(context_document);
    let (namespace, local_name, attributes) = match dom.element(context) {
        Some(e) => {
            let ns = match e.namespace {
                Some(Namespace::Svg) => rustomium_html_parser::Namespace::Svg,
                Some(Namespace::MathMl) => rustomium_html_parser::Namespace::MathMl,
                _ => rustomium_html_parser::Namespace::Html,
            };
            let attributes = e
                .attributes
                .iter()
                .filter(|a| a.namespace.is_none())
                .map(|a| NsAttribute::plain(&*a.local_name, a.value.as_str()))
                .collect();
            (ns, e.local_name.to_string(), attributes)
        }
        None => (
            rustomium_html_parser::Namespace::Html,
            "body".to_owned(),
            Vec::new(),
        ),
    };
    let form = std::iter::once(context)
        .chain(dom.ancestors(context))
        .find(|&n| dom.is_html_element(n, "form"));

    let temp = dom.create_document();
    // (Nothing outside this function sees the temporary document or the
    // fragment yet: what their nodes become is logged when they move out
    // of them.)
    dom.stop_logging(temp);
    dom.set_scripting_enabled(temp, scripting);
    let fragment_context = FragmentContext {
        namespace,
        local_name,
        attributes,
        quirks_mode: dom.document_mode(context_document).into(),
        form,
    };
    let opts = TreeBuilderOptions {
        scripting,
        iframe_srcdoc: false,
        pause_on_scripts: false,
    };
    rustomium_html_parser::parse_fragment(
        DomSink::new(dom, temp).with_declarative_shadow_roots(declarative_shadow_roots),
        fragment_context,
        input,
        opts,
    );

    let fragment = dom.create_document_fragment(context_document);
    dom.stop_logging(fragment);
    if let Some(root) = dom.document_element(temp) {
        while let Some(child) = dom.first_child(root) {
            dom.unlink(child);
            dom.adopt(child, context_document);
            dom.link_before(child, fragment, None);
        }
    }
    let temp_owner = match dom.data(temp) {
        NodeData::Document(d) => d.template_owner,
        _ => None,
    };
    dom.resume_logging(fragment);
    dom.resume_logging(temp);
    dom.free_subtree(temp);
    if let Some(owner) = temp_owner {
        // Anything still in the temporary template owner document was moved
        // out above; the document itself is now unreachable.
        if !dom.has_children(owner) {
            dom.free_subtree(owner);
        }
    }
    fragment
}

/// Whether parsing `input` as a fragment in `context` gives one text node
/// with `input` as its data (none for empty input), so the parser can be
/// skipped: no markup, character references, carriage returns or NULs,
/// and a context whose insertion mode inserts characters as they come
/// ("in body", or the text states of `<textarea>`, `<style>`, … where
/// the input has nothing that ends them). Table, select, head, html,
/// frameset and template contexts and foreign elements take the parser,
/// as do contexts that may drop a leading newline.
fn is_plain_text_fragment(dom: &Dom, context: NodeId, input: &str) -> bool {
    if input
        .bytes()
        .any(|b| matches!(b, b'<' | b'&' | b'\r' | b'\0'))
    {
        return false;
    }
    let Some(e) = dom.element(context) else {
        // (The `body` context.)
        return true;
    };
    if matches!(e.namespace, Some(Namespace::Svg | Namespace::MathMl)) {
        return false;
    }
    let leading_newline = input.starts_with('\n');
    !matches!(
        &*e.local_name,
        "table"
            | "tbody"
            | "thead"
            | "tfoot"
            | "tr"
            | "td"
            | "th"
            | "caption"
            | "colgroup"
            | "col"
            | "select"
            | "html"
            | "head"
            | "frameset"
            | "frame"
            | "template"
    ) && !(leading_newline && matches!(&*e.local_name, "pre" | "listing" | "textarea"))
}

/// The fragment of [`is_plain_text_fragment`] input: a text node.
fn text_fragment(dom: &mut Dom, document: NodeId, input: &str) -> NodeId {
    let fragment = dom.create_document_fragment(document);
    if !input.is_empty() {
        // (As for a parsed fragment: its construction is not logged.)
        dom.stop_logging(fragment);
        let text = dom.create_text(document, input);
        dom.link_before(text, fragment, None);
        dom.resume_logging(fragment);
    }
    fragment
}

impl Dom {
    /// Parses `input` as an HTML document in a fresh arena.
    pub fn parse_html(input: &str, options: ParseOptions) -> (Dom, NodeId) {
        let mut dom = Dom::new();
        let document = parse_document(&mut dom, input, options);
        (dom, document)
    }
}
