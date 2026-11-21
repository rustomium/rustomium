//! WHATWG HTML tokenizer and tree builder.
//!
//! - [`tokenizer`] implements
//!   <https://html.spec.whatwg.org/multipage/parsing.html#tokenization>.
//! - [`tree_builder`] implements
//!   <https://html.spec.whatwg.org/multipage/parsing.html#tree-construction>
//!   on top of a [`TreeSink`] supplied by the DOM (`rustomium-dom`).
//! - [`HtmlParser`], [`parse_document`] and [`parse_fragment`] wire the two
//!   together.

#![forbid(unsafe_code)]

mod driver;
pub mod testing;
pub mod tokenizer;
pub mod tree_builder;

pub use driver::{HtmlParser, parse_document, parse_fragment};
pub use tree_builder::{
    DeclarativeShadowRoot, ElementName, FragmentContext, InsertionMode, Namespace, NsAttribute,
    QuirksMode, TreeBuilder, TreeBuilderOptions, TreeSink,
};
