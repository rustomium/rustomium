//! Conformance hooks driven by `cargo xtask html5lib`.
//!
//! These functions define the contract the tokenizer must satisfy for
//! [html5lib-tests](https://github.com/html5lib/html5lib-tests). Tree
//! construction tests run through the real DOM instead
//! (`rustomium_dom::testing::tree_construction`), since this crate has no
//! DOM of its own.

use std::fmt;

use crate::tokenizer::{ParseError, ParseErrorSink, State, Token, Tokenizer};

/// Returned by the hooks while the corresponding parser stage does not exist yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unimplemented;

impl fmt::Display for Unimplemented {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not implemented yet")
    }
}

impl std::error::Error for Unimplemented {}

/// A token in the shape used by html5lib-tests tokenizer tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestToken {
    /// `<!DOCTYPE ...>`.
    Doctype {
        /// Doctype name, if any.
        name: Option<String>,
        /// Public identifier, if any.
        public_id: Option<String>,
        /// System identifier, if any.
        system_id: Option<String>,
        /// The force-quirks flag.
        force_quirks: bool,
    },
    /// A start tag. Attributes are in source order; duplicates already dropped.
    StartTag {
        /// Lower-cased tag name.
        name: String,
        /// `(name, value)` pairs.
        attributes: Vec<(String, String)>,
        /// The self-closing flag.
        self_closing: bool,
    },
    /// An end tag.
    EndTag {
        /// Lower-cased tag name.
        name: String,
    },
    /// A comment.
    Comment(String),
    /// A processing instruction, `<?target data?>`.
    ProcessingInstruction {
        /// The PI target.
        target: String,
        /// The PI data (empty if none).
        data: String,
    },
    /// Character data. Adjacent character tokens may be split arbitrarily.
    Character(String),
}

/// Initial tokenizer state, as named by html5lib-tests' `initialStates`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenizerState {
    /// "Data state".
    Data,
    /// "PLAINTEXT state".
    Plaintext,
    /// "RCDATA state".
    Rcdata,
    /// "RAWTEXT state".
    Rawtext,
    /// "Script data state".
    ScriptData,
    /// "CDATA section state".
    CdataSection,
}

/// Tokenizes `input` starting in `initial_state`.
///
/// `last_start_tag` is the name of the last start tag emitted, used for
/// "appropriate end tag" checks in RCDATA/RAWTEXT/script states.
pub fn tokenize(
    input: &str,
    initial_state: TokenizerState,
    last_start_tag: Option<&str>,
) -> Result<Vec<TestToken>, Unimplemented> {
    let mut tokenizer = Tokenizer::new();
    tokenizer.set_state(initial_state.into());
    tokenizer.set_last_start_tag(last_start_tag);
    tokenizer.feed(input);
    tokenizer.end();
    Ok(collect(&mut tokenizer))
}

/// Like [`tokenize`], but also returns the parse errors, and feeds the input
/// in chunks of `chunk_chars` characters (`0` = all at once) to exercise
/// incremental tokenization.
pub fn tokenize_with_errors(
    input: &str,
    initial_state: TokenizerState,
    last_start_tag: Option<&str>,
    chunk_chars: usize,
) -> (Vec<TestToken>, Vec<ParseError>) {
    let mut tokenizer = Tokenizer::with_error_sink(Vec::new());
    tokenizer.set_state(initial_state.into());
    tokenizer.set_last_start_tag(last_start_tag);
    let mut tokens = Vec::new();
    if chunk_chars == 0 {
        tokenizer.feed(input);
    } else {
        let mut rest = input;
        while !rest.is_empty() {
            let split = rest
                .char_indices()
                .nth(chunk_chars)
                .map_or(rest.len(), |(i, _)| i);
            tokenizer.feed(&rest[..split]);
            rest = &rest[split..];
            tokens.extend(collect(&mut tokenizer));
        }
    }
    tokenizer.end();
    tokens.extend(collect(&mut tokenizer));
    (tokens, tokenizer.into_error_sink())
}

/// Drains available tokens, converting them to [`TestToken`]s (EOF dropped).
fn collect<E: ParseErrorSink>(tokenizer: &mut Tokenizer<E>) -> Vec<TestToken> {
    let mut out = Vec::new();
    while let Some(token) = tokenizer.next_token() {
        out.push(match token {
            Token::Doctype(d) => TestToken::Doctype {
                name: d.name,
                public_id: d.public_id,
                system_id: d.system_id,
                force_quirks: d.force_quirks,
            },
            Token::StartTag(t) => TestToken::StartTag {
                name: t.name,
                attributes: t
                    .attributes
                    .into_iter()
                    .map(|a| (a.name, a.value))
                    .collect(),
                self_closing: t.self_closing,
            },
            Token::EndTag(t) => TestToken::EndTag { name: t.name },
            Token::Comment(c) => TestToken::Comment(c),
            Token::ProcessingInstruction { target, data } => {
                TestToken::ProcessingInstruction { target, data }
            }
            Token::Characters(s) => TestToken::Character(s),
            Token::Eof => continue,
        });
    }
    out
}

impl From<TokenizerState> for State {
    fn from(state: TokenizerState) -> Self {
        match state {
            TokenizerState::Data => State::Data,
            TokenizerState::Plaintext => State::Plaintext,
            TokenizerState::Rcdata => State::Rcdata,
            TokenizerState::Rawtext => State::Rawtext,
            TokenizerState::ScriptData => State::ScriptData,
            TokenizerState::CdataSection => State::CdataSection,
        }
    }
}
