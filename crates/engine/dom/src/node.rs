//! The node arena: node identities, node data and tree links.
//!
//! <https://dom.spec.whatwg.org/#nodes>

use std::any::Any;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

/// A fast hasher for [`NodeId`] keys (multiply-rotate, as rustc's
/// `FxHasher`). Node ids come from the arena, not from pages, so hash
/// flooding is not a concern; SipHash showed up in style resolution and
/// node frees through the DOM's side tables.
#[derive(Debug, Default, Clone, Copy)]
pub struct NodeIdHasher(u64);

impl std::hash::Hasher for NodeIdHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(u64::from(b));
        }
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.write_u64(u64::from(i));
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

/// A `HashMap` keyed by [`NodeId`] with [`NodeIdHasher`].
pub type NodeMap<V> =
    std::collections::HashMap<NodeId, V, std::hash::BuildHasherDefault<NodeIdHasher>>;
/// A `HashSet` of [`NodeId`]s with [`NodeIdHasher`].
pub type NodeSet = std::collections::HashSet<NodeId, std::hash::BuildHasherDefault<NodeIdHasher>>;

/// A generational reference to a node in a [`Dom`].
///
/// Stale ids (of freed nodes) are detected: accessors return `None` or
/// panic with a clear message instead of aliasing a reused slot.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId {
    index: u32,
    generation: u32,
}

impl NodeId {
    /// The slot index (stable for the node's lifetime; useful as a map key
    /// together with [`NodeId::generation`]).
    pub fn index(self) -> u32 {
        self.index
    }

    /// The slot generation.
    pub fn generation(self) -> u32 {
        self.generation
    }

    /// Packs the id into 64 bits (e.g. to store it in a GC object).
    pub fn to_bits(self) -> u64 {
        (u64::from(self.generation) << 32) | u64::from(self.index)
    }

    /// Unpacks an id made by [`NodeId::to_bits`]. The id may be stale;
    /// check it with [`Dom::contains`].
    pub fn from_bits(bits: u64) -> NodeId {
        NodeId {
            index: bits as u32,
            generation: (bits >> 32) as u32,
        }
    }
}

impl fmt::Debug for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NodeId({}v{})", self.index, self.generation)
    }
}

/// `Node.nodeType` values.
///
/// <https://dom.spec.whatwg.org/#dom-node-nodetype>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum NodeType {
    /// `ELEMENT_NODE`
    Element = 1,
    /// `ATTRIBUTE_NODE`
    Attribute = 2,
    /// `TEXT_NODE`
    Text = 3,
    /// `PROCESSING_INSTRUCTION_NODE`
    ProcessingInstruction = 7,
    /// `COMMENT_NODE`
    Comment = 8,
    /// `DOCUMENT_NODE`
    Document = 9,
    /// `DOCUMENT_TYPE_NODE`
    DocumentType = 10,
    /// `DOCUMENT_FRAGMENT_NODE`
    DocumentFragment = 11,
}

/// A namespace. `None` (no namespace) is represented as `Option<Namespace>`.
///
/// <https://infra.spec.whatwg.org/#namespaces>
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Namespace {
    /// The HTML namespace.
    Html,
    /// The SVG namespace.
    Svg,
    /// The MathML namespace.
    MathMl,
    /// The XLink namespace.
    XLink,
    /// The XML namespace.
    Xml,
    /// The XMLNS namespace.
    Xmlns,
    /// Any other namespace URL.
    Other(Box<str>),
}

impl Namespace {
    /// Maps a namespace URL to a [`Namespace`].
    pub fn from_url(url: &str) -> Self {
        match url {
            "http://www.w3.org/1999/xhtml" => Namespace::Html,
            "http://www.w3.org/2000/svg" => Namespace::Svg,
            "http://www.w3.org/1998/Math/MathML" => Namespace::MathMl,
            "http://www.w3.org/1999/xlink" => Namespace::XLink,
            "http://www.w3.org/XML/1998/namespace" => Namespace::Xml,
            "http://www.w3.org/2000/xmlns/" => Namespace::Xmlns,
            other => Namespace::Other(other.into()),
        }
    }

    /// The namespace URL.
    pub fn url(&self) -> &str {
        match self {
            Namespace::Html => "http://www.w3.org/1999/xhtml",
            Namespace::Svg => "http://www.w3.org/2000/svg",
            Namespace::MathMl => "http://www.w3.org/1998/Math/MathML",
            Namespace::XLink => "http://www.w3.org/1999/xlink",
            Namespace::Xml => "http://www.w3.org/XML/1998/namespace",
            Namespace::Xmlns => "http://www.w3.org/2000/xmlns/",
            Namespace::Other(url) => url,
        }
    }
}

impl From<rustomium_html_parser::Namespace> for Namespace {
    fn from(ns: rustomium_html_parser::Namespace) -> Self {
        use rustomium_html_parser::Namespace as P;
        match ns {
            P::Html => Namespace::Html,
            P::MathMl => Namespace::MathMl,
            P::Svg => Namespace::Svg,
            P::XLink => Namespace::XLink,
            P::Xml => Namespace::Xml,
            P::Xmlns => Namespace::Xmlns,
        }
    }
}

/// A document's mode.
///
/// <https://dom.spec.whatwg.org/#concept-document-mode>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DocumentMode {
    /// "no-quirks"
    #[default]
    NoQuirks,
    /// "quirks"
    Quirks,
    /// "limited-quirks"
    LimitedQuirks,
}

impl From<rustomium_html_parser::QuirksMode> for DocumentMode {
    fn from(mode: rustomium_html_parser::QuirksMode) -> Self {
        use rustomium_html_parser::QuirksMode as Q;
        match mode {
            Q::NoQuirks => DocumentMode::NoQuirks,
            Q::Quirks => DocumentMode::Quirks,
            Q::LimitedQuirks => DocumentMode::LimitedQuirks,
        }
    }
}

impl From<DocumentMode> for rustomium_html_parser::QuirksMode {
    fn from(mode: DocumentMode) -> Self {
        use rustomium_html_parser::QuirksMode as Q;
        match mode {
            DocumentMode::NoQuirks => Q::NoQuirks,
            DocumentMode::Quirks => Q::Quirks,
            DocumentMode::LimitedQuirks => Q::LimitedQuirks,
        }
    }
}

/// An attribute.
///
/// <https://dom.spec.whatwg.org/#concept-attribute>
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribute {
    /// The attribute's namespace.
    pub namespace: Option<Namespace>,
    /// The attribute's namespace prefix.
    pub prefix: Option<Box<str>>,
    /// The attribute's local name.
    pub local_name: Box<str>,
    /// The attribute's value.
    pub value: String,
}

impl Attribute {
    /// An attribute in no namespace.
    pub fn new(local_name: &str, value: &str) -> Self {
        Self {
            namespace: None,
            prefix: None,
            local_name: local_name.into(),
            value: value.to_owned(),
        }
    }

    /// The qualified name: `prefix:localName`, or the local name.
    ///
    /// <https://dom.spec.whatwg.org/#concept-attribute-qualified-name>
    pub fn qualified_name(&self) -> String {
        match &self.prefix {
            Some(prefix) => format!("{prefix}:{}", self.local_name),
            None => self.local_name.to_string(),
        }
    }

    fn has_qualified_name(&self, name: &str) -> bool {
        match &self.prefix {
            Some(prefix) => {
                name.len() == prefix.len() + 1 + self.local_name.len()
                    && name.starts_with(&**prefix)
                    && name.as_bytes()[prefix.len()] == b':'
                    && name.ends_with(&*self.local_name)
            }
            None => *self.local_name == *name,
        }
    }
}

/// The two bits a class token sets in an element's class word (see
/// [`ElementData::class_word`]), and an attribute name in its attribute
/// word ([`ElementData::attribute_word`]): from a hash of the token's bytes, ASCII
/// case-folded so that one word serves quirks mode too.
pub fn class_token_bits(token: &[u8]) -> u64 {
    // FNV-1a.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in token {
        h ^= u64::from(b.to_ascii_lowercase());
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    (1 << (h & 63)) | (1 << ((h >> 6) & 63))
}

/// A cache of an element's class word or attribute word (see
/// [`ElementData::class_word`] and [`ElementData::attribute_word`]),
/// `u64::MAX` when unknown (every bit set: a word that rejects nothing).
/// Reset by every accessor that hands out the element's data mutably, and
/// computed again from the attributes when next read. Not part of
/// the element's value: equal elements compare equal whatever it holds.
#[derive(Debug)]
pub struct ClassWord(AtomicU64);

impl ClassWord {
    const UNKNOWN: u64 = u64::MAX;

