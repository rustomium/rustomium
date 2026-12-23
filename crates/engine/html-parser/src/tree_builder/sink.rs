//! The interface between the tree builder and a DOM implementation.
//!
//! The operations mirror the vocabulary of
//! <https://html.spec.whatwg.org/multipage/parsing.html#creating-and-inserting-nodes>:
//! the tree builder computes *where* things go (the appropriate place for
//! inserting a node, foster parenting, template contents, the adoption
//! agency algorithm), and the sink only performs primitive DOM operations.
//! The sink is never asked about element names: the tree builder keeps its
//! own record for every element on the stack of open elements and in the
//! list of active formatting elements.

use std::fmt;

/// The namespaces the HTML parser can produce.
///
/// <https://infra.spec.whatwg.org/#namespaces>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Namespace {
    /// `http://www.w3.org/1999/xhtml`
    Html,
    /// `http://www.w3.org/1998/Math/MathML`
    MathMl,
    /// `http://www.w3.org/2000/svg`
    Svg,
    /// `http://www.w3.org/1999/xlink`
    XLink,
    /// `http://www.w3.org/XML/1998/namespace`
    Xml,
    /// `http://www.w3.org/2000/xmlns/`
    Xmlns,
}

impl Namespace {
    /// The namespace URL.
    pub fn url(self) -> &'static str {
        match self {
            Namespace::Html => "http://www.w3.org/1999/xhtml",
            Namespace::MathMl => "http://www.w3.org/1998/Math/MathML",
            Namespace::Svg => "http://www.w3.org/2000/svg",
            Namespace::XLink => "http://www.w3.org/1999/xlink",
            Namespace::Xml => "http://www.w3.org/XML/1998/namespace",
            Namespace::Xmlns => "http://www.w3.org/2000/xmlns/",
        }
    }
}

/// The document's mode, as determined from the DOCTYPE.
///
/// <https://dom.spec.whatwg.org/#concept-document-mode>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum QuirksMode {
    /// "no-quirks"
    #[default]
    NoQuirks,
    /// "quirks"
    Quirks,
    /// "limited-quirks"
    LimitedQuirks,
}

/// The name of an element created by the parser. Parser-created elements
/// never have a namespace prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElementName {
    /// The element's namespace.
    pub namespace: Namespace,
    /// The element's local name (already case-adjusted for SVG).
    pub local_name: String,
}

/// An attribute as it will appear on an element: after the "adjust SVG
/// attributes", "adjust MathML attributes" and "adjust foreign attributes"
/// steps, so it may carry a namespace and prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NsAttribute {
    /// The namespace prefix (`xlink`, `xml`, `xmlns`), if any.
    pub prefix: Option<&'static str>,
    /// The namespace, if any.
    pub namespace: Option<Namespace>,
    /// The local name.
    pub local_name: String,
    /// The value.
    pub value: String,
}

impl NsAttribute {
    /// An attribute in no namespace.
    pub fn plain(local_name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            prefix: None,
            namespace: None,
            local_name: local_name.into(),
            value: value.into(),
        }
    }
}

/// Options of a declarative shadow root (`<template shadowrootmode>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DeclarativeShadowRoot {
    /// `shadowrootmode="closed"`.
    pub closed: bool,
    /// `shadowrootclonable`.
    pub clonable: bool,
    /// `shadowrootserializable`.
    pub serializable: bool,
    /// `shadowrootdelegatesfocus`.
    pub delegates_focus: bool,
}

/// DOM operations the tree builder needs.
///
/// Handles are cheap references to nodes (e.g. arena indices). All
/// insertion methods follow DOM "insert" semantics: if the node already has
/// a parent it is removed from it first.
pub trait TreeSink {
    /// A reference to a node.
    type Handle: Clone + PartialEq + fmt::Debug;

    /// The Document node the parser is associated with.
    fn document(&self) -> Self::Handle;

    /// Creates an element (not yet inserted anywhere). If `name` is the HTML
    /// `template` element, the sink must also create its template contents
    /// (a DocumentFragment), retrievable via [`TreeSink::template_contents`].
    ///
    /// <https://html.spec.whatwg.org/multipage/parsing.html#create-an-element-for-the-token>
    fn create_element(&mut self, name: ElementName, attributes: Vec<NsAttribute>) -> Self::Handle;

    /// The tag of `element`, which was just created, had an attribute twice
    /// (a Content Security Policy does not trust its nonce).
    fn had_duplicate_attributes(&mut self, _element: &Self::Handle) {}

    /// Creates a comment node.
    fn create_comment(&mut self, data: String) -> Self::Handle;

    /// Creates a processing instruction node.
    fn create_processing_instruction(&mut self, target: String, data: String) -> Self::Handle;

    /// Creates a DocumentType node. Missing identifiers are passed as the
    /// empty string, as the spec requires.
    fn create_doctype(
        &mut self,
        name: String,
        public_id: String,
        system_id: String,
    ) -> Self::Handle;

    /// Inserts `node` into `parent` before `reference` (append if `None`).
    fn insert(
        &mut self,
        parent: &Self::Handle,
        reference: Option<&Self::Handle>,
        node: &Self::Handle,
    );

    /// Inserts character data into `parent` before `reference`: if the node
    /// immediately before that position is a Text node, `text` is appended
    /// to it; otherwise a new Text node is inserted.
    ///
    /// <https://html.spec.whatwg.org/multipage/parsing.html#insert-a-character>
    fn insert_text(&mut self, parent: &Self::Handle, reference: Option<&Self::Handle>, text: &str);

    /// The parent of `node`, if any.
    fn parent(&self, node: &Self::Handle) -> Option<Self::Handle>;

    /// Removes `node` from its parent, if it has one.
    fn remove(&mut self, node: &Self::Handle);

    /// Moves all children of `from` to the end of `to`, in order.
    fn reparent_children(&mut self, from: &Self::Handle, to: &Self::Handle);

    /// The template contents DocumentFragment of a `template` element.
    fn template_contents(&mut self, template: &Self::Handle) -> Self::Handle;

    /// Sets the Document's mode.
    fn set_quirks_mode(&mut self, mode: QuirksMode);

    /// Adds each attribute in `attributes` to `element` unless the element
    /// already has an attribute with that name (`<html>`/`<body>` merging).
    fn add_attributes_if_missing(&mut self, element: &Self::Handle, attributes: Vec<NsAttribute>);

    /// Called when `element` is removed from the stack of open elements
    /// ("finish parsing the children of an element"). Default: nothing.
    fn element_popped(&mut self, element: &Self::Handle) {
        let _ = element;
    }

    /// Declarative shadow DOM: attaches a shadow root to `host` for the
    /// (not inserted) `template` element and makes it the template's
    /// contents, so the template's children are parsed into it. Returns
    /// false (the template is then inserted normally) when declarative
    /// shadow roots are not allowed or `host` cannot get one. Default:
    /// false.
    ///
    /// <https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-inhead>
    fn attach_declarative_shadow_root(
        &mut self,
        host: &Self::Handle,
        template: &Self::Handle,
        options: DeclarativeShadowRoot,
    ) -> bool {
        let _ = (host, template, options);
        false
    }

    /// Reports a tree construction parse error. Default: ignored.
    fn parse_error(&mut self, message: &'static str) {
        let _ = message;
    }
}
