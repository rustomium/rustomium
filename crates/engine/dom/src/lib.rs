//! The WHATWG DOM core: <https://dom.spec.whatwg.org/>.
//!
//! - [`Dom`] is an arena of nodes addressed by generational [`NodeId`]s. It
//!   can hold several documents, so adopting nodes between documents moves
//!   them without copying.
//! - Node kinds: Document (with its [`DocumentMode`]), DocumentType,
//!   Element (namespace, prefix, local name, ordered namespaced
//!   [`Attribute`]s, template contents), Text, Comment,
//!   ProcessingInstruction and DocumentFragment ([`NodeData`]).
//! - Tree mutation follows the spec's algorithms (pre-insert validity,
//!   insert, append, replace, remove, adopt) and reports [`DomException`]s;
//!   traversal is via parent/sibling accessors and the [`Children`],
//!   [`Ancestors`] and [`Descendants`] iterators. Everything is iterative,
//!   so arbitrarily deep trees are fine.
//! - [`parse_document`] / [`parse_fragment`] run the HTML parser
//!   (`rustomium-html-parser`) into the DOM through [`DomSink`], and
//!   [`serialize_children`] implements the HTML fragment serialization
//!   algorithm.
//! - [`parse_xml_document`] parses XML documents (namespaces, entities,
//!   CDATA, doctype; `parsererror` documents on errors).
//! - [`gc`] documents how nodes will become GC objects in the JS heap
//!   (decision D-05) and provides the tracing/collection hooks for it.

#![forbid(unsafe_code)]

pub mod forms;
pub mod gc;
mod html;
mod html_elements;
mod ids;
mod mutation;
mod node;
mod policy;
pub mod range;
mod serialize;
pub mod shadow;
pub mod testing;
pub mod toplayer;
mod xml;
pub mod xpath;

#[cfg(test)]
mod tests;

pub use html::{
    DomHolder, DomSink, GenericDomSink, OwnedDomSink, ParseOptions, parse_document, parse_fragment,
    parse_fragment_with,
};
pub use mutation::DomException;
pub use node::{
    Ancestors, AttrData, AttrNodes, Attribute, Children, ClassWord, DescendantElements,
    Descendants, DocumentData, DocumentMode, Dom, DomChange, ElementData, Namespace, NodeData,
    NodeId, NodeIdHasher, NodeMap, NodeSet, NodeType, Reflector, class_token_bits,
};
pub use range::{
    BoundaryPoint, HighlightEntry, HighlightRange, IteratorPointer, LiveIterator, LiveRange,
    RangeBounds, SelectionData, SelectionDirection, byte_to_utf16, utf16_len, utf16_to_byte,
};
pub use serialize::{serialize_children, serialize_children_with_shadow_roots, serialize_node};
pub use shadow::{
    CustomElementInfo, CustomElementState, FlatChildren, FormAssociated, FormDatum, FormValue,
    PropertyRegistrationText, ShadowRootData, ShadowRootMode, SlotAssignmentMode,
    is_valid_custom_element_name,
};
pub use xml::{PARSER_ERROR_NAMESPACE, parse_xml_document, parse_xml_document_with_error};