    fn reset(&mut self) {
        *self.0.get_mut() = Self::UNKNOWN;
    }
}

impl Default for ClassWord {
    fn default() -> Self {
        ClassWord(AtomicU64::new(Self::UNKNOWN))
    }
}

impl Clone for ClassWord {
    fn clone(&self) -> Self {
        ClassWord(AtomicU64::new(self.0.load(Relaxed)))
    }
}

impl PartialEq for ClassWord {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for ClassWord {}

/// The Attr nodes of an element (see [`ElementData::attr_nodes`]): one
/// pointer, nothing allocated until the bindings create the first (few
/// elements ever have one; the element's size counts for every node of
/// the arena).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
// (The box is the point: 8 bytes in the element instead of a `Vec`'s 24.)
#[allow(clippy::box_collection)]
pub struct AttrNodes(Option<Box<Vec<NodeId>>>);

impl AttrNodes {
    /// Adds `n`.
    pub fn push(&mut self, n: NodeId) {
        self.0.get_or_insert_with(Default::default).push(n);
    }

    /// Keeps the nodes for which `keep` holds.
    pub fn retain(&mut self, keep: impl FnMut(&NodeId) -> bool) {
        if let Some(v) = &mut self.0 {
            v.retain(keep);
            if v.is_empty() {
                self.0 = None;
            }
        }
    }
}

impl std::ops::Deref for AttrNodes {
    type Target = [NodeId];
    fn deref(&self) -> &[NodeId] {
        self.0.as_deref().map_or(&[], Vec::as_slice)
    }
}

impl<'a> IntoIterator for &'a AttrNodes {
    type Item = &'a NodeId;
    type IntoIter = std::slice::Iter<'a, NodeId>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Element-specific data.
///
/// <https://dom.spec.whatwg.org/#concept-element>
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElementData {
    /// The element's namespace.
    pub namespace: Option<Namespace>,
    /// The element's namespace prefix.
    pub prefix: Option<Box<str>>,
    /// The element's local name.
    pub local_name: Box<str>,
    /// The attribute list, in order.
    pub attributes: Vec<Attribute>,
    /// For HTML `template` elements: the template contents fragment.
    ///
    /// <https://html.spec.whatwg.org/multipage/scripting.html#template-contents>
    pub template_contents: Option<NodeId>,
    /// Attr nodes created for this element's attributes (lazily, by the
    /// bindings), kept so that the same attribute always yields the same
    /// Attr node. The attribute list stays authoritative for values.
    pub attr_nodes: AttrNodes,
    /// Its class word, cached (see [`ElementData::class_word`]).
    pub class_bits: ClassWord,
    /// Its attribute word, cached (see [`ElementData::attribute_word`]).
    pub attr_bits: ClassWord,
}

impl ElementData {
    /// A 64-bit Bloom word of the element's class tokens (two bits per
    /// token, [`class_token_bits`]; 0 without a `class` attribute or
    /// tokens): a class selector whose bits are not all in it cannot
    /// match, without reading the attribute. Kept in [`ClassWord`] until
    /// the element's data is next borrowed mutably.
    pub fn class_word(&self) -> u64 {
        let w = self.class_bits.0.load(Relaxed);
        if w != ClassWord::UNKNOWN {
            debug_assert_eq!(
                w,
                self.compute_class_word(),
                "stale class word: the `class` attribute was changed without resetting it"
            );
            return w;
        }
        let w = self.compute_class_word();
        self.class_bits.0.store(w, Relaxed);
        w
    }

    /// A 64-bit Bloom word of the local names of the element's attributes
    /// (two bits per name, [`class_token_bits`]; 0 without attributes): an
    /// attribute selector whose bits are not all in it cannot match,
    /// without reading the attributes. Kept like the class word.
    #[inline]
    pub fn attribute_word(&self) -> u64 {
        let w = self.attr_bits.0.load(Relaxed);
        if w != ClassWord::UNKNOWN {
            debug_assert_eq!(
                w,
                self.compute_attribute_word(),
                "stale attribute word: an attribute was changed without resetting it"
            );
            return w;
        }
        let w = self.compute_attribute_word();
        self.attr_bits.0.store(w, Relaxed);
        w
    }

    fn compute_attribute_word(&self) -> u64 {
        self.attributes
            .iter()
            .fold(0, |w, a| w | class_token_bits(a.local_name.as_bytes()))
    }

    fn compute_class_word(&self) -> u64 {
        let Some(v) = self.attribute_ns(None, "class") else {
            return 0;
        };
        v.as_bytes()
            .split(u8::is_ascii_whitespace)
            .filter(|t| !t.is_empty())
            .fold(0, |w, t| w | class_token_bits(t))
    }

    /// True if the element is in the HTML namespace with local name `name`.
    pub fn is_html(&self, name: &str) -> bool {
        self.namespace == Some(Namespace::Html) && *self.local_name == *name
    }

    /// The qualified name.
    ///
    /// <https://dom.spec.whatwg.org/#concept-element-qualified-name>
    pub fn qualified_name(&self) -> String {
        match &self.prefix {
            Some(prefix) => format!("{prefix}:{}", self.local_name),
            None => self.local_name.to_string(),
        }
    }

    /// The first attribute whose qualified name is `name`.
    ///
    /// <https://dom.spec.whatwg.org/#concept-element-attributes-get-by-name>
    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|a| a.has_qualified_name(name))
            .map(|a| a.value.as_str())
    }

    /// The attribute with the given namespace and local name.
    ///
    /// <https://dom.spec.whatwg.org/#concept-element-attributes-get-by-namespace>
    pub fn attribute_ns(&self, namespace: Option<&Namespace>, local_name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|a| a.namespace.as_ref() == namespace && *a.local_name == *local_name)
            .map(|a| a.value.as_str())
    }
}

/// Document-specific data.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DocumentData {
    /// The document's mode.
    pub mode: DocumentMode,
    /// An XML document (`false` = an HTML document).
    ///
    /// <https://dom.spec.whatwg.org/#html-document>
    pub xml: bool,
    /// The content type (`None` = `text/html`, or `application/xml` for
    /// XML documents).
    pub content_type: Option<Box<str>>,
    /// The document's URL (`None` = `about:blank`).
    pub url: Option<Box<str>>,
    /// The fallback base URL of an `about:blank` / `about:srcdoc` document
    /// that is not in a frame any more (a clone keeps its source's).
    pub fallback_base_url: Option<Box<str>>,
    /// The document's JS interface is `XMLDocument` (documents created by
    /// `DOMImplementation.createDocument()`).
    pub xml_document_interface: bool,
    /// Whether scripting is enabled for this document (affects `noscript`
    /// parsing and serialization).
    pub scripting_enabled: bool,
    /// `document.designMode` is "on" (the whole document is editable).
    pub design_mode: bool,
    /// The document's encoding: the WHATWG canonical name of the encoding
    /// its bytes were decoded with (`document.characterSet`); `None` =
    /// UTF-8 (documents created by scripts, `about:blank`, `srcdoc`).
    ///
    /// <https://dom.spec.whatwg.org/#concept-document-encoding>
    pub encoding: Option<&'static str>,
    /// The appropriate template contents owner document, once created.
    pub(crate) template_owner: Option<NodeId>,
    /// This document is itself a template contents owner document.
    pub(crate) is_template_owner: bool,
}

/// What a node is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeData {
    /// A Document.
    Document(DocumentData),
    /// A DocumentType.
    DocumentType {
        /// The name.
        name: Box<str>,
        /// The public ID.
        public_id: Box<str>,
        /// The system ID.
        system_id: Box<str>,
    },
    /// A DocumentFragment.
    DocumentFragment {
        /// The host (the template element, for template contents).
        host: Option<NodeId>,
    },
    /// An Element.
    Element(ElementData),
    /// A Text node.
    Text(String),
    /// A Comment.
    Comment(String),
    /// A ProcessingInstruction.
    ProcessingInstruction {
        /// The target.
        target: Box<str>,
        /// The data.
        data: String,
    },
    /// An Attr node.
    Attr(AttrData),
}

/// Attr node data. While the Attr has an owner element, the element's
/// attribute list holds the authoritative value and `value` is unused.
///
/// <https://dom.spec.whatwg.org/#interface-attr>
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttrData {
    /// The attribute's namespace.
    pub namespace: Option<Namespace>,
    /// The namespace prefix.
    pub prefix: Option<Box<str>>,
    /// The local name.
    pub local_name: Box<str>,
    /// The value while the Attr has no owner element.
    pub value: String,
    /// The element whose attribute this is.
    pub owner: Option<NodeId>,
}

