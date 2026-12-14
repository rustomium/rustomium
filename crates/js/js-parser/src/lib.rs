//! oxide-js: ECMAScript lexer, parser, AST and early errors.
//!
//! A hand-written recursive-descent parser for the latest
//! [ECMA-262](https://tc39.es/ecma262/) (scripts and modules), reporting all
//! early errors as [`ParseError`]s — including regular expression pattern
//! errors, via `oxide-js-regexp`.
//!
//! ```
//! let program = oxide_js_parser::parse_script("let x = 1 + 2;").unwrap();
//! assert_eq!(program.body.len(), 1);
//! assert!(oxide_js_parser::parse_module("let let = 1;").is_err());
//! ```
//!
//! The result is a [`Program`]: arenas of nodes ([`ast::Ast`]), the string
//! table ([`atom::Interner`]) and the top-level statement list. All nodes
//! carry byte-offset [`Span`]s; use [`LineIndex`] to turn them into
//! line/column positions.
//!
//! The parser never panics and never overflows the stack: nesting deeper
//! than [`ParseOptions::max_depth`] is reported as a `"too much nesting"`
//! error.

#![forbid(unsafe_code)]

pub mod ast;
pub mod atom;
mod lexer;
mod parser;
mod span;

use std::fmt;

pub use span::{LineCol, LineIndex, Span};

/// The goal symbol to parse ([§16.1](https://tc39.es/ecma262/#sec-scripts),
/// [§16.2](https://tc39.es/ecma262/#sec-modules)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Goal {
    /// `Script`: sloppy by default, Annex B HTML-like comments allowed.
    Script,
    /// `Module`: strict, top-level `await`, imports and exports.
    Module,
}

/// Parser configuration.
///
/// Parsing is recursive; two limits turn pathological nesting into a
/// `"too much nesting"` [`ParseError`] instead of a stack overflow. Both
/// apply; the stack limit adapts to the actual frame sizes of the build
/// (unoptimized builds use several times more stack per level).
#[derive(Debug, Clone)]
pub struct ParseOptions {
    /// Maximum syntactic nesting depth (statements, expressions, patterns).
    pub max_depth: u32,
    /// Maximum native stack, in bytes, the parser may use below the frame
    /// of the [`parse`] call. The default suits a 1 MiB thread stack (the
    /// Windows main thread); raise it when parsing on larger stacks.
    pub max_stack_bytes: usize,
    /// Context of direct `eval` code (which constructs are allowed).
    pub eval: Option<EvalContext>,
}

/// The syntactic context of direct eval code
/// ([§19.2.1.1 PerformEval](https://tc39.es/ecma262/#sec-performeval)).
#[derive(Debug, Clone, Default)]
pub struct EvalContext {
    /// The calling code is strict.
    pub strict: bool,
    /// `new.target` is allowed.
    pub new_target: bool,
    /// `super.x` is allowed.
    pub super_prop: bool,
    /// `super()` is allowed.
    pub super_call: bool,
    /// Inside a class field initializer (`arguments` is an error).
    pub in_field_init: bool,
    /// Private names visible at the call site (without `#`).
    pub private_names: Vec<String>,
}

impl Default for ParseOptions {
    fn default() -> Self {
        ParseOptions {
            max_depth: DEFAULT_MAX_DEPTH,
            max_stack_bytes: DEFAULT_MAX_STACK_BYTES,
            eval: None,
        }
    }
}

/// Default for [`ParseOptions::max_depth`].
pub const DEFAULT_MAX_DEPTH: u32 = 1000;

/// Default for [`ParseOptions::max_stack_bytes`] (512 KiB; regular
/// expression validation may use up to about 128 KiB more).
pub const DEFAULT_MAX_STACK_BYTES: usize = 512 * 1024;

/// An early (parse-time) `SyntaxError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    /// Description of the problem.
    pub message: String,
    /// Where it was detected.
    pub span: Span,
}

impl ParseError {
    pub(crate) fn new(message: impl Into<String>, span: Span) -> Self {
        ParseError {
            message: message.into(),
            span,
        }
    }

    /// The 1-based line/column of the error in `source`.
    pub fn line_col(&self, source: &str) -> LineCol {
        LineIndex::new(source).line_col(source, self.span.start)
    }

    /// Formats the error as `message (line:column)`.
    pub fn describe(&self, source: &str) -> String {
        let lc = self.line_col(source);
        format!("{} ({}:{})", self.message, lc.line, lc.column)
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (at byte {})", self.message, self.span.start)
    }
}

impl std::error::Error for ParseError {}

/// A parsed script or module.
#[derive(Debug)]
pub struct Program {
    /// Node arenas.
    pub ast: ast::Ast,
    /// String table for all [`atom::Atom`]s in `ast`.
    pub atoms: atom::Interner,
    /// Top-level statements (and module items).
    pub body: Box<[ast::StmtId]>,
    /// Which goal symbol was parsed.
    pub goal: Goal,
    /// Whether the top level is strict mode code (modules, or scripts with
    /// a `"use strict"` directive).
    pub strict: bool,
    /// The whole source.
    pub span: Span,
}

impl Program {
    /// Approximate bytes held by the syntax tree and its string table.
    pub fn heap_bytes(&self) -> usize {
        self.ast.heap_bytes() + self.atoms.heap_bytes() + self.body.len() * 4
    }

    /// Drops about `n` nodes and strings of the tree (the arenas from their
    /// ends, then the string table), so that a large tree can be freed a
    /// slice at a time instead of in one drop: the tree of a 2 MB script
    /// has a million nodes, many owning lists, and takes milliseconds to
    /// drop. Returns whether everything is released (the rest of the
    /// program is then only a few fixed-size fields).
    pub fn release_some(&mut self, mut n: usize) -> bool {
        let a = &mut self.ast;
        release_tail(&mut a.exprs, &mut n)
            && release_tail(&mut a.stmts, &mut n)
            && release_tail(&mut a.pats, &mut n)
            && release_tail(&mut a.functions, &mut n)
            && release_tail(&mut a.classes, &mut n)
            && self.atoms.release_some(&mut n)
    }
}

/// Drops up to `n` elements from the end of `v` and, once it is empty,
/// its buffer (counted as one element), deducting them from `n`. Returns
/// whether `v` is released.
pub fn release_tail<T>(v: &mut Vec<T>, n: &mut usize) -> bool {
    if v.capacity() == 0 {
        return true;
    }
    let k = (*n).min(v.len());
    v.truncate(v.len() - k);
    *n -= k;
    if v.is_empty() && *n > 0 {
        *v = Vec::new();
        *n -= 1;
        return true;
    }
    false
}

/// Parses `source` with the given goal and options.
pub fn parse(source: &str, goal: Goal, options: &ParseOptions) -> Result<Program, ParseError> {
    parser::Parser::new(source, goal, options)
        .parse_program()
        .map_err(|e| *e)
}

/// Parses a classic script with default options.
pub fn parse_script(source: &str) -> Result<Program, ParseError> {
    parse(source, Goal::Script, &ParseOptions::default())
}

/// Parses a module with default options.
pub fn parse_module(source: &str) -> Result<Program, ParseError> {
    parse(source, Goal::Module, &ParseOptions::default())
}

#[cfg(test)]
mod tests;
