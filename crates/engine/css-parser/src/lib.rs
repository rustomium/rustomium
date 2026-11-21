//! CSS syntax parsing into stylesheets, rules and declarations.
//!
//! An implementation of [CSS Syntax Module Level 3](https://www.w3.org/TR/css-syntax-3/)
//! (decision D-12: our own tokenizer, `cssparser` is not used):
//!
//! - [`preprocess`] and [`Tokenizer`] implement input preprocessing and
//!   tokenization, with [`SourceLocation`]s for every token;
//!   [`decode_stylesheet_bytes`] determines the encoding of a byte stream.
//! - The parser entry points build [`ComponentValue`] trees and rules:
//!   [`parse_stylesheet`], [`parse_rule_list`], [`parse_one_rule`],
//!   [`parse_block_contents`] (declarations mixed with nested rules, as CSS
//!   Nesting needs), [`parse_declaration_list`] (the legacy algorithm),
//!   [`parse_one_declaration`], [`parse_component_values`] and
//!   [`parse_one_component_value`]. Parsing never fails as a whole: errors are
//!   recorded as [`ParseError`]s with their positions and recovery follows
//!   the specification.
//! - Microsyntaxes: [`parse_an_plus_b`] and [`parse_urange`].
//! - [`serialize_component_values`] turns component values back into text.
//!
//! Nothing here panics on any input, and nesting depth is unbounded
//! (component value trees are built iteratively).

#![forbid(unsafe_code)]

mod encoding;
mod microsyntax;
mod parser;
mod serialize;
mod tokenizer;

#[cfg(test)]
mod tests;

pub use encoding::{Encoding, decode_stylesheet_bytes};
pub use microsyntax::{parse_an_plus_b, parse_urange};
pub use parser::{
    AtRule, BlockItem, BlockKind, ComponentValue, Declaration, Function, Parsed, QualifiedRule,
    Rule, SimpleBlock, parse_block_contents, parse_block_contents_from, parse_component_values,
    parse_component_values_with_options, parse_declaration_list, parse_one_component_value,
    parse_one_declaration, parse_one_rule, parse_rule_list, parse_rule_list_from, parse_stylesheet,
};
pub use serialize::{serialize_component_values, serialize_identifier, serialize_string};
pub use tokenizer::{
    ErrorKind, Numeric, ParseError, SourceLocation, Token, Tokenizer, TokenizerOptions, preprocess,
    tokenize,
};