impl AttrData {
    /// The qualified name.
    pub fn qualified_name(&self) -> String {
        match &self.prefix {
            Some(prefix) => format!("{prefix}:{}", self.local_name),
            None => self.local_name.to_string(),
        }
    }
}

impl NodeData {
    /// The node type.
    pub fn node_type(&self) -> NodeType {
        match self {
            NodeData::Document(_) => NodeType::Document,
            NodeData::DocumentType { .. } => NodeType::DocumentType,
            NodeData::DocumentFragment { .. } => NodeType::DocumentFragment,
            NodeData::Element(_) => NodeType::Element,
            NodeData::Text(_) => NodeType::Text,
            NodeData::Comment(_) => NodeType::Comment,
            NodeData::ProcessingInstruction { .. } => NodeType::ProcessingInstruction,
            NodeData::Attr(_) => NodeType::Attribute,
        }
    }
}

/// An opaque handle the JS bindings can store on a node (its reflector /
/// wrapper object in the GC heap). See [`crate::gc`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Reflector(pub u64);

#[derive(Debug)]
pub(crate) struct Node {
    pub(crate) parent: Option<NodeId>,
    pub(crate) first_child: Option<NodeId>,
    pub(crate) last_child: Option<NodeId>,
    pub(crate) prev_sibling: Option<NodeId>,
    pub(crate) next_sibling: Option<NodeId>,
    pub(crate) node_document: NodeId,
    pub(crate) reflector: Option<Reflector>,
    pub(crate) data: NodeData,
    /// Cached index among the siblings, valid while `index_stamp` equals
    /// the parent's `child_stamp` (see [`Dom::index`]).
    pub(crate) index: AtomicU32,
    pub(crate) index_stamp: AtomicU32,
    /// Stamp of the children's cached indices (0: none are valid).
    pub(crate) child_stamp: AtomicU32,
    /// The number of children.
    pub(crate) child_count: u32,
}

#[derive(Debug)]
struct Slot {
    generation: u32,
    node: Option<Node>,
}

/// The free slot indices of the arena: a bitset, one bit per slot, and
/// the first word that may have a bit set (every word before it is zero).
/// Taking the lowest index and freeing one are O(1) amortized and touch
/// one word, where a binary heap sifted through log2(free) cold entries
/// on both (a page that replaces large subtrees frees and allocates tens
/// of thousands of nodes per collection).
#[derive(Debug, Default)]
struct FreeSlots {
    words: Vec<u64>,
    first: usize,
    len: usize,
}

impl FreeSlots {
    fn insert(&mut self, index: u32) {
        let (w, b) = (index as usize / 64, index % 64);
        if w >= self.words.len() {
            self.words.resize(w + 1, 0);
        }
        debug_assert!(self.words[w] & (1 << b) == 0, "slot freed twice");
        self.words[w] |= 1 << b;
        self.first = self.first.min(w);
        self.len += 1;
    }

    fn pop_lowest(&mut self) -> Option<u32> {
        if self.len == 0 {
            return None;
        }
        while self.words[self.first] == 0 {
            self.first += 1;
        }
        let word = &mut self.words[self.first];
        let b = word.trailing_zeros();
        *word &= *word - 1;
        self.len -= 1;
        Some((self.first * 64) as u32 + b)
    }

    fn table_bytes(&self) -> usize {
        self.words.capacity() * 8
    }
}

/// A change recorded in the arena's change log (see [`Dom::changes_since`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DomChange {
    /// The node's own data changed (attributes, character data, element
    /// state kept in the node).
    Data(NodeId),
    /// The node's list of children changed (a child was inserted or
    /// removed).
    Children(NodeId),
    /// The node was inserted into a parent.
    Inserted(NodeId),
    /// `node` was removed from `parent`, where `next` (if any) followed it
    /// (logged after `Children(parent)`; consumers that only need the
    /// parent can rely on that).
    Removed {
        /// The removed node.
        node: NodeId,
        /// Its parent before the removal.
        parent: NodeId,
        /// Its next sibling before the removal.
        next: Option<NodeId>,
    },
}

/// Most entries kept in the change log; when it is full the older half is
/// forgotten (and [`Dom::changes_since`] answers `None` for versions
/// before them).
const MAX_CHANGES: usize = 100_000;

/// An arena holding DOM nodes, possibly of several documents (so nodes can
/// be adopted between documents without copying).
#[derive(Debug, Default)]
pub struct Dom {
    slots: Vec<Slot>,
    /// Free slot indices; the lowest is reused first, so the indices of
    /// live nodes stay close to the number of live nodes. Consumers keep
    /// tables indexed by node index (styles, selector caches), whose size
    /// would otherwise follow the arena's high-water mark — garbage of
    /// earlier documents included — rather than the document's size.
    free: FreeSlots,
    live: usize,
    /// Nodes created so far (see [`Dom::allocated`]).
    allocated: u64,
    /// Live HTML `img` elements (see [`Dom::html_image_count`]).
    html_images: usize,
    /// Bit `i` set: the node in slot `i` has a reflector (see
    /// [`Dom::reflected_nodes`]).
    reflected: Vec<u64>,
    version: u64,
    /// Recent changes with the version they produced (oldest first), for
    /// incremental consumers such as style resolution.
    changes: Vec<(u64, DomChange)>,
    /// The log holds every change made after this version.
    changes_floor: u64,
    /// The versions of the logged changes made through
    /// [`Dom::style_attribute_mut`] (ascending).
    style_changes: Vec<u64>,
    /// Documents and fragments whose changes are not logged (see
    /// [`Dom::stop_logging`]): the fragment parser's temporary documents.
    unlogged: Vec<NodeId>,
    /// See [`Dom::inline_style`].
    inline_styles: InlineStyles,
    /// Per-document change counters (see [`Dom::document_version`]).
    doc_versions: DocVersions,
    /// Form control state (see [`crate::forms`]).
    pub(crate) forms: crate::forms::FormStates,
    /// Shadow roots, slots and custom element state (see [`crate::shadow`]).
    pub(crate) shadow: crate::shadow::ShadowStates,
    /// Live ranges and selections (see [`crate::range`]).
    pub(crate) ranges: crate::range::RangeRegistry,
    /// Top layer, popovers and modal dialogs (see [`crate::toplayer`]).
    pub(crate) top_layer: crate::toplayer::TopLayerState,
    /// The last stamp handed out for cached child indices (see
    /// [`Dom::index`]).
    index_stamp: AtomicU32,
    /// Children visited computing cached indices (see [`Dom::index_work`]).
    index_work: AtomicU64,
    /// Elements by id (see [`crate::ids`]).
    pub(crate) ids: crate::ids::IdIndex,
    /// See [`crate::policy`].
    pub(crate) policy: crate::policy::PolicyState,
}

/// The parsed `style` attributes left with elements (see
/// [`Dom::inline_style`]).
#[derive(Default)]
struct InlineStyles(NodeMap<Arc<dyn Any + Send + Sync>>);

impl fmt::Debug for InlineStyles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "InlineStyles({})", self.0.len())
    }
}

/// Change counters by node document (see [`Dom::document_version`]).
/// Changes come in runs on one document, so the counter of the document
/// changed last is kept out of the map.
#[derive(Debug, Default)]
struct DocVersions {
    /// The document changed last, with its counter.
    last: Option<(NodeId, u64)>,
    /// The counters of the other documents that ever changed.
    others: NodeMap<u64>,
    /// Changes that are not attributed to a document: they count for
    /// every document.
    shared: u64,
}

impl DocVersions {
    fn touch(&mut self, doc: NodeId) {
        match &mut self.last {
            Some((d, count)) if *d == doc => *count = count.wrapping_add(1),
            last => {
                if let Some((d, count)) = last.take() {
                    self.others.insert(d, count);
                }
                let count = self.others.remove(&doc).unwrap_or(0);
                *last = Some((doc, count.wrapping_add(1)));
            }
        }
    }

    fn get(&self, doc: NodeId) -> u64 {
        let own = match self.last {
            Some((d, count)) if d == doc => count,
            _ => self.others.get(&doc).copied().unwrap_or(0),
        };
        own.wrapping_add(self.shared)
    }

    fn forget(&mut self, doc: NodeId) {
        if self.last.is_some_and(|(d, _)| d == doc) {
            self.last = None;
        }
        self.others.remove(&doc);
    }
}

/// Whether `data` is an HTML `img` element (see [`Dom::html_image_count`]).
fn is_html_image(data: &NodeData) -> bool {
    matches!(data, NodeData::Element(e) if e.namespace == Some(Namespace::Html) && &*e.local_name == "img")
}

