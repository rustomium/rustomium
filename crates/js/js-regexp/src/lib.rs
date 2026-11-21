//! oxide-js: ECMAScript regular expression compiler and matcher.
//!
//! This crate provides flag parsing, a full syntax validator for patterns
//! ([ECMA-262 §22.2.1](https://tc39.es/ecma262/#sec-patterns)), including
//! the `u` / `v` (UnicodeSets) modes, named groups (with ES2025 duplicate
//! names across alternatives), modifiers `(?i:…)`, and the Annex B grammar
//! for non-Unicode patterns
//! ([§B.1.2](https://tc39.es/ecma262/#sec-regular-expressions-patterns)).
//! The parser calls it for every regular expression literal.
//!
//! On top of the same grammar, [`Regex`] compiles patterns to a program for
//! a backtracking matcher implementing the pattern semantics of
//! [§22.2.2](https://tc39.es/ecma262/#sec-pattern-semantics), with a step
//! budget so that catastrophic backtracking can be interrupted.
//!
//! It also hosts the Unicode `ID_Start` / `ID_Continue` tables (module
//! [`unicode`]) shared with the lexer.

#![forbid(unsafe_code)]

mod charset;
#[rustfmt::skip]
mod match_tables;
mod matcher;
mod parser;
#[rustfmt::skip]
mod property_names;
mod regex;
#[rustfmt::skip]
mod unicode_tables;
mod validator;

use std::fmt;

pub use matcher::MatchLimit;
pub use regex::Regex;
pub use validator::validate;

/// Unicode identifier classification
/// ([UAX #31](https://www.unicode.org/reports/tr31/), as used by
/// [§12.7](https://tc39.es/ecma262/#sec-names-and-keywords)).
pub mod unicode {
    use crate::unicode_tables::{ID_CONTINUE, ID_START};

    fn in_table(table: &[(u32, u32)], cp: u32) -> bool {
        table
            .binary_search_by(|&(lo, hi)| {
                if hi < cp {
                    std::cmp::Ordering::Less
                } else if lo > cp {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .is_ok()
    }

    /// Whether `c` has the Unicode `ID_Start` property.
    pub fn is_id_start(c: char) -> bool {
        if c.is_ascii() {
            return c.is_ascii_alphabetic();
        }
        in_table(ID_START, c as u32)
    }

    /// Whether `c` has the Unicode `ID_Continue` property.
    pub fn is_id_continue(c: char) -> bool {
        if c.is_ascii() {
            return c.is_ascii_alphanumeric() || c == '_';
        }
        in_table(ID_CONTINUE, c as u32)
    }

    /// `IdentifierStartChar` ([§12.7](https://tc39.es/ecma262/#prod-IdentifierStartChar)).
    pub fn is_identifier_start(c: char) -> bool {
        c == '$' || c == '_' || is_id_start(c)
    }

    /// `IdentifierPartChar` ([§12.7](https://tc39.es/ecma262/#prod-IdentifierPartChar)).
    pub fn is_identifier_part(c: char) -> bool {
        c == '$' || c == '\u{200C}' || c == '\u{200D}' || is_id_continue(c)
    }
}

/// Parsed regular expression flags
/// ([§22.2.3.1](https://tc39.es/ecma262/#sec-regexpinitialize)).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Flags {
    /// `d`: generate match indices.
    pub has_indices: bool,
    /// `g`: global.
    pub global: bool,
    /// `i`: ignore case.
    pub ignore_case: bool,
    /// `m`: multiline.
    pub multiline: bool,
    /// `s`: dot matches all.
    pub dot_all: bool,
    /// `u`: Unicode mode.
    pub unicode: bool,
    /// `v`: Unicode sets mode.
    pub unicode_sets: bool,
    /// `y`: sticky.
    pub sticky: bool,
}

impl Flags {
    /// Parses a flags string. Unknown or repeated flags, and `u` together
    /// with `v`, are errors.
    pub fn parse(flags: &str) -> Result<Flags, RegExpError> {
        let mut f = Flags::default();
        for (i, c) in flags.char_indices() {
            let slot = match c {
                'd' => &mut f.has_indices,
                'g' => &mut f.global,
                'i' => &mut f.ignore_case,
                'm' => &mut f.multiline,
                's' => &mut f.dot_all,
                'u' => &mut f.unicode,
                'v' => &mut f.unicode_sets,
                'y' => &mut f.sticky,
                _ => {
                    return Err(RegExpError::new(
                        format!("invalid regular expression flag '{c}'"),
                        i,
                    ));
                }
            };
            if *slot {
                return Err(RegExpError::new(
                    format!("duplicate regular expression flag '{c}'"),
                    i,
                ));
            }
            *slot = true;
        }
        if f.unicode && f.unicode_sets {
            return Err(RegExpError::new(
                "regular expression flags 'u' and 'v' are exclusive",
                0,
            ));
        }
        Ok(f)
    }
}

/// A regular expression syntax error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegExpError {
    /// Human-readable description.
    pub message: String,
    /// Byte offset into the pattern (or flags) where the error was detected.
    pub offset: usize,
}

impl RegExpError {
    fn new(message: impl Into<String>, offset: usize) -> Self {
        RegExpError {
            message: message.into(),
            offset,
        }
    }
}

impl fmt::Display for RegExpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RegExpError {}