impl Dom {
    /// An empty arena.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of live nodes.
    pub fn len(&self) -> usize {
        self.live
    }

    /// True if there are no live nodes.
    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    /// Number of nodes created in this arena so far (never decreases):
    /// the event loop compares it across collections to reclaim garbage
    /// nodes before they pile up.
    pub fn allocated(&self) -> u64 {
        self.allocated
    }

    /// Number of live HTML `img` elements in the arena, in any document,
    /// connected or not: lets a consumer that finds images by walking
    /// document trees know whether disconnected ones exist without
    /// visiting every node of the arena.
    pub fn html_image_count(&self) -> usize {
        self.html_images
    }

    /// Number of node slots (live and free) in the arena.
    pub fn slot_count(&self) -> usize {
        self.slots.len()
    }

    /// Approximate bytes of the arena's tables (node slots and the change
    /// log), for memory reports. Text and attribute strings owned by nodes
    /// are not included.
    pub fn table_bytes(&self) -> usize {
        self.slots.capacity() * std::mem::size_of::<Slot>()
            + self.free.table_bytes()
            + self.changes.capacity() * std::mem::size_of::<(u64, DomChange)>()
    }

    /// A counter that changes whenever any node is mutated (tree links,
    /// attributes, data). Live collections use it to invalidate caches.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// A counter that changes whenever a node whose node document is
    /// `document` is mutated (tree links, attributes, data, form and
    /// shadow state), a node is adopted into it, or a change is made that
    /// is not attributed to a document ([`Dom::bump_version`]). Unlike
    /// [`Dom::version`] it stays the same while only nodes of other
    /// documents of the arena change (a frame's document and its
    /// embedder's): what style and layout of one document are keyed on.
    /// Counters of different documents are unrelated.
    pub fn document_version(&self, document: NodeId) -> u64 {
        self.doc_versions.get(document)
    }

    /// Counts a change for the node document of `id` (for every document
    /// when `id` is stale).
    fn touch_document_of(&mut self, id: NodeId) {
        match self.try_node(id).map(|n| n.node_document) {
            Some(doc) => self.doc_versions.touch(doc),
            None => self.doc_versions.shared = self.doc_versions.shared.wrapping_add(1),
        }
    }

    /// Counts a change for `document`: nodes are adopted into it.
    pub(crate) fn note_adopted_into(&mut self, document: NodeId) {
        self.doc_versions.touch(document);
    }

    /// Records a mutation made through means the arena cannot see (it is
    /// bumped automatically by every mutating accessor). Incremental
    /// consumers cannot tell what changed: [`Dom::changes_since`] answers
    /// `None` for earlier versions.
    #[track_caller]
    pub fn bump_version(&mut self) {
        self.version = self.version.wrapping_add(1);
        self.doc_versions.shared = self.doc_versions.shared.wrapping_add(1);
        if rustomium_base::trace::enabled() {
            let at = std::panic::Location::caller();
            rustomium_base::trace::instant(
                rustomium_base::trace::Category::Style,
                "DOM change log reset",
                rustomium_base::trace_args![("at", format!("{}:{}", at.file(), at.line()))],
            );
        }
        self.forget_changes();
    }

    /// The changes made after `version` (oldest first), or `None` if the
    /// log does not reach back that far or a change was made that it does
    /// not describe ([`Dom::bump_version`]). Every mutating accessor is
    /// recorded, so this may include changes that changed nothing.
    pub fn changes_since(&self, version: u64) -> Option<&[(u64, DomChange)]> {
        if version < self.changes_floor || version > self.version {
            return None;
        }
        let start = self.changes.partition_point(|(v, _)| *v <= version);
        Some(&self.changes[start..])
    }

    fn forget_changes(&mut self) {
        self.changes.clear();
        self.style_changes.clear();
        self.changes_floor = self.version;
    }

    /// Records a change of `id`'s own state kept outside the node (custom
    /// element state, which `:defined` matches): incremental consumers see
    /// it like an attribute change, instead of losing the change log.
    pub(crate) fn record_data_change(&mut self, id: NodeId) {
        self.version = self.version.wrapping_add(1);
        self.touch_document_of(id);
        self.record_change(DomChange::Data(id));
    }

    /// Records that what `id`'s children are in the flat tree changed
    /// without a change of its DOM children (a shadow root attached to
    /// it, slot assignments): incremental consumers see it like a change
    /// of its children (restyle and relayout of the host), instead of
    /// losing the change log.
    /// Bumps the version for a change no consumer can see (nothing is
    /// logged, the log stays valid).
    pub(crate) fn note_invisible_change(&mut self) {
        self.version = self.version.wrapping_add(1);
        self.doc_versions.shared = self.doc_versions.shared.wrapping_add(1);
    }

    pub(crate) fn record_children_change(&mut self, id: NodeId) {
        self.version = self.version.wrapping_add(1);
        self.touch_document_of(id);
        self.record_change(DomChange::Children(id));
    }

    /// Records that state of `id` kept outside the DOM changed (the
    /// embedder's focus): incremental consumers see it like an attribute
    /// change. Ignored for stale ids.
    pub fn note_state_change(&mut self, id: NodeId) {
        if self.contains(id) {
            self.record_data_change(id);
        }
    }

    /// Stops logging the changes of `node` (a document: of its nodes; a
    /// document fragment: of its child list), a temporary node of a parser
    /// or of a script API that nothing outside the caller refers to: no
    /// consumer of the log ([`Dom::changes_since`]) knows the nodes it
    /// holds, and what they become once moved out of it is logged then
    /// (their insertion covers their subtrees). The version still moves
    /// on. The template contents owner document made for a document later
    /// is not logged either. Until [`Dom::resume_logging`].
    ///
    /// (A page that sets `innerHTML` in a loop builds hundreds of nodes per
    /// call: logging their construction filled the log, and every
    /// consumer lost it and started over, restyling the whole document.)
    pub fn stop_logging(&mut self, node: NodeId) {
        if !self.unlogged.contains(&node) {
            self.unlogged.push(node);
        }
    }

    /// Logs the changes of `node` (and of the template contents owner
    /// document of a document) again (see [`Dom::stop_logging`]).
    pub fn resume_logging(&mut self, node: NodeId) {
        let owner = match self.try_node(node).map(|n| &n.data) {
            Some(NodeData::Document(d)) => d.template_owner,
            _ => None,
        };
        self.unlogged.retain(|&d| d != node && Some(d) != owner);
    }

    /// Whether `change` is one [`Dom::stop_logging`] leaves out: a change
    /// of a node of an unlogged document, or of an unlogged fragment's
    /// child list.
    fn unlogged_change(&self, change: DomChange) -> bool {
        let (subject, parent) = match change {
            DomChange::Data(n) | DomChange::Children(n) => (n, None),
            DomChange::Inserted(n) => (n, self.try_node(n).and_then(|n| n.parent)),
            DomChange::Removed { parent, .. } => (parent, None),
        };
        // (A node's document is the document itself for a document.)
        self.try_node(subject).is_some_and(|n| {
            self.unlogged.contains(&n.node_document) || self.unlogged.contains(&subject)
        }) || parent.is_some_and(|p| self.unlogged.contains(&p))
    }

    pub(crate) fn record_change(&mut self, change: DomChange) {
        if !self.unlogged.is_empty() && self.unlogged_change(change) {
            return;
        }
        if self.changes.len() >= MAX_CHANGES {
            // Forget the older half only: consumers that caught up recently
            // (the next restyle, live collections) stay incremental.
            let drop = MAX_CHANGES / 2;
            self.changes_floor = self.changes[drop - 1].0;
            self.changes.drain(..drop);
            let floor = self.changes_floor;
            let keep = self.style_changes.partition_point(|&v| v <= floor);
            self.style_changes.drain(..keep);
        }
        self.changes.push((self.version, change));
    }

    /// True if `id` refers to a live node.
    pub fn contains(&self, id: NodeId) -> bool {
        self.try_node(id).is_some()
    }

    /// The live node in slot `index` ([`NodeId::index`]), if any.
    pub fn node_at(&self, index: u32) -> Option<NodeId> {
        let s = self.slots.get(index as usize)?;
        s.node.as_ref().map(|_| NodeId {
            index,
            generation: s.generation,
        })
    }

    /// Iterates over all live nodes (in slot order).
    pub fn all_nodes(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.slots.iter().enumerate().filter_map(|(i, s)| {
            s.node.as_ref().map(|_| NodeId {
                index: i as u32,
                generation: s.generation,
            })
        })
    }

    pub(crate) fn try_node(&self, id: NodeId) -> Option<&Node> {
        self.slots
            .get(id.index as usize)
            .filter(|s| s.generation == id.generation)
            .and_then(|s| s.node.as_ref())
    }

    pub(crate) fn node(&self, id: NodeId) -> &Node {
        self.try_node(id)
            .unwrap_or_else(|| panic!("stale or foreign {id:?}"))
    }

    pub(crate) fn node_mut(&mut self, id: NodeId) -> &mut Node {
        // Recorded with the version the write below produces.
        self.version = self.version.wrapping_add(1);
        self.record_change(DomChange::Data(id));
        self.version = self.version.wrapping_sub(1);
        if self
            .try_node(id)
            .is_some_and(|n| matches!(n.data, NodeData::Element(_)))
        {
            self.ids.touch(id);
        }
        self.node_mut_unrecorded(id)
    }

    /// The node, mutably, without counting a change (the caller did).
    fn node_mut_quiet(&mut self, id: NodeId) -> &mut Node {
        self.slots
            .get_mut(id.index as usize)
            .filter(|s| s.generation == id.generation)
            .and_then(|s| s.node.as_mut())
            .unwrap_or_else(|| panic!("stale or foreign {id:?}"))
    }

    /// [`Dom::node_mut`] for tree links: the caller records the change.
    pub(crate) fn node_mut_unrecorded(&mut self, id: NodeId) -> &mut Node {
        self.version = self.version.wrapping_add(1);
        self.touch_document_of(id);
        self.slots
            .get_mut(id.index as usize)
            .filter(|s| s.generation == id.generation)
            .and_then(|s| s.node.as_mut())
            .unwrap_or_else(|| panic!("stale or foreign {id:?}"))
    }

    fn alloc(&mut self, node_document: Option<NodeId>, data: NodeData) -> NodeId {
        self.live += 1;
        self.allocated += 1;
        if is_html_image(&data) {
            self.html_images += 1;
        }
        let element = matches!(data, NodeData::Element(_));
        let make = |id: NodeId| Node {
            parent: None,
            first_child: None,
            last_child: None,
            prev_sibling: None,
            next_sibling: None,
            node_document: node_document.unwrap_or(id),
            reflector: None,
            data,
            index: AtomicU32::new(0),
            index_stamp: AtomicU32::new(0),
            child_stamp: AtomicU32::new(0),
            child_count: 0,
        };
        if let Some(index) = self.free.pop_lowest() {
            let slot = &mut self.slots[index as usize];
            let id = NodeId {
                index,
                generation: slot.generation,
            };
            slot.node = Some(make(id));
            if element {
                self.ids.touch(id);
            }
            return id;
        }
        let index = u32::try_from(self.slots.len()).expect("fewer than 2^32 nodes");
        let id = NodeId {
            index,
            generation: 0,
        };
        self.slots.push(Slot {
            generation: 0,
            node: Some(make(id)),
        });
        if element {
            self.ids.touch(id);
        }
        id
    }

    /// Frees a single node slot. The caller must have unlinked it.
    pub(crate) fn free_node(&mut self, id: NodeId) {
        if let Some(slot) = self.slots.get_mut(id.index as usize)
            && slot.generation == id.generation
            && let Some(node) = slot.node.as_ref()
        {
            let image = is_html_image(&node.data);
            let document = matches!(node.data, NodeData::Document(_));
            let element = matches!(node.data, NodeData::Element(_));
            let reflected = node.reflector.is_some();
            // Dropped in place: taking the node out first copied all of it
            // (a page replacing large subtrees frees thousands at a time).
            slot.node = None;
            slot.generation = slot.generation.wrapping_add(1);
            if image {
                self.html_images -= 1;
            }
            if document {
                self.doc_versions.forget(id);
            }
            if reflected {
                set_bit(&mut self.reflected, id.index, false);
            }
            if element {
                self.ids.touch(id);
            }
            if !self.inline_styles.0.is_empty() {
                self.inline_styles.0.remove(&id);
            }
            self.forms.remove(id);
            self.shadow.remove(id);
            self.policy.forget(id);
            self.free.insert(id.index);
            self.live -= 1;
        }
    }

    // ------------------------------------------------------------------
    // Node creation
    // ------------------------------------------------------------------

    /// Creates a new, empty HTML document.
    pub fn create_document(&mut self) -> NodeId {
        self.alloc(None, NodeData::Document(DocumentData::default()))
    }

    /// Creates an element in `document`. HTML `template` elements get their
    /// template contents fragment (owned by the document's appropriate
    /// template contents owner document).
    ///
    /// <https://dom.spec.whatwg.org/#concept-create-element>
    pub fn create_element(
        &mut self,
        document: NodeId,
        namespace: Option<Namespace>,
        prefix: Option<&str>,
        local_name: &str,
        attributes: Vec<Attribute>,
    ) -> NodeId {
        let is_template = namespace == Some(Namespace::Html) && local_name == "template";
        let is_value = (namespace == Some(Namespace::Html))
            .then(|| {
                attributes
                    .iter()
                    .find(|a| a.namespace.is_none() && &*a.local_name == "is")
                    .map(|a| a.value.clone())
            })
            .flatten();
        let logged = self
            .policy
            .wants(namespace.as_ref(), local_name, &attributes);
        let element = self.alloc(
            Some(document),
            NodeData::Element(ElementData {
                namespace,
                prefix: prefix.map(Into::into),
                local_name: local_name.into(),
                attributes,
                template_contents: None,
                attr_nodes: AttrNodes::default(),
                class_bits: ClassWord::default(),
                attr_bits: ClassWord::default(),
            }),
        );
        if logged {
            self.policy.log(element);
        }
        if is_template {
            let owner = self.template_contents_owner_document(document);
            let contents = self.alloc(
                Some(owner),
                NodeData::DocumentFragment {
                    host: Some(element),
                },
            );
            if let NodeData::Element(e) = &mut self.node_mut(element).data {
                e.template_contents = Some(contents);
            }
        }
        self.init_custom_element_state(element, is_value.as_deref());
        element
    }

    /// Creates an HTML element with no attributes.
    pub fn create_html_element(&mut self, document: NodeId, local_name: &str) -> NodeId {
        self.create_element(
            document,
            Some(Namespace::Html),
            None,
            local_name,
            Vec::new(),
        )
    }

    /// Creates a Text node.
    pub fn create_text(&mut self, document: NodeId, data: &str) -> NodeId {
        self.alloc(Some(document), NodeData::Text(data.to_owned()))
    }

    /// Creates a Comment node.
    pub fn create_comment(&mut self, document: NodeId, data: &str) -> NodeId {
        self.alloc(Some(document), NodeData::Comment(data.to_owned()))
    }

    /// Creates a ProcessingInstruction node.
    pub fn create_processing_instruction(
        &mut self,
        document: NodeId,
        target: &str,
        data: &str,
    ) -> NodeId {
        self.alloc(
            Some(document),
            NodeData::ProcessingInstruction {
                target: target.into(),
                data: data.to_owned(),
            },
        )
    }

    /// Creates a DocumentType node.
    pub fn create_document_type(
        &mut self,
        document: NodeId,
        name: &str,
        public_id: &str,
        system_id: &str,
    ) -> NodeId {
        self.alloc(
            Some(document),
            NodeData::DocumentType {
                name: name.into(),
                public_id: public_id.into(),
                system_id: system_id.into(),
            },
        )
    }

    /// Creates an Attr node (with no owner element).
    pub fn create_attr(
        &mut self,
        document: NodeId,
        namespace: Option<Namespace>,
        prefix: Option<&str>,
        local_name: &str,
        value: &str,
    ) -> NodeId {
        self.alloc(
            Some(document),
            NodeData::Attr(AttrData {
                namespace,
                prefix: prefix.map(Into::into),
                local_name: local_name.into(),
                value: value.to_owned(),
                owner: None,
            }),
        )
    }

    /// Creates a DocumentFragment.
    pub fn create_document_fragment(&mut self, document: NodeId) -> NodeId {
        self.alloc(Some(document), NodeData::DocumentFragment { host: None })
    }

    /// The appropriate template contents owner document of `document`.
    ///
    /// <https://html.spec.whatwg.org/multipage/scripting.html#appropriate-template-contents-owner-document>
    pub fn template_contents_owner_document(&mut self, document: NodeId) -> NodeId {
        let (existing, is_owner) = match &self.node(document).data {
            NodeData::Document(d) => (d.template_owner, d.is_template_owner),
            _ => (None, true),
        };
        if is_owner {
            return document;
        }
        if let Some(owner) = existing {
            return owner;
        }
        let owner = self.alloc(
            None,
            NodeData::Document(DocumentData {
                is_template_owner: true,
                ..DocumentData::default()
            }),
        );
        if let NodeData::Document(d) = &mut self.node_mut(document).data {
            d.template_owner = Some(owner);
        }
        if self.unlogged.contains(&document) {
            self.unlogged.push(owner);
        }
        owner
    }

    // ------------------------------------------------------------------
    // Accessors
    // ------------------------------------------------------------------

    /// The node's data.
    pub fn data(&self, id: NodeId) -> &NodeData {
        &self.node(id).data
    }

    /// The node's data, mutably. Changing the variant is not supported.
    pub fn data_mut(&mut self, id: NodeId) -> &mut NodeData {
        let data = &mut self.node_mut(id).data;
        if let NodeData::Element(e) = data {
            e.class_bits.reset();
            e.attr_bits.reset();
        }
        data
    }

    /// The node type.
    pub fn node_type(&self, id: NodeId) -> NodeType {
        self.node(id).data.node_type()
    }

    /// The node document (a Document returns itself).
    ///
    /// <https://dom.spec.whatwg.org/#concept-node-document>
    pub fn node_document(&self, id: NodeId) -> NodeId {
        self.node(id).node_document
    }

    /// The parent.
    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.node(id).parent
    }

    /// The parent, if it is an element.
    pub fn parent_element(&self, id: NodeId) -> Option<NodeId> {
        self.parent(id).filter(|&p| self.element(p).is_some())
    }

    /// The first child.
    pub fn first_child(&self, id: NodeId) -> Option<NodeId> {
        self.node(id).first_child
    }

    /// The last child.
    pub fn last_child(&self, id: NodeId) -> Option<NodeId> {
        self.node(id).last_child
    }

    /// The next sibling.
    pub fn next_sibling(&self, id: NodeId) -> Option<NodeId> {
        self.node(id).next_sibling
    }

    /// The previous sibling.
    pub fn previous_sibling(&self, id: NodeId) -> Option<NodeId> {
        self.node(id).prev_sibling
    }

    /// True if the node has children.
    pub fn has_children(&self, id: NodeId) -> bool {
        self.node(id).first_child.is_some()
    }

    /// The children, in tree order.
    pub fn children(&self, id: NodeId) -> Children<'_> {
        Children {
            dom: self,
            next: self.first_child(id),
            next_back: self.last_child(id),
        }
    }

    /// The element children, in tree order.
    pub fn element_children(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        self.children(id).filter(|&c| self.element(c).is_some())
    }

    /// The ancestors, nearest first (not including `id`).
    pub fn ancestors(&self, id: NodeId) -> Ancestors<'_> {
        Ancestors {
            dom: self,
            next: self.parent(id),
        }
    }

    /// The inclusive descendants of `id` in tree order (pre-order),
    /// excluding template contents. Iterative, so depth is unbounded.
    pub fn descendants(&self, id: NodeId) -> Descendants<'_> {
        Descendants {
            dom: self,
            root: id,
            next: Some(id),
        }
    }

    /// The nodes following `start` in tree order, restricted to the
    /// subtree of `root` (which must be an inclusive ancestor of `start`).
    pub(crate) fn following_within(&self, root: NodeId, start: NodeId) -> Descendants<'_> {
        let mut it = Descendants {
            dom: self,
            root,
            next: Some(start),
        };
        it.next();
        it
    }

    /// The element descendants of `root` (not `root` itself) in tree order,
    /// with their data.
    pub fn descendant_elements(&self, root: NodeId) -> DescendantElements<'_> {
        DescendantElements {
            dom: self,
            root,
            at: Some((root, self.node(root))),
        }
    }

    /// The root (the topmost inclusive ancestor).
    ///
    /// <https://dom.spec.whatwg.org/#concept-tree-root>
    pub fn root(&self, id: NodeId) -> NodeId {
        self.ancestors(id).last().unwrap_or(id)
    }

    /// True if `ancestor` is an inclusive ancestor of `node`.
    pub fn is_inclusive_ancestor(&self, ancestor: NodeId, node: NodeId) -> bool {
        node == ancestor || self.ancestors(node).any(|a| a == ancestor)
    }

    /// The index of `id` among its siblings.
    ///
    /// O(1) amortized: the indices of a parent's children are computed
    /// together on the first query after a change that moved some of them
    /// (inserting before a child, removing a child that is not the last)
    /// and cached until the next such change; appending and removing the
    /// last child keep the cache.
    ///
    /// <https://dom.spec.whatwg.org/#concept-tree-index>
    pub fn index(&self, id: NodeId) -> usize {
        let n = self.node(id);
        let Some(parent) = n.parent else {
            return 0;
        };
        let stamp = self.node(parent).child_stamp.load(Relaxed);
        if stamp != 0 && n.index_stamp.load(Relaxed) == stamp {
            return n.index.load(Relaxed) as usize;
        }
        if n.prev_sibling.is_none() {
            return 0;
        }
        self.index_children(parent);
        n.index.load(Relaxed) as usize
    }

    /// Whether the index of `id` among its siblings is below `offset`
    /// (`false` without a parent). From the cache when it is up to date,
    /// else by walking towards both ends of the child list at once, which
    /// costs O(min(offset, children - offset)): live range bookkeeping only
    /// compares the index with boundary offsets.
    pub fn index_is_below(&self, id: NodeId, offset: u32) -> bool {
        let n = self.node(id);
        let Some(parent) = n.parent else {
            return false;
        };
        let p = self.node(parent);
        let stamp = p.child_stamp.load(Relaxed);
        if stamp != 0 && n.index_stamp.load(Relaxed) == stamp {
            return n.index.load(Relaxed) < offset;
        }
        let count = p.child_count;
        if offset == 0 {
            return false;
        }
        if offset >= count {
            return true;
        }
        // index < offset  <=>  previous siblings < offset
        //                 <=>  next siblings > count - 1 - offset
        let after_max = count - 1 - offset;
        let (mut back, mut fwd) = (n.prev_sibling, n.next_sibling);
        let (mut before, mut after) = (0u32, 0u32);
        let result = loop {
            match back {
                Some(c) => {
                    before += 1;
                    if before >= offset {
                        break false;
                    }
                    back = self.node(c).prev_sibling;
                }
                None => break true,
            }
            match fwd {
                Some(c) => {
                    after += 1;
                    if after > after_max {
                        break true;
                    }
                    fwd = self.node(c).next_sibling;
                }
                None => break false,
            }
        };
        self.index_work.store(
            self.index_work.load(Relaxed) + u64::from(before + after),
            Relaxed,
        );
        result
    }

    /// The number of children of `id`.
    pub fn child_count(&self, id: NodeId) -> usize {
        self.node(id).child_count as usize
    }

    /// Computes and caches the indices of `parent`'s children.
    fn index_children(&self, parent: NodeId) {
        let stamp = self.next_index_stamp();
        self.node(parent).child_stamp.store(stamp, Relaxed);
        let mut i = 0u32;
        let mut cur = self.first_child(parent);
        while let Some(c) = cur {
            let n = self.node(c);
            n.index.store(i, Relaxed);
            n.index_stamp.store(stamp, Relaxed);
            i += 1;
            cur = n.next_sibling;
        }
        self.index_work
            .store(self.index_work.load(Relaxed) + u64::from(i), Relaxed);
    }

    /// The number of children visited so far computing sibling indices
    /// (for tests that check [`Dom::index`] and [`Dom::tree_order`] stay
    /// O(1) amortized).
    pub fn index_work(&self) -> u64 {
        self.index_work.load(Relaxed)
    }

    /// A stamp not used by any cached index (stamps are unique until the
    /// counter wraps, when every cache is dropped).
    fn next_index_stamp(&self) -> u32 {
        let mut s = self.index_stamp.load(Relaxed).wrapping_add(1);
        if s == 0 {
            for n in self.slots.iter().filter_map(|s| s.node.as_ref()) {
                n.index_stamp.store(0, Relaxed);
                n.child_stamp.store(0, Relaxed);
            }
            s = 1;
        }
        self.index_stamp.store(s, Relaxed);
        s
    }

    /// Cache bookkeeping after `node` was linked into `parent` (before
    /// `child`, or appended).
    pub(crate) fn index_linked(&self, node: NodeId, parent: NodeId, appended: bool) {
        let n = self.node(node);
        let p = self.node(parent);
        n.index_stamp.store(0, Relaxed);
        if !appended {
            p.child_stamp.store(0, Relaxed);
            return;
        }
        let stamp = p.child_stamp.load(Relaxed);
        match n.prev_sibling {
            None => {
                let stamp = if stamp == 0 {
                    let s = self.next_index_stamp();
                    p.child_stamp.store(s, Relaxed);
                    s
                } else {
                    stamp
                };
                n.index.store(0, Relaxed);
                n.index_stamp.store(stamp, Relaxed);
            }
            Some(prev) => {
                let prev = self.node(prev);
                if stamp != 0 && prev.index_stamp.load(Relaxed) == stamp {
                    n.index.store(prev.index.load(Relaxed) + 1, Relaxed);
                    n.index_stamp.store(stamp, Relaxed);
                }
            }
        }
    }

    /// Cache bookkeeping after `node` was unlinked from `parent`; `last`:
    /// it was the last child (the other indices are unchanged).
    pub(crate) fn index_unlinked(&self, node: NodeId, parent: NodeId, last: bool) {
        self.node(node).index_stamp.store(0, Relaxed);
        if !last {
            self.node(parent).child_stamp.store(0, Relaxed);
        }
    }

    /// Element data, if `id` is an element.
    pub fn element(&self, id: NodeId) -> Option<&ElementData> {
        match &self.node(id).data {
            NodeData::Element(e) => Some(e),
            _ => None,
        }
    }

    /// Element data, mutably.
    pub fn element_mut(&mut self, id: NodeId) -> Option<&mut ElementData> {
        match &mut self.node_mut(id).data {
            NodeData::Element(e) => {
                e.class_bits.reset();
                e.attr_bits.reset();
                Some(e)
            }
            _ => None,
        }
    }

    /// True if `id` is an HTML element with local name `name`.
    pub fn is_html_element(&self, id: NodeId, name: &str) -> bool {
        self.element(id).is_some_and(|e| e.is_html(name))
    }

    /// The template contents of a `template` element.
    pub fn template_contents(&self, id: NodeId) -> Option<NodeId> {
        self.element(id).and_then(|e| e.template_contents)
    }

    /// The value of the attribute with qualified name `name`.
    pub fn get_attribute(&self, id: NodeId, name: &str) -> Option<&str> {
        self.element(id).and_then(|e| e.attribute(name))
    }

    /// Sets (or adds) an attribute in no namespace. For HTML elements in
    /// HTML documents, `name` is ASCII-lowercased first, as
    /// `setAttribute()` does. Returns false if `id` is not an element.
    ///
    /// <https://dom.spec.whatwg.org/#dom-element-setattribute>
    pub fn set_attribute(&mut self, id: NodeId, name: &str, value: &str) -> bool {
        let Some(e) = self.element_mut(id) else {
            return false;
        };
        let name = if e.namespace == Some(Namespace::Html) {
            name.to_ascii_lowercase()
        } else {
            name.to_owned()
        };
        if let Some(a) = e
            .attributes
            .iter_mut()
            .find(|a| a.has_qualified_name(&name))
        {
            a.value = value.to_owned();
        } else {
            e.attributes.push(Attribute::new(&name, value));
        }
        true
    }

    /// Sets (or adds) a namespaced attribute.
    ///
    /// <https://dom.spec.whatwg.org/#concept-element-attributes-set-value>
    pub fn set_attribute_ns(
        &mut self,
        id: NodeId,
        namespace: Option<Namespace>,
        prefix: Option<&str>,
        local_name: &str,
        value: &str,
    ) -> bool {
        let Some(e) = self.element_mut(id) else {
            return false;
        };
        if let Some(a) = e
            .attributes
            .iter_mut()
            .find(|a| a.namespace == namespace && *a.local_name == *local_name)
        {
            a.value = value.to_owned();
        } else {
            e.attributes.push(Attribute {
                namespace,
                prefix: prefix.map(Into::into),
                local_name: local_name.into(),
                value: value.to_owned(),
            });
        }
        true
    }

    /// Removes the first attribute with qualified name `name`. Returns its value.
    ///
    /// <https://dom.spec.whatwg.org/#dom-element-removeattribute>
    pub fn remove_attribute(&mut self, id: NodeId, name: &str) -> Option<String> {
        let e = self.element_mut(id)?;
        let i = e
            .attributes
            .iter()
            .position(|a| a.has_qualified_name(name))?;
        Some(e.attributes.remove(i).value)
    }

    /// Element data, mutably, for a change of its `style` attribute (in no
    /// namespace: its value, its addition or its removal) and nothing
    /// else: the change is logged like any other ([`DomChange::Data`]),
    /// and [`Dom::is_style_attribute_change`] tells it apart, so style
    /// resolution can restyle the element without matching its selectors
    /// again when none reads the attribute.
    pub fn style_attribute_mut(&mut self, id: NodeId) -> Option<&mut ElementData> {
        // (`node_mut` logs the change with the version it produces.)
        self.node_mut(id);
        let version = self.version;
        if self.changes.last().is_some_and(|c| c.0 == version) {
            self.style_changes.push(version);
        }
        match &mut self.node_mut_quiet(id).data {
            NodeData::Element(e) => {
                e.class_bits.reset();
                e.attr_bits.reset();
                Some(e)
            }
            _ => None,
        }
    }

    /// Whether the change logged with `version` (see
    /// [`Dom::changes_since`]) was made through [`Dom::style_attribute_mut`]:
    /// a change of the element's `style` attribute only.
    pub fn is_style_attribute_change(&self, version: u64) -> bool {
        self.style_changes.binary_search(&version).is_ok()
    }

    /// The parsed form of element `id`'s `style` attribute its users left
    /// with it (see [`Dom::set_inline_style`]).
    pub fn inline_style(&self, id: NodeId) -> Option<&Arc<dyn Any + Send + Sync>> {
        self.inline_styles.0.get(&id)
    }

    /// Leaves with element `id` a parsed form of its `style` attribute (the
    /// CSSOM's declaration block, which style resolution reads instead of
    /// parsing the attribute again), or removes it. The DOM does not look
    /// at it, and keeping it is not a change of the node: users check that
    /// it is the parse of the attribute's current value.
    pub fn set_inline_style(&mut self, id: NodeId, style: Option<Arc<dyn Any + Send + Sync>>) {
        if !self.contains(id) {
            return;
        }
        match style {
            Some(s) => {
                self.inline_styles.0.insert(id, s);
            }
            None => {
                self.inline_styles.0.remove(&id);
            }
        }
    }

    /// [`Dom::set_inline_style`]'s value, taken out.
    pub fn take_inline_style(&mut self, id: NodeId) -> Option<Arc<dyn Any + Send + Sync>> {
        self.inline_styles.0.remove(&id)
    }

    /// True if the element has an attribute with qualified name `name`.
    pub fn has_attribute(&self, id: NodeId, name: &str) -> bool {
        self.get_attribute(id, name).is_some()
    }

    /// The data of a Text, Comment or ProcessingInstruction node.
    ///
    /// <https://dom.spec.whatwg.org/#concept-cd-data>
    pub fn character_data(&self, id: NodeId) -> Option<&str> {
        match &self.node(id).data {
            NodeData::Text(s) | NodeData::Comment(s) => Some(s),
            NodeData::ProcessingInstruction { data, .. } => Some(data),
            _ => None,
        }
    }

    /// The data of a character data node, mutably.
    pub fn character_data_mut(&mut self, id: NodeId) -> Option<&mut String> {
        match &mut self.node_mut(id).data {
            NodeData::Text(s) | NodeData::Comment(s) => Some(s),
            NodeData::ProcessingInstruction { data, .. } => Some(data),
            _ => None,
        }
    }

    /// The document's mode.
    pub fn document_mode(&self, document: NodeId) -> DocumentMode {
        match &self.node(document).data {
            NodeData::Document(d) => d.mode,
            _ => DocumentMode::NoQuirks,
        }
    }

    /// Sets the document's mode.
    pub fn set_document_mode(&mut self, document: NodeId, mode: DocumentMode) {
        if let NodeData::Document(d) = &mut self.node_mut(document).data {
            d.mode = mode;
        }
    }

    /// Whether scripting is enabled for `document`.
    pub fn scripting_enabled(&self, document: NodeId) -> bool {
        matches!(&self.node(document).data, NodeData::Document(d) if d.scripting_enabled)
    }

    /// Sets whether scripting is enabled for `document`.
    pub fn set_scripting_enabled(&mut self, document: NodeId, enabled: bool) {
        if let NodeData::Document(d) = &mut self.node_mut(document).data {
            d.scripting_enabled = enabled;
        }
    }

    /// The document element (the first element child of the document).
    ///
    /// <https://dom.spec.whatwg.org/#document-element>
    pub fn document_element(&self, document: NodeId) -> Option<NodeId> {
        self.element_children(document).next()
    }

    /// The document's doctype.
    ///
    /// <https://dom.spec.whatwg.org/#dom-document-doctype>
    pub fn doctype(&self, document: NodeId) -> Option<NodeId> {
        self.children(document)
            .find(|&c| self.node_type(c) == NodeType::DocumentType)
    }

    /// The concatenated data of all Text descendants (`textContent` for
    /// elements and fragments; the data for character data nodes).
    ///
    /// <https://dom.spec.whatwg.org/#dom-node-textcontent>
    pub fn text_content(&self, id: NodeId) -> Option<String> {
        match &self.node(id).data {
            NodeData::Document(_) | NodeData::DocumentType { .. } => None,
            NodeData::Text(s) | NodeData::Comment(s) => Some(s.clone()),
            NodeData::ProcessingInstruction { data, .. } => Some(data.clone()),
            NodeData::Attr(a) => Some(self.attr_value(id).unwrap_or_else(|| a.value.clone())),
            NodeData::Element(_) | NodeData::DocumentFragment { .. } => {
                let mut out = String::new();
                for d in self.descendants(id) {
                    if let NodeData::Text(s) = &self.node(d).data {
                        out.push_str(s);
                    }
                }
                Some(out)
            }
        }
    }

    /// The value of an Attr node (read from its owner element if it has
    /// one).
    pub fn attr_value(&self, attr: NodeId) -> Option<String> {
        let NodeData::Attr(a) = &self.node(attr).data else {
            return None;
        };
        if let Some(owner) = a.owner
            && let Some(e) = self.try_node(owner).and_then(|n| match &n.data {
                NodeData::Element(e) => Some(e),
                _ => None,
            })
            && let Some(v) = e.attribute_ns(a.namespace.as_ref(), &a.local_name)
        {
            return Some(v.to_owned());
        }
        Some(a.value.clone())
    }

    /// Whether `id` is an HTML document (not an XML document).
    pub fn is_html_document(&self, id: NodeId) -> bool {
        matches!(&self.node(id).data, NodeData::Document(d) if !d.xml)
    }

    /// The document data of a Document node.
    pub fn document_data(&self, id: NodeId) -> Option<&DocumentData> {
        match &self.node(id).data {
            NodeData::Document(d) => Some(d),
            _ => None,
        }
    }

    /// The document data of a Document node, mutably.
    pub fn document_data_mut(&mut self, id: NodeId) -> Option<&mut DocumentData> {
        match &mut self.node_mut(id).data {
            NodeData::Document(d) => Some(d),
            _ => None,
        }
    }

    /// Like [`Dom::data`], but `None` for a stale id.
    pub fn try_data(&self, id: NodeId) -> Option<&NodeData> {
        self.try_node(id).map(|n| &n.data)
    }

    /// The reflector (JS wrapper) attached to a node, if any.
    pub fn reflector(&self, id: NodeId) -> Option<Reflector> {
        self.node(id).reflector
    }

    /// Attaches (or clears) a node's reflector.
    pub fn set_reflector(&mut self, id: NodeId, reflector: Option<Reflector>) {
        // Not a mutation of the node tree: the version counter is unchanged.
        if let Some(n) = self
            .slots
            .get_mut(id.index as usize)
            .filter(|s| s.generation == id.generation)
            .and_then(|s| s.node.as_mut())
        {
            n.reflector = reflector;
            set_bit(&mut self.reflected, id.index, reflector.is_some());
        }
    }

    /// The nodes that have a reflector, in index order. Visits one bit per
    /// arena slot, not the slots themselves.
    pub fn reflected_nodes(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.reflected
            .iter()
            .enumerate()
            .filter(|(_, w)| **w != 0)
            .flat_map(|(i, &w)| {
                let base = i as u32 * 64;
                (0..64u32)
                    .filter(move |b| w & (1 << b) != 0)
                    .map(move |b| base + b)
            })
            .map(|index| NodeId {
                index,
                generation: self.slots[index as usize].generation,
            })
    }
}

/// Sets or clears bit `index` of a bitset.
fn set_bit(bits: &mut Vec<u64>, index: u32, on: bool) {
    let (word, bit) = ((index / 64) as usize, index % 64);
    if on {
        if bits.len() <= word {
            bits.resize(word + 1, 0);
        }
        bits[word] |= 1 << bit;
    } else if let Some(w) = bits.get_mut(word) {
        *w &= !(1 << bit);
    }
}

/// Iterator over a node's children.
#[derive(Debug)]
pub struct Children<'a> {
    dom: &'a Dom,
    next: Option<NodeId>,
    next_back: Option<NodeId>,
}

impl Iterator for Children<'_> {
    type Item = NodeId;

    fn next(&mut self) -> Option<NodeId> {
        let cur = self.next?;
        if Some(cur) == self.next_back {
            self.next = None;
            self.next_back = None;
        } else {
            self.next = self.dom.next_sibling(cur);
        }
        Some(cur)
    }
}

impl DoubleEndedIterator for Children<'_> {
    fn next_back(&mut self) -> Option<NodeId> {
        let cur = self.next_back?;
        if Some(cur) == self.next {
            self.next = None;
            self.next_back = None;
        } else {
            self.next_back = self.dom.previous_sibling(cur);
        }
        Some(cur)
    }
}

/// Iterator over a node's ancestors.
#[derive(Debug)]
pub struct Ancestors<'a> {
    dom: &'a Dom,
    next: Option<NodeId>,
}

impl Iterator for Ancestors<'_> {
    type Item = NodeId;

    fn next(&mut self) -> Option<NodeId> {
        let cur = self.next?;
        self.next = self.dom.parent(cur);
        Some(cur)
    }
}

/// Pre-order iterator over inclusive descendants.
#[derive(Debug)]
pub struct Descendants<'a> {
    dom: &'a Dom,
    root: NodeId,
    next: Option<NodeId>,
}

impl Iterator for Descendants<'_> {
    type Item = NodeId;

    fn next(&mut self) -> Option<NodeId> {
        let cur = self.next?;
        self.next = self.dom.first_child(cur).or_else(|| {
            let mut n = cur;
            loop {
                if n == self.root {
                    return None;
                }
                if let Some(s) = self.dom.next_sibling(n) {
                    return Some(s);
                }
                n = self.dom.parent(n)?;
            }
        });
        Some(cur)
    }
}

/// Pre-order iterator over the element descendants of a node (not the node
/// itself), with their data: each node on the way is looked up once.
#[derive(Debug)]
pub struct DescendantElements<'a> {
    dom: &'a Dom,
    root: NodeId,
    at: Option<(NodeId, &'a Node)>,
}

impl<'a> Iterator for DescendantElements<'a> {
    type Item = (NodeId, &'a ElementData);

    fn next(&mut self) -> Option<Self::Item> {
        // (Taken: the iterator stays finished after the last node.)
        let (mut id, mut node) = self.at.take()?;
        loop {
            let next = match node.first_child {
                Some(c) => c,
                None => loop {
                    if id == self.root {
                        return None;
                    }
                    if let Some(s) = node.next_sibling {
                        break s;
                    }
                    id = node.parent?;
                    node = self.dom.node(id);
                },
            };
            id = next;
            node = self.dom.node(id);
            if let NodeData::Element(e) = &node.data {
                self.at = Some((id, node));
                return Some((id, e));
            }
        }
    }
}

#[cfg(test)]
mod free_slot_tests {
    use super::FreeSlots;

    #[test]
    fn lowest_free_slot_first() {
        let mut f = FreeSlots::default();
        assert_eq!(f.pop_lowest(), None);
        for i in [200, 5, 64, 63, 1000] {
            f.insert(i);
        }
        assert_eq!(f.pop_lowest(), Some(5));
        f.insert(2);
        assert_eq!(f.pop_lowest(), Some(2));
        assert_eq!(f.pop_lowest(), Some(63));
        assert_eq!(f.pop_lowest(), Some(64));
        f.insert(0);
        assert_eq!(f.pop_lowest(), Some(0));
        assert_eq!(f.pop_lowest(), Some(200));
        assert_eq!(f.pop_lowest(), Some(1000));
        assert_eq!(f.pop_lowest(), None);
        // Many slots, freed in any order, come back in ascending order.
        let mut order: Vec<u32> = (0..5000).map(|i| (i * 7919) % 5000).collect();
        for &i in &order {
            f.insert(i);
        }
        order.sort_unstable();
        let back: Vec<u32> = std::iter::from_fn(|| f.pop_lowest()).collect();
        assert_eq!(back, order);
    }
}
