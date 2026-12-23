//! The HTML tokenizer.
//!
//! An implementation of the state machine in
//! <https://html.spec.whatwg.org/multipage/parsing.html#tokenization>,
//! including input stream preprocessing (newline normalization and
//! control/noncharacter parse errors) and character references.
//!
//! # Driving the tokenizer
//!
//! Input is pushed with [`Tokenizer::feed`] (any number of chunks) and closed
//! with [`Tokenizer::end`]. Tokens are pulled with [`Tokenizer::next_token`]:
//! `None` means the tokenizer needs more input (or has already emitted
//! [`Token::Eof`]). Between tokens the tree builder may change tokenizer
//! state ([`Tokenizer::set_state`], [`Tokenizer::set_foreign_content`],
//! [`Tokenizer::set_last_start_tag`]), exactly where the spec has tree
//! construction affect tokenization. [`Tokenizer::run`] wraps this loop for a
//! [`TokenSink`].
//!
//! ```
//! use rustomium_html_parser::tokenizer::{Token, Tokenizer};
//!
//! let mut tok = Tokenizer::new();
//! tok.feed("<p class=x>Hi &amp; bye");
//! tok.end();
//! let tokens: Vec<Token> = std::iter::from_fn(|| tok.next_token()).collect();
//! assert!(matches!(&tokens[0], Token::StartTag(t) if t.name == "p"));
//! assert_eq!(tokens[1], Token::Characters("Hi & bye".into()));
//! assert_eq!(tokens[2], Token::Eof);
//! ```
//!
//! # Incremental input
//!
//! Every state consumes at most one character per step, and states that
//! need lookahead (markup declarations, `PUBLIC`/`SYSTEM`, named character
//! references) check that enough input is buffered before consuming
//! anything. When input runs out before the end has been signalled, the
//! tokenizer simply suspends and resumes on the next [`Tokenizer::feed`].
//! `document.write()` support can later insert text at the current read
//! position of the same buffer.

mod char_ref;
mod entities;
mod error;
mod token;

#[cfg(test)]
mod tests;

use std::collections::VecDeque;

pub use error::{ErrorCode, ParseError, ParseErrorSink, Position};
pub use token::{Attribute, Doctype, Tag, Token};

/// Tokenizer states that the tree construction stage (or a test harness)
/// may switch the tokenizer into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum State {
    /// <https://html.spec.whatwg.org/multipage/parsing.html#data-state>
    Data,
    /// <https://html.spec.whatwg.org/multipage/parsing.html#rcdata-state>
    Rcdata,
    /// <https://html.spec.whatwg.org/multipage/parsing.html#rawtext-state>
    Rawtext,
    /// <https://html.spec.whatwg.org/multipage/parsing.html#script-data-state>
    ScriptData,
    /// <https://html.spec.whatwg.org/multipage/parsing.html#plaintext-state>
    Plaintext,
    /// <https://html.spec.whatwg.org/multipage/parsing.html#cdata-section-state>
    CdataSection,
}

/// What a [`TokenSink`] wants the tokenizer to do after a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkResult {
    /// Keep tokenizing.
    Continue,
    /// Return from [`Tokenizer::run`] (e.g. the parser pause flag was set
    /// because a script must run). Call `run` again to resume.
    Pause,
}

/// Input set aside by [`Tokenizer::hold`].
#[derive(Debug, Clone, Default)]
pub struct HeldInput {
    text: String,
    closed: bool,
    pending_cr: bool,
}

/// Why [`Tokenizer::run`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    /// All buffered input was consumed; feed more (or call `end`).
    NeedInput,
    /// The sink returned [`SinkResult::Pause`].
    Paused,
    /// The end-of-file token was processed.
    Finished,
}

/// Consumer of tokens, typically the tree builder.
pub trait TokenSink {
    /// Handles one token. The sink may adjust the tokenizer (state, last
    /// start tag, foreign content flag) before the next token is produced.
    fn process_token<E: ParseErrorSink>(
        &mut self,
        token: Token,
        tokenizer: &mut Tokenizer<E>,
    ) -> SinkResult;
}

/// All tokenizer states, named after the spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum St {
    Data,
    Rcdata,
    Rawtext,
    ScriptData,
    Plaintext,
    TagOpen,
    EndTagOpen,
    TagName,
    RcdataLessThanSign,
    RcdataEndTagOpen,
    RcdataEndTagName,
    RawtextLessThanSign,
    RawtextEndTagOpen,
    RawtextEndTagName,
    ScriptDataLessThanSign,
    ScriptDataEndTagOpen,
    ScriptDataEndTagName,
    ScriptDataEscapeStart,
    ScriptDataEscapeStartDash,
    ScriptDataEscaped,
    ScriptDataEscapedDash,
    ScriptDataEscapedDashDash,
    ScriptDataEscapedLessThanSign,
    ScriptDataEscapedEndTagOpen,
    ScriptDataEscapedEndTagName,
    ScriptDataDoubleEscapeStart,
    ScriptDataDoubleEscaped,
    ScriptDataDoubleEscapedDash,
    ScriptDataDoubleEscapedDashDash,
    ScriptDataDoubleEscapedLessThanSign,
    ScriptDataDoubleEscapeEnd,
    BeforeAttributeName,
    AttributeName,
    AfterAttributeName,
    BeforeAttributeValue,
    AttributeValueDoubleQuoted,
    AttributeValueSingleQuoted,
    AttributeValueUnquoted,
    AfterAttributeValueQuoted,
    SelfClosingStartTag,
    BogusComment,
    MarkupDeclarationOpen,
    CommentStart,
    CommentStartDash,
    Comment,
    CommentLessThanSign,
    CommentLessThanSignBang,
    CommentLessThanSignBangDash,
    CommentLessThanSignBangDashDash,
    CommentEndDash,
    CommentEnd,
    CommentEndBang,
    Doctype,
    BeforeDoctypeName,
    DoctypeName,
    AfterDoctypeName,
    AfterDoctypePublicKeyword,
    BeforeDoctypePublicIdentifier,
    DoctypePublicIdentifierDoubleQuoted,
    DoctypePublicIdentifierSingleQuoted,
    AfterDoctypePublicIdentifier,
    BetweenDoctypePublicAndSystemIdentifiers,
    AfterDoctypeSystemKeyword,
    BeforeDoctypeSystemIdentifier,
    DoctypeSystemIdentifierDoubleQuoted,
    DoctypeSystemIdentifierSingleQuoted,
    AfterDoctypeSystemIdentifier,
    BogusDoctype,
    CdataSection,
    CdataSectionBracket,
    CdataSectionEnd,
    ProcessingInstructionOpen,
    ProcessingInstructionTarget,
    AfterProcessingInstructionTarget,
    ProcessingInstructionData,
    ProcessingInstructionQuestionable,
    CharacterReference,
    NamedCharacterReference,
    AmbiguousAmpersand,
    NumericCharacterReference,
    HexadecimalCharacterReferenceStart,
    HexadecimalCharacterReference,
    DecimalCharacterReference,
    NumericCharacterReferenceEnd,
}

impl From<State> for St {
    fn from(state: State) -> Self {
        match state {
            State::Data => St::Data,
            State::Rcdata => St::Rcdata,
            State::Rawtext => St::Rawtext,
            State::ScriptData => St::ScriptData,
            State::Plaintext => St::Plaintext,
            State::CdataSection => St::CdataSection,
        }
    }
}

/// Result of one state machine step.
enum Progress {
    Continue,
    Suspend,
}

/// Result of comparing buffered input against a fixed string.
#[derive(PartialEq, Eq)]
enum Look {
    Match,
    NoMatch,
    NeedMore,
}

fn look(rest: &str, pattern: &str, case_insensitive: bool) -> Look {
    let (r, p) = (rest.as_bytes(), pattern.as_bytes());
    let n = r.len().min(p.len());
    let same = if case_insensitive {
        r[..n].eq_ignore_ascii_case(&p[..n])
    } else {
        r[..n] == p[..n]
    };
    if !same {
        Look::NoMatch
    } else if n == p.len() {
        Look::Match
    } else {
        Look::NeedMore
    }
}

/// Length of the prefix of `s` made of characters that need no per-character
/// handling: not matched by `stop`, not NULL, and not an input stream parse
/// error (those go through [`Tokenizer::consume`] so they are reported).
fn scan_plain(s: &str, stop: impl Fn(u8) -> bool) -> usize {
    let bytes = s.as_bytes();
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        if b < 0x80 {
            if stop(b) || (b < 0x20 && !matches!(b, b'\t' | b'\n' | 0x0C)) || b == 0x7F {
                break;
            }
            i += 1;
        } else {
            let Some(c) = s[i..].chars().next() else {
                break;
            };
            if char_ref::input_stream_error(c).is_some() {
                break;
            }
            i += c.len_utf8();
        }
    }
    i
}

fn is_ws(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0C' | ' ')
}

/// Keeps consumed input around this long before compacting the buffer.
const COMPACT_THRESHOLD: usize = 64 * 1024;

/// The WHATWG HTML tokenizer.
///
/// `E` receives parse errors; use `()` to ignore them or a
/// `Vec<ParseError>` to collect them.
#[derive(Debug)]
pub struct Tokenizer<E: ParseErrorSink = ()> {
    errors: E,

    // ---- Input stream ----
    /// Preprocessed input (no U+000D). Bytes before `cur_pos` may be dropped.
    buf: String,
    /// Byte index of the next input character.
    pos: usize,
    /// See [`Tokenizer::script_start`].
    script_start: Position,
    /// Byte index of the current input character (or `buf.len()` at EOF).
    cur_pos: usize,
    /// Input before this byte index has been checked for input stream errors.
    checked_upto: usize,
    /// `end()` was called: running out of input means EOF.
    closed: bool,
    /// The last fed chunk ended in U+000D, so a leading U+000A is dropped.
    pending_cr: bool,
    /// Bytes removed from the front of `buf` so far.
    base: usize,
    /// Line tracking, lazily advanced: `line`/`column` describe `line_scan`.
    line_scan: usize,
    line: u32,
    column: u32,

    // ---- State ----
    state: St,
    return_state: St,
    foreign_content: bool,
    last_start_tag: Option<String>,
    finished: bool,

    // ---- Output ----
    pending_text: String,
    queue: VecDeque<Token>,

    // ---- Tokens under construction ----
    tmp: String,
    tag: Tag,
    tag_is_end: bool,
    attr_name: String,
    attr_value: String,
    attr_open: bool,
    attr_duplicate: bool,
    comment: String,
    doctype: Doctype,
    pi_target: String,
    pi_data: String,
    char_ref_code: u32,
}

impl Tokenizer<()> {
    /// Creates a tokenizer in the data state that ignores parse errors.
    pub fn new() -> Self {
        Self::with_error_sink(())
    }
}

impl Default for Tokenizer<()> {
    fn default() -> Self {
        Self::new()
    }
}

macro_rules! consume {
    ($self:ident) => {
        match $self.consume() {
            Some(c) => c,
            None => return Progress::Suspend,
        }
    };
}

impl<E: ParseErrorSink> Tokenizer<E> {
    /// Creates a tokenizer in the data state that reports parse errors to `errors`.
    pub fn with_error_sink(errors: E) -> Self {
        Self {
            errors,
            buf: String::new(),
            pos: 0,
            script_start: Position {
                line: 1,
                column: 1,
                offset: 0,
            },
            cur_pos: 0,
            checked_upto: 0,
            closed: false,
            pending_cr: false,
            base: 0,
            line_scan: 0,
            line: 1,
            column: 1,
            state: St::Data,
            return_state: St::Data,
            foreign_content: false,
            last_start_tag: None,
            finished: false,
            pending_text: String::new(),
            queue: VecDeque::new(),
            tmp: String::new(),
            tag: Tag::default(),
            tag_is_end: false,
            attr_name: String::new(),
            attr_value: String::new(),
            attr_open: false,
            attr_duplicate: false,
            comment: String::new(),
            doctype: Doctype::default(),
            pi_target: String::new(),
            pi_data: String::new(),
            char_ref_code: 0,
        }
    }

    // ------------------------------------------------------------------
    // Public API
    // ------------------------------------------------------------------

    /// Appends a chunk of decoded input, normalizing CR and CRLF to LF
    /// (also across chunk boundaries).
    ///
    /// <https://html.spec.whatwg.org/multipage/parsing.html#preprocessing-the-input-stream>
    pub fn feed(&mut self, chunk: &str) {
        if self.closed || chunk.is_empty() {
            return;
        }
        self.compact();
        let mut rest = chunk;
        if std::mem::take(&mut self.pending_cr)
            && let Some(after) = rest.strip_prefix('\n')
        {
            rest = after;
        }
        while let Some(i) = rest.find('\r') {
            self.buf.push_str(&rest[..i]);
            self.buf.push('\n');
            rest = &rest[i + 1..];
            if let Some(after) = rest.strip_prefix('\n') {
                rest = after;
            } else if rest.is_empty() {
                self.pending_cr = true;
            }
        }
        self.buf.push_str(rest);
    }

    /// Sets aside the not-yet-consumed input, so that input fed afterwards
    /// (e.g. by `document.write()` at the parser's insertion point) is
    /// tokenized first, and running out of it suspends instead of reaching
    /// EOF. [`Tokenizer::release`] puts the held input back after it.
    ///
    /// <https://html.spec.whatwg.org/multipage/parsing.html#insertion-point>
    pub fn hold(&mut self) -> HeldInput {
        // Bring the line tracking to `pos` so no index beyond it is kept.
        if self.line_scan <= self.pos {
            self.position_of(self.pos);
        } else {
            let p = self.position_of(self.pos);
            self.line = p.line;
            self.column = p.column;
            self.line_scan = self.pos;
        }
        let text = self.buf.split_off(self.pos);
        self.checked_upto = self.checked_upto.min(self.pos);
        let held = HeldInput {
            text,
            closed: self.closed,
            pending_cr: self.pending_cr,
        };
        self.closed = false;
        self.pending_cr = false;
        held
    }

    /// Appends input held by [`Tokenizer::hold`] after everything fed since.
    pub fn release(&mut self, held: HeldInput) {
        self.buf.push_str(&held.text);
        self.closed |= held.closed;
        self.pending_cr = held.pending_cr;
    }

    /// Signals the end of the input stream.
    pub fn end(&mut self) {
        self.closed = true;
    }

    /// True once [`Token::Eof`] has been produced.
    pub fn is_finished(&self) -> bool {
        self.finished && self.queue.is_empty()
    }

    /// Returns the next token, or `None` if more input is needed (or the
    /// end-of-file token was already returned).
    pub fn next_token(&mut self) -> Option<Token> {
        loop {
            if let Some(token) = self.queue.pop_front() {
                return Some(token);
            }
            if self.finished {
                return None;
            }
            if let Progress::Suspend = self.step() {
                return if self.pending_text.is_empty() {
                    None
                } else {
                    Some(Token::Characters(std::mem::take(&mut self.pending_text)))
                };
            }
        }
    }

    /// Feeds every available token to `sink` until input runs out, the sink
    /// pauses, or the end-of-file token has been processed.
    pub fn run<S: TokenSink>(&mut self, sink: &mut S) -> RunOutcome {
        while let Some(token) = self.next_token() {
            let eof = matches!(token, Token::Eof);
            let result = sink.process_token(token, self);
            if eof {
                return RunOutcome::Finished;
            }
            if result == SinkResult::Pause {
                return RunOutcome::Paused;
            }
        }
        if self.is_finished() {
            RunOutcome::Finished
        } else {
            RunOutcome::NeedInput
        }
    }

    /// Switches the tokenizer state, as tree construction does for e.g.
    /// `<title>` (RCDATA), `<style>` (RAWTEXT), `<script>` or `<plaintext>`.
    pub fn set_state(&mut self, state: State) {
        if matches!(state, State::ScriptData) {
            self.script_start = self.position();
        }
        self.state = state.into();
    }

    /// Sets "the tag name of the last start tag to have been emitted from
    /// this tokenizer", used for appropriate end tag checks. It is updated
    /// automatically whenever a start tag is emitted; this setter exists for
    /// fragment parsing and tests.
    ///
    /// <https://html.spec.whatwg.org/multipage/parsing.html#appropriate-end-tag-token>
    pub fn set_last_start_tag(&mut self, name: Option<&str>) {
        self.last_start_tag = name.map(str::to_owned);
    }

    /// The tag name of the last start tag emitted (or set).
    pub fn last_start_tag(&self) -> Option<&str> {
        self.last_start_tag.as_deref()
    }

    /// Tells the tokenizer whether "there is an adjusted current node and it
    /// is not an element in the HTML namespace". When true, `<![CDATA[`
    /// starts a CDATA section; otherwise it is a bogus comment. The tree
    /// builder must keep this up to date after each token.
    ///
    /// <https://html.spec.whatwg.org/multipage/parsing.html#markup-declaration-open-state>
    pub fn set_foreign_content(&mut self, foreign: bool) {
        self.foreign_content = foreign;
    }

    /// The position of the text of the last `<script>`.
    pub fn script_start(&self) -> Position {
        self.script_start
    }

    /// The position of the next input character.
    pub fn position(&mut self) -> Position {
        self.position_of(self.pos)
    }

    /// The error sink.
    pub fn error_sink(&self) -> &E {
        &self.errors
    }

    /// The error sink, mutably (e.g. to drain collected errors).
    pub fn error_sink_mut(&mut self) -> &mut E {
        &mut self.errors
    }

    /// Consumes the tokenizer, returning the error sink.
    pub fn into_error_sink(self) -> E {
        self.errors
    }

    // ------------------------------------------------------------------
    // Input handling
    // ------------------------------------------------------------------

    /// Drops consumed input once enough has accumulated.
    fn compact(&mut self) {
        let d = self.cur_pos.min(self.pos);
        if d < COMPACT_THRESHOLD || d * 2 < self.buf.len() {
            return;
        }
        if self.line_scan < d {
            self.position_of(d);
        }
        self.buf.drain(..d);
        self.pos -= d;
        self.cur_pos -= d;
        self.checked_upto -= d;
        self.line_scan -= d;
        self.base += d;
    }

    /// Computes line/column for byte index `p` of `buf`.
    fn position_of(&mut self, p: usize) -> Position {
        if p >= self.line_scan {
            for c in self.buf[self.line_scan..p].chars() {
                if c == '\n' {
                    self.line += 1;
                    self.column = 1;
                } else {
                    self.column += c.len_utf16() as u32;
                }
            }
            self.line_scan = p;
            return Position {
                line: self.line,
                column: self.column,
                offset: self.base + p,
            };
        }
        // Rare: a position slightly behind the scan point.
        let between = &self.buf[p..self.line_scan];
        let newlines = between.bytes().filter(|&b| b == b'\n').count();
        let column = if newlines == 0 {
            self.column as usize - between.chars().count()
        } else {
            let line_start = self.buf[..p].rfind('\n').map_or(0, |i| i + 1);
            self.buf[line_start..p].chars().count() + 1
        };
        Position {
            line: self.line - u32::try_from(newlines).unwrap_or(0),
            column: u32::try_from(column).unwrap_or(u32::MAX),
            offset: self.base + p,
        }
    }

    /// Consumes the next input character. `Some(None)` is EOF; `None` means
    /// more input is needed.
    fn consume(&mut self) -> Option<Option<char>> {
        match self.buf[self.pos..].chars().next() {
            Some(c) => {
                self.cur_pos = self.pos;
                self.pos += c.len_utf8();
                if self.cur_pos >= self.checked_upto {
                    self.checked_upto = self.pos;
                    if let Some(code) = char_ref::input_stream_error(c) {
                        self.error(code);
                    }
                }
                Some(Some(c))
            }
            None if self.closed => {
                self.cur_pos = self.pos;
                Some(None)
            }
            None => None,
        }
    }

    /// Consumes `n` bytes of already-inspected ASCII lookahead.
    fn advance(&mut self, n: usize) {
        debug_assert!(n > 0 && self.buf.is_char_boundary(self.pos + n));
        self.cur_pos = self.pos + n - 1;
        self.pos += n;
        self.checked_upto = self.checked_upto.max(self.pos);
    }

    /// Consumes a run of plain characters found by [`scan_plain`].
    fn advance_run(&mut self, n: usize) {
        self.pos += n;
        self.cur_pos = self.pos;
        self.checked_upto = self.checked_upto.max(self.pos);
    }

    /// "Reconsume in the `state`".
    fn reconsume(&mut self, state: St) {
        self.pos = self.cur_pos;
        self.state = state;
    }

    /// True if any of `patterns` could still match once more input arrives.
    fn need_more(&self, patterns: &[&str], case_insensitive: bool) -> bool {
        !self.closed
            && patterns
                .iter()
                .any(|p| look(&self.buf[self.pos..], p, case_insensitive) == Look::NeedMore)
    }

    fn error(&mut self, code: ErrorCode) {
        self.error_at(code, self.cur_pos);
    }

    fn error_at(&mut self, code: ErrorCode, at: usize) {
        let position = self.position_of(at);
        self.errors.report(ParseError { code, position });
    }

    // ------------------------------------------------------------------
    // Emitting
    // ------------------------------------------------------------------

    fn emit_char(&mut self, c: char) {
        self.pending_text.push(c);
    }

    fn emit(&mut self, token: Token) {
        if !self.pending_text.is_empty() {
            self.queue
                .push_back(Token::Characters(std::mem::take(&mut self.pending_text)));
        }
        self.queue.push_back(token);
    }

    fn emit_eof(&mut self) {
        self.emit(Token::Eof);
        self.finished = true;
    }

    fn emit_comment(&mut self) {
        let data = std::mem::take(&mut self.comment);
        self.emit(Token::Comment(data));
    }

    fn emit_doctype(&mut self) {
        let doctype = std::mem::take(&mut self.doctype);
        self.emit(Token::Doctype(doctype));
    }

    fn emit_processing_instruction(&mut self) {
        let target = std::mem::take(&mut self.pi_target);
        let data = std::mem::take(&mut self.pi_data);
        self.emit(Token::ProcessingInstruction { target, data });
    }

    fn emit_tag(&mut self) {
        self.finish_attribute();
        let tag = std::mem::take(&mut self.tag);
        if self.tag_is_end {
            if !tag.attributes.is_empty() {
                self.error(ErrorCode::EndTagWithAttributes);
            }
            if tag.self_closing {
                self.error(ErrorCode::EndTagWithTrailingSolidus);
            }
            self.emit(Token::EndTag(tag));
        } else {
            match &mut self.last_start_tag {
                Some(last) => {
                    last.clear();
                    last.push_str(&tag.name);
                }
                None => self.last_start_tag = Some(tag.name.clone()),
            }
            self.emit(Token::StartTag(tag));
        }
    }

    // ------------------------------------------------------------------
    // Token construction helpers
    // ------------------------------------------------------------------

    fn new_tag(&mut self, end: bool) {
        self.tag = Tag::default();
        self.tag_is_end = end;
        self.attr_open = false;
    }

    fn start_attribute(&mut self) {
        self.finish_attribute();
        self.attr_open = true;
        self.attr_duplicate = false;
        self.attr_name.clear();
        self.attr_value.clear();
    }

    /// Run when leaving the attribute name state.
    ///
    /// <https://html.spec.whatwg.org/multipage/parsing.html#attribute-name-state>
    fn check_duplicate_attribute(&mut self) {
        if self.tag.attributes.iter().any(|a| a.name == self.attr_name) {
            self.attr_duplicate = true;
            self.tag.duplicate_attributes = true;
            self.error(ErrorCode::DuplicateAttribute);
        }
    }

    fn finish_attribute(&mut self) {
        if std::mem::take(&mut self.attr_open) && !self.attr_duplicate {
            self.tag.attributes.push(Attribute {
                name: std::mem::take(&mut self.attr_name),
                value: std::mem::take(&mut self.attr_value),
            });
        }
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#appropriate-end-tag-token>
    fn is_appropriate_end_tag(&self) -> bool {
        self.tag_is_end && self.last_start_tag.as_deref() == Some(self.tag.name.as_str())
    }

    fn public_id(&mut self) -> &mut String {
        self.doctype.public_id.get_or_insert_with(String::new)
    }

    fn system_id(&mut self) -> &mut String {
        self.doctype.system_id.get_or_insert_with(String::new)
    }

    /// Emits a DOCTYPE with force-quirks set, then EOF ("eof-in-doctype").
    fn eof_in_doctype(&mut self) {
        self.error(ErrorCode::EofInDoctype);
        self.doctype.force_quirks = true;
        self.emit_doctype();
        self.emit_eof();
    }

    /// "Convert the temporary buffer to a comment."
    ///
    /// <https://html.spec.whatwg.org/multipage/parsing.html#tokenization>
    fn temporary_buffer_to_comment(&mut self) {
        self.comment.clear();
        self.comment.push('?');
        self.comment.push_str(&self.tmp);
    }

    // ------------------------------------------------------------------
    // Character references
    // ------------------------------------------------------------------

    fn begin_character_reference(&mut self, return_state: St) {
        self.return_state = return_state;
        self.tmp.clear();
        self.tmp.push('&');
        self.state = St::CharacterReference;
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#charref-in-attribute>
    fn in_attribute(&self) -> bool {
        matches!(
            self.return_state,
            St::AttributeValueDoubleQuoted
                | St::AttributeValueSingleQuoted
                | St::AttributeValueUnquoted
        )
    }

    /// "Flush code points consumed as a character reference."
    fn flush_character_reference(&mut self) {
        if self.in_attribute() {
            self.attr_value.push_str(&self.tmp);
        } else {
            self.pending_text.push_str(&self.tmp);
        }
    }

    // ------------------------------------------------------------------
    // Shared state bodies
    // ------------------------------------------------------------------

    /// RCDATA/RAWTEXT/script data (escaped) end tag open states.
    fn end_tag_open(&mut self, c: Option<char>, name_state: St, fallback: St) {
        match c {
            Some(c) if c.is_ascii_alphabetic() => {
                self.new_tag(true);
                self.reconsume(name_state);
            }
            _ => {
                self.pending_text.push_str("</");
                self.reconsume(fallback);
            }
        }
    }

    /// RCDATA/RAWTEXT/script data (escaped) end tag name states.
    fn end_tag_name(&mut self, c: Option<char>, fallback: St) {
        match c {
            Some(c) if is_ws(c) && self.is_appropriate_end_tag() => {
                self.state = St::BeforeAttributeName;
            }
            Some('/') if self.is_appropriate_end_tag() => self.state = St::SelfClosingStartTag,
            Some('>') if self.is_appropriate_end_tag() => {
                self.state = St::Data;
                self.emit_tag();
            }
            Some(c) if c.is_ascii_alphabetic() => {
                self.tag.name.push(c.to_ascii_lowercase());
                self.tmp.push(c);
            }
            _ => {
                self.pending_text.push_str("</");
                self.pending_text.push_str(&self.tmp);
                self.reconsume(fallback);
            }
        }
    }

    // ------------------------------------------------------------------
    // The state machine
    // ------------------------------------------------------------------

    #[allow(clippy::too_many_lines)]
    fn step(&mut self) -> Progress {
        match self.state {
            // https://html.spec.whatwg.org/multipage/parsing.html#data-state
            St::Data => {
                let n = scan_plain(&self.buf[self.pos..], |b| b == b'&' || b == b'<');
                if n > 0 {
                    self.pending_text
                        .push_str(&self.buf[self.pos..self.pos + n]);
                    self.advance_run(n);
                    return Progress::Continue;
                }
                match consume!(self) {
                    Some('&') => self.begin_character_reference(St::Data),
                    Some('<') => self.state = St::TagOpen,
                    Some('\0') => {
                        self.error(ErrorCode::UnexpectedNullCharacter);
                        self.emit_char('\0');
                    }
                    None => self.emit_eof(),
                    Some(c) => self.emit_char(c),
                }
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#rcdata-state
            St::Rcdata => {
                let n = scan_plain(&self.buf[self.pos..], |b| b == b'&' || b == b'<');
                if n > 0 {
                    self.pending_text
                        .push_str(&self.buf[self.pos..self.pos + n]);
                    self.advance_run(n);
                    return Progress::Continue;
                }
                match consume!(self) {
                    Some('&') => self.begin_character_reference(St::Rcdata),
                    Some('<') => self.state = St::RcdataLessThanSign,
                    Some('\0') => {
                        self.error(ErrorCode::UnexpectedNullCharacter);
                        self.emit_char('\u{FFFD}');
                    }
                    None => self.emit_eof(),
                    Some(c) => self.emit_char(c),
                }
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#rawtext-state
            // https://html.spec.whatwg.org/multipage/parsing.html#script-data-state
            St::Rawtext | St::ScriptData => {
                let n = scan_plain(&self.buf[self.pos..], |b| b == b'<');
                if n > 0 {
                    self.pending_text
                        .push_str(&self.buf[self.pos..self.pos + n]);
                    self.advance_run(n);
                    return Progress::Continue;
                }
                match consume!(self) {
                    Some('<') => {
                        self.state = if self.state == St::Rawtext {
                            St::RawtextLessThanSign
                        } else {
                            St::ScriptDataLessThanSign
                        };
                    }
                    Some('\0') => {
                        self.error(ErrorCode::UnexpectedNullCharacter);
                        self.emit_char('\u{FFFD}');
                    }
                    None => self.emit_eof(),
                    Some(c) => self.emit_char(c),
                }
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#plaintext-state
            St::Plaintext => {
                let n = scan_plain(&self.buf[self.pos..], |_| false);
                if n > 0 {
                    self.pending_text
                        .push_str(&self.buf[self.pos..self.pos + n]);
                    self.advance_run(n);
                    return Progress::Continue;
                }
                match consume!(self) {
                    Some('\0') => {
                        self.error(ErrorCode::UnexpectedNullCharacter);
                        self.emit_char('\u{FFFD}');
                    }
                    None => self.emit_eof(),
                    Some(c) => self.emit_char(c),
                }
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#tag-open-state
            St::TagOpen => match consume!(self) {
                Some('!') => self.state = St::MarkupDeclarationOpen,
                Some('/') => self.state = St::EndTagOpen,
                Some(c) if c.is_ascii_alphabetic() => {
                    self.new_tag(false);
                    self.reconsume(St::TagName);
                }
                Some('?') => {
                    self.tmp.clear();
                    self.state = St::ProcessingInstructionOpen;
                }
                None => {
                    self.error(ErrorCode::EofBeforeTagName);
                    self.emit_char('<');
                    self.emit_eof();
                }
                Some(_) => {
                    self.error(ErrorCode::InvalidFirstCharacterOfTagName);
                    self.emit_char('<');
                    self.reconsume(St::Data);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#end-tag-open-state
            St::EndTagOpen => match consume!(self) {
                Some(c) if c.is_ascii_alphabetic() => {
                    self.new_tag(true);
                    self.reconsume(St::TagName);
                }
                Some('>') => {
                    self.error(ErrorCode::MissingEndTagName);
                    self.state = St::Data;
                }
                None => {
                    self.error(ErrorCode::EofBeforeTagName);
                    self.pending_text.push_str("</");
                    self.emit_eof();
                }
                Some(_) => {
                    self.error(ErrorCode::InvalidFirstCharacterOfTagName);
                    self.comment.clear();
                    self.reconsume(St::BogusComment);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#tag-name-state
            St::TagName => match consume!(self) {
                Some(c) if is_ws(c) => self.state = St::BeforeAttributeName,
                Some('/') => self.state = St::SelfClosingStartTag,
                Some('>') => {
                    self.state = St::Data;
                    self.emit_tag();
                }
                Some('\0') => {
                    self.error(ErrorCode::UnexpectedNullCharacter);
                    self.tag.name.push('\u{FFFD}');
                }
                None => {
                    self.error(ErrorCode::EofInTag);
                    self.emit_eof();
                }
                Some(c) => self.tag.name.push(c.to_ascii_lowercase()),
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#rcdata-less-than-sign-state
            St::RcdataLessThanSign => match consume!(self) {
                Some('/') => {
                    self.tmp.clear();
                    self.state = St::RcdataEndTagOpen;
                }
                _ => {
                    self.emit_char('<');
                    self.reconsume(St::Rcdata);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#rcdata-end-tag-open-state
            St::RcdataEndTagOpen => {
                let c = consume!(self);
                self.end_tag_open(c, St::RcdataEndTagName, St::Rcdata);
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#rcdata-end-tag-name-state
            St::RcdataEndTagName => {
                let c = consume!(self);
                self.end_tag_name(c, St::Rcdata);
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#rawtext-less-than-sign-state
            St::RawtextLessThanSign => match consume!(self) {
                Some('/') => {
                    self.tmp.clear();
                    self.state = St::RawtextEndTagOpen;
                }
                _ => {
                    self.emit_char('<');
                    self.reconsume(St::Rawtext);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#rawtext-end-tag-open-state
            St::RawtextEndTagOpen => {
                let c = consume!(self);
                self.end_tag_open(c, St::RawtextEndTagName, St::Rawtext);
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#rawtext-end-tag-name-state
            St::RawtextEndTagName => {
                let c = consume!(self);
                self.end_tag_name(c, St::Rawtext);
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#script-data-less-than-sign-state
            St::ScriptDataLessThanSign => match consume!(self) {
                Some('/') => {
                    self.tmp.clear();
                    self.state = St::ScriptDataEndTagOpen;
                }
                Some('!') => {
                    self.state = St::ScriptDataEscapeStart;
                    self.pending_text.push_str("<!");
                }
                _ => {
                    self.emit_char('<');
                    self.reconsume(St::ScriptData);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#script-data-end-tag-open-state
            St::ScriptDataEndTagOpen => {
                let c = consume!(self);
                self.end_tag_open(c, St::ScriptDataEndTagName, St::ScriptData);
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#script-data-end-tag-name-state
            St::ScriptDataEndTagName => {
                let c = consume!(self);
                self.end_tag_name(c, St::ScriptData);
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#script-data-escape-start-state
            St::ScriptDataEscapeStart => match consume!(self) {
                Some('-') => {
                    self.state = St::ScriptDataEscapeStartDash;
                    self.emit_char('-');
                }
                _ => self.reconsume(St::ScriptData),
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#script-data-escape-start-dash-state
            St::ScriptDataEscapeStartDash => match consume!(self) {
                Some('-') => {
                    self.state = St::ScriptDataEscapedDashDash;
                    self.emit_char('-');
                }
                _ => self.reconsume(St::ScriptData),
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#script-data-escaped-state
            St::ScriptDataEscaped => {
                let n = scan_plain(&self.buf[self.pos..], |b| b == b'-' || b == b'<');
                if n > 0 {
                    self.pending_text
                        .push_str(&self.buf[self.pos..self.pos + n]);
                    self.advance_run(n);
                    return Progress::Continue;
                }
                match consume!(self) {
                    Some('-') => {
                        self.state = St::ScriptDataEscapedDash;
                        self.emit_char('-');
                    }
                    Some('<') => self.state = St::ScriptDataEscapedLessThanSign,
                    Some('\0') => {
                        self.error(ErrorCode::UnexpectedNullCharacter);
                        self.emit_char('\u{FFFD}');
                    }
                    None => {
                        self.error(ErrorCode::EofInScriptHtmlCommentLikeText);
                        self.emit_eof();
                    }
                    Some(c) => self.emit_char(c),
                }
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#script-data-escaped-dash-state
            St::ScriptDataEscapedDash => match consume!(self) {
                Some('-') => {
                    self.state = St::ScriptDataEscapedDashDash;
                    self.emit_char('-');
                }
                Some('<') => self.state = St::ScriptDataEscapedLessThanSign,
                Some('\0') => {
                    self.error(ErrorCode::UnexpectedNullCharacter);
                    self.state = St::ScriptDataEscaped;
                    self.emit_char('\u{FFFD}');
                }
                None => {
                    self.error(ErrorCode::EofInScriptHtmlCommentLikeText);
                    self.emit_eof();
                }
                Some(c) => {
                    self.state = St::ScriptDataEscaped;
                    self.emit_char(c);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#script-data-escaped-dash-dash-state
            St::ScriptDataEscapedDashDash => match consume!(self) {
                Some('-') => self.emit_char('-'),
                Some('<') => self.state = St::ScriptDataEscapedLessThanSign,
                Some('>') => {
                    self.state = St::ScriptData;
                    self.emit_char('>');
                }
                Some('\0') => {
                    self.error(ErrorCode::UnexpectedNullCharacter);
                    self.state = St::ScriptDataEscaped;
                    self.emit_char('\u{FFFD}');
                }
                None => {
                    self.error(ErrorCode::EofInScriptHtmlCommentLikeText);
                    self.emit_eof();
                }
                Some(c) => {
                    self.state = St::ScriptDataEscaped;
                    self.emit_char(c);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#script-data-escaped-less-than-sign-state
            St::ScriptDataEscapedLessThanSign => match consume!(self) {
                Some('/') => {
                    self.tmp.clear();
                    self.state = St::ScriptDataEscapedEndTagOpen;
                }
                Some(c) if c.is_ascii_alphabetic() => {
                    self.tmp.clear();
                    self.emit_char('<');
                    self.reconsume(St::ScriptDataDoubleEscapeStart);
                }
                _ => {
                    self.emit_char('<');
                    self.reconsume(St::ScriptDataEscaped);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#script-data-escaped-end-tag-open-state
            St::ScriptDataEscapedEndTagOpen => {
                let c = consume!(self);
                self.end_tag_open(c, St::ScriptDataEscapedEndTagName, St::ScriptDataEscaped);
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#script-data-escaped-end-tag-name-state
            St::ScriptDataEscapedEndTagName => {
                let c = consume!(self);
                self.end_tag_name(c, St::ScriptDataEscaped);
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#script-data-double-escape-start-state
            St::ScriptDataDoubleEscapeStart => match consume!(self) {
                Some(c) if is_ws(c) || c == '/' || c == '>' => {
                    self.state = if self.tmp == "script" {
                        St::ScriptDataDoubleEscaped
                    } else {
                        St::ScriptDataEscaped
                    };
                    self.emit_char(c);
                }
                Some(c) if c.is_ascii_alphabetic() => {
                    self.tmp.push(c.to_ascii_lowercase());
                    self.emit_char(c);
                }
                _ => self.reconsume(St::ScriptDataEscaped),
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#script-data-double-escaped-state
            St::ScriptDataDoubleEscaped => {
                let n = scan_plain(&self.buf[self.pos..], |b| b == b'-' || b == b'<');
                if n > 0 {
                    self.pending_text
                        .push_str(&self.buf[self.pos..self.pos + n]);
                    self.advance_run(n);
                    return Progress::Continue;
                }
                match consume!(self) {
                    Some('-') => {
                        self.state = St::ScriptDataDoubleEscapedDash;
                        self.emit_char('-');
                    }
                    Some('<') => {
                        self.state = St::ScriptDataDoubleEscapedLessThanSign;
                        self.emit_char('<');
                    }
                    Some('\0') => {
                        self.error(ErrorCode::UnexpectedNullCharacter);
                        self.emit_char('\u{FFFD}');
                    }
                    None => {
                        self.error(ErrorCode::EofInScriptHtmlCommentLikeText);
                        self.emit_eof();
                    }
                    Some(c) => self.emit_char(c),
                }
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#script-data-double-escaped-dash-state
            St::ScriptDataDoubleEscapedDash => match consume!(self) {
                Some('-') => {
                    self.state = St::ScriptDataDoubleEscapedDashDash;
                    self.emit_char('-');
                }
                Some('<') => {
                    self.state = St::ScriptDataDoubleEscapedLessThanSign;
                    self.emit_char('<');
                }
                Some('\0') => {
                    self.error(ErrorCode::UnexpectedNullCharacter);
                    self.state = St::ScriptDataDoubleEscaped;
                    self.emit_char('\u{FFFD}');
                }
                None => {
                    self.error(ErrorCode::EofInScriptHtmlCommentLikeText);
                    self.emit_eof();
                }
                Some(c) => {
                    self.state = St::ScriptDataDoubleEscaped;
                    self.emit_char(c);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#script-data-double-escaped-dash-dash-state
            St::ScriptDataDoubleEscapedDashDash => match consume!(self) {
                Some('-') => self.emit_char('-'),
                Some('<') => {
                    self.state = St::ScriptDataDoubleEscapedLessThanSign;
                    self.emit_char('<');
                }
                Some('>') => {
                    self.state = St::ScriptData;
                    self.emit_char('>');
                }
                Some('\0') => {
                    self.error(ErrorCode::UnexpectedNullCharacter);
                    self.state = St::ScriptDataDoubleEscaped;
                    self.emit_char('\u{FFFD}');
                }
                None => {
                    self.error(ErrorCode::EofInScriptHtmlCommentLikeText);
                    self.emit_eof();
                }
                Some(c) => {
                    self.state = St::ScriptDataDoubleEscaped;
                    self.emit_char(c);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#script-data-double-escaped-less-than-sign-state
            St::ScriptDataDoubleEscapedLessThanSign => match consume!(self) {
                Some('/') => {
                    self.tmp.clear();
                    self.state = St::ScriptDataDoubleEscapeEnd;
                    self.emit_char('/');
                }
                _ => self.reconsume(St::ScriptDataDoubleEscaped),
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#script-data-double-escape-end-state
            St::ScriptDataDoubleEscapeEnd => match consume!(self) {
                Some(c) if is_ws(c) || c == '/' || c == '>' => {
                    self.state = if self.tmp == "script" {
                        St::ScriptDataEscaped
                    } else {
                        St::ScriptDataDoubleEscaped
                    };
                    self.emit_char(c);
                }
                Some(c) if c.is_ascii_alphabetic() => {
                    self.tmp.push(c.to_ascii_lowercase());
                    self.emit_char(c);
                }
                _ => self.reconsume(St::ScriptDataDoubleEscaped),
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#before-attribute-name-state
            St::BeforeAttributeName => match consume!(self) {
                Some(c) if is_ws(c) => {}
                Some('/' | '>') | None => self.reconsume(St::AfterAttributeName),
                Some('=') => {
                    self.error(ErrorCode::UnexpectedEqualsSignBeforeAttributeName);
                    self.start_attribute();
                    self.attr_name.push('=');
                    self.state = St::AttributeName;
                }
                Some(_) => {
                    self.start_attribute();
                    self.reconsume(St::AttributeName);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#attribute-name-state
            St::AttributeName => match consume!(self) {
                Some(c) if is_ws(c) => {
                    self.check_duplicate_attribute();
                    self.reconsume(St::AfterAttributeName);
                }
                Some('/' | '>') | None => {
                    self.check_duplicate_attribute();
                    self.reconsume(St::AfterAttributeName);
                }
                Some('=') => {
                    self.check_duplicate_attribute();
                    self.state = St::BeforeAttributeValue;
                }
                Some('\0') => {
                    self.error(ErrorCode::UnexpectedNullCharacter);
                    self.attr_name.push('\u{FFFD}');
                }
                Some(c) => {
                    if matches!(c, '"' | '\'' | '<') {
                        self.error(ErrorCode::UnexpectedCharacterInAttributeName);
                    }
                    self.attr_name.push(c.to_ascii_lowercase());
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#after-attribute-name-state
            St::AfterAttributeName => match consume!(self) {
                Some(c) if is_ws(c) => {}
                Some('/') => self.state = St::SelfClosingStartTag,
                Some('=') => self.state = St::BeforeAttributeValue,
                Some('>') => {
                    self.state = St::Data;
                    self.emit_tag();
                }
                None => {
                    self.error(ErrorCode::EofInTag);
                    self.emit_eof();
                }
                Some(_) => {
                    self.start_attribute();
                    self.reconsume(St::AttributeName);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#before-attribute-value-state
            St::BeforeAttributeValue => match consume!(self) {
                Some(c) if is_ws(c) => {}
                Some('"') => self.state = St::AttributeValueDoubleQuoted,
                Some('\'') => self.state = St::AttributeValueSingleQuoted,
                Some('>') => {
                    self.error(ErrorCode::MissingAttributeValue);
                    self.state = St::Data;
                    self.emit_tag();
                }
                _ => self.reconsume(St::AttributeValueUnquoted),
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#attribute-value-(double-quoted)-state
            // https://html.spec.whatwg.org/multipage/parsing.html#attribute-value-(single-quoted)-state
            St::AttributeValueDoubleQuoted | St::AttributeValueSingleQuoted => {
                let quote = if self.state == St::AttributeValueDoubleQuoted {
                    '"'
                } else {
                    '\''
                };
                let n = scan_plain(&self.buf[self.pos..], |b| b == quote as u8 || b == b'&');
                if n > 0 {
                    self.attr_value.push_str(&self.buf[self.pos..self.pos + n]);
                    self.advance_run(n);
                    return Progress::Continue;
                }
                match consume!(self) {
                    Some(c) if c == quote => self.state = St::AfterAttributeValueQuoted,
                    Some('&') => self.begin_character_reference(self.state),
                    Some('\0') => {
                        self.error(ErrorCode::UnexpectedNullCharacter);
                        self.attr_value.push('\u{FFFD}');
                    }
                    None => {
                        self.error(ErrorCode::EofInTag);
                        self.emit_eof();
                    }
                    Some(c) => self.attr_value.push(c),
                }
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#attribute-value-(unquoted)-state
            St::AttributeValueUnquoted => match consume!(self) {
                Some(c) if is_ws(c) => self.state = St::BeforeAttributeName,
                Some('&') => self.begin_character_reference(St::AttributeValueUnquoted),
                Some('>') => {
                    self.state = St::Data;
                    self.emit_tag();
                }
                Some('\0') => {
                    self.error(ErrorCode::UnexpectedNullCharacter);
                    self.attr_value.push('\u{FFFD}');
                }
                None => {
                    self.error(ErrorCode::EofInTag);
                    self.emit_eof();
                }
                Some(c) => {
                    if matches!(c, '"' | '\'' | '<' | '=' | '`') {
                        self.error(ErrorCode::UnexpectedCharacterInUnquotedAttributeValue);
                    }
                    self.attr_value.push(c);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#after-attribute-value-(quoted)-state
            St::AfterAttributeValueQuoted => match consume!(self) {
                Some(c) if is_ws(c) => self.state = St::BeforeAttributeName,
                Some('/') => self.state = St::SelfClosingStartTag,
                Some('>') => {
                    self.state = St::Data;
                    self.emit_tag();
                }
                None => {
                    self.error(ErrorCode::EofInTag);
                    self.emit_eof();
                }
                Some(_) => {
                    self.error(ErrorCode::MissingWhitespaceBetweenAttributes);
                    self.reconsume(St::BeforeAttributeName);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#self-closing-start-tag-state
            St::SelfClosingStartTag => match consume!(self) {
                Some('>') => {
                    self.tag.self_closing = true;
                    self.state = St::Data;
                    self.emit_tag();
                }
                None => {
                    self.error(ErrorCode::EofInTag);
                    self.emit_eof();
                }
                Some(_) => {
                    self.error(ErrorCode::UnexpectedSolidusInTag);
                    self.reconsume(St::BeforeAttributeName);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#bogus-comment-state
            St::BogusComment => {
                let n = scan_plain(&self.buf[self.pos..], |b| b == b'>');
                if n > 0 {
                    self.comment.push_str(&self.buf[self.pos..self.pos + n]);
                    self.advance_run(n);
                    return Progress::Continue;
                }
                match consume!(self) {
                    Some('>') => {
                        self.state = St::Data;
                        self.emit_comment();
                    }
                    None => {
                        self.emit_comment();
                        self.emit_eof();
                    }
                    Some('\0') => {
                        self.error(ErrorCode::UnexpectedNullCharacter);
                        self.comment.push('\u{FFFD}');
                    }
                    Some(c) => self.comment.push(c),
                }
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#markup-declaration-open-state
            St::MarkupDeclarationOpen => {
                let rest = &self.buf[self.pos..];
                if look(rest, "--", false) == Look::Match {
                    self.advance(2);
                    self.comment.clear();
                    self.state = St::CommentStart;
                } else if look(rest, "DOCTYPE", true) == Look::Match {
                    self.advance(7);
                    self.state = St::Doctype;
                } else if look(rest, "[CDATA[", false) == Look::Match {
                    self.advance(7);
                    if self.foreign_content {
                        self.state = St::CdataSection;
                    } else {
                        self.error(ErrorCode::CdataInHtmlContent);
                        self.comment.clear();
                        self.comment.push_str("[CDATA[");
                        self.state = St::BogusComment;
                    }
                } else if self.need_more(&["--", "[CDATA["], false)
                    || self.need_more(&["DOCTYPE"], true)
                {
                    return Progress::Suspend;
                } else {
                    // The error is reported at the character after `<!`.
                    // Input stream errors for that character come first:
                    // conceptually they are found during preprocessing.
                    self.cur_pos = self.pos;
                    if self.pos >= self.checked_upto
                        && let Some(c) = self.buf[self.pos..].chars().next()
                    {
                        self.checked_upto = self.pos + c.len_utf8();
                        if let Some(code) = char_ref::input_stream_error(c) {
                            self.error(code);
                        }
                    }
                    self.error(ErrorCode::IncorrectlyOpenedComment);
                    self.comment.clear();
                    self.state = St::BogusComment;
                }
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#comment-start-state
            St::CommentStart => match consume!(self) {
                Some('-') => self.state = St::CommentStartDash,
                Some('>') => {
                    self.error(ErrorCode::AbruptClosingOfEmptyComment);
                    self.state = St::Data;
                    self.emit_comment();
                }
                _ => self.reconsume(St::Comment),
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#comment-start-dash-state
            St::CommentStartDash => match consume!(self) {
                Some('-') => self.state = St::CommentEnd,
                Some('>') => {
                    self.error(ErrorCode::AbruptClosingOfEmptyComment);
                    self.state = St::Data;
                    self.emit_comment();
                }
                None => {
                    self.error(ErrorCode::EofInComment);
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.push('-');
                    self.reconsume(St::Comment);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#comment-state
            St::Comment => {
                let n = scan_plain(&self.buf[self.pos..], |b| b == b'<' || b == b'-');
                if n > 0 {
                    self.comment.push_str(&self.buf[self.pos..self.pos + n]);
                    self.advance_run(n);
                    return Progress::Continue;
                }
                match consume!(self) {
                    Some('<') => {
                        self.comment.push('<');
                        self.state = St::CommentLessThanSign;
                    }
                    Some('-') => self.state = St::CommentEndDash,
                    Some('\0') => {
                        self.error(ErrorCode::UnexpectedNullCharacter);
                        self.comment.push('\u{FFFD}');
                    }
                    None => {
                        self.error(ErrorCode::EofInComment);
                        self.emit_comment();
                        self.emit_eof();
                    }
                    Some(c) => self.comment.push(c),
                }
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#comment-less-than-sign-state
            St::CommentLessThanSign => match consume!(self) {
                Some('!') => {
                    self.comment.push('!');
                    self.state = St::CommentLessThanSignBang;
                }
                Some('<') => self.comment.push('<'),
                _ => self.reconsume(St::Comment),
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#comment-less-than-sign-bang-state
            St::CommentLessThanSignBang => match consume!(self) {
                Some('-') => self.state = St::CommentLessThanSignBangDash,
                _ => self.reconsume(St::Comment),
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#comment-less-than-sign-bang-dash-state
            St::CommentLessThanSignBangDash => match consume!(self) {
                Some('-') => self.state = St::CommentLessThanSignBangDashDash,
                _ => self.reconsume(St::CommentEndDash),
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#comment-less-than-sign-bang-dash-dash-state
            St::CommentLessThanSignBangDashDash => match consume!(self) {
                Some('>') | None => self.reconsume(St::CommentEnd),
                Some(_) => {
                    self.error(ErrorCode::NestedComment);
                    self.reconsume(St::CommentEnd);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#comment-end-dash-state
            St::CommentEndDash => match consume!(self) {
                Some('-') => self.state = St::CommentEnd,
                None => {
                    self.error(ErrorCode::EofInComment);
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.push('-');
                    self.reconsume(St::Comment);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#comment-end-state
            St::CommentEnd => match consume!(self) {
                Some('>') => {
                    self.state = St::Data;
                    self.emit_comment();
                }
                Some('!') => self.state = St::CommentEndBang,
                Some('-') => self.comment.push('-'),
                None => {
                    self.error(ErrorCode::EofInComment);
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.push_str("--");
                    self.reconsume(St::Comment);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#comment-end-bang-state
            St::CommentEndBang => match consume!(self) {
                Some('-') => {
                    self.comment.push_str("--!");
                    self.state = St::CommentEndDash;
                }
                Some('>') => {
                    self.error(ErrorCode::IncorrectlyClosedComment);
                    self.state = St::Data;
                    self.emit_comment();
                }
                None => {
                    self.error(ErrorCode::EofInComment);
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.push_str("--!");
                    self.reconsume(St::Comment);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#doctype-state
            St::Doctype => match consume!(self) {
                Some(c) if is_ws(c) => self.state = St::BeforeDoctypeName,
                Some('>') => self.reconsume(St::BeforeDoctypeName),
                None => {
                    self.doctype = Doctype::default();
                    self.eof_in_doctype();
                }
                Some(_) => {
                    self.error(ErrorCode::MissingWhitespaceBeforeDoctypeName);
                    self.reconsume(St::BeforeDoctypeName);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#before-doctype-name-state
            St::BeforeDoctypeName => match consume!(self) {
                Some(c) if is_ws(c) => {}
                Some('\0') => {
                    self.error(ErrorCode::UnexpectedNullCharacter);
                    self.doctype = Doctype {
                        name: Some('\u{FFFD}'.into()),
                        ..Doctype::default()
                    };
                    self.state = St::DoctypeName;
                }
                Some('>') => {
                    self.error(ErrorCode::MissingDoctypeName);
                    self.doctype = Doctype {
                        force_quirks: true,
                        ..Doctype::default()
                    };
                    self.state = St::Data;
                    self.emit_doctype();
                }
                None => {
                    self.doctype = Doctype::default();
                    self.eof_in_doctype();
                }
                Some(c) => {
                    self.doctype = Doctype {
                        name: Some(c.to_ascii_lowercase().into()),
                        ..Doctype::default()
                    };
                    self.state = St::DoctypeName;
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#doctype-name-state
            St::DoctypeName => match consume!(self) {
                Some(c) if is_ws(c) => self.state = St::AfterDoctypeName,
                Some('>') => {
                    self.state = St::Data;
                    self.emit_doctype();
                }
                Some('\0') => {
                    self.error(ErrorCode::UnexpectedNullCharacter);
                    self.doctype
                        .name
                        .get_or_insert_with(String::new)
                        .push('\u{FFFD}');
                }
                None => self.eof_in_doctype(),
                Some(c) => self
                    .doctype
                    .name
                    .get_or_insert_with(String::new)
                    .push(c.to_ascii_lowercase()),
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#after-doctype-name-state
            St::AfterDoctypeName => {
                if self.need_more(&["PUBLIC", "SYSTEM"], true) {
                    return Progress::Suspend;
                }
                match consume!(self) {
                    Some(c) if is_ws(c) => {}
                    Some('>') => {
                        self.state = St::Data;
                        self.emit_doctype();
                    }
                    None => self.eof_in_doctype(),
                    Some(_) => {
                        let rest = &self.buf[self.cur_pos..];
                        if look(rest, "PUBLIC", true) == Look::Match {
                            self.pos = self.cur_pos;
                            self.advance(6);
                            self.state = St::AfterDoctypePublicKeyword;
                        } else if look(rest, "SYSTEM", true) == Look::Match {
                            self.pos = self.cur_pos;
                            self.advance(6);
                            self.state = St::AfterDoctypeSystemKeyword;
                        } else {
                            self.error(ErrorCode::InvalidCharacterSequenceAfterDoctypeName);
                            self.doctype.force_quirks = true;
                            self.reconsume(St::BogusDoctype);
                        }
                    }
                }
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#after-doctype-public-keyword-state
            St::AfterDoctypePublicKeyword => match consume!(self) {
                Some(c) if is_ws(c) => self.state = St::BeforeDoctypePublicIdentifier,
                Some(q @ ('"' | '\'')) => {
                    self.error(ErrorCode::MissingWhitespaceAfterDoctypePublicKeyword);
                    self.doctype.public_id = Some(String::new());
                    self.state = if q == '"' {
                        St::DoctypePublicIdentifierDoubleQuoted
                    } else {
                        St::DoctypePublicIdentifierSingleQuoted
                    };
                }
                Some('>') => {
                    self.error(ErrorCode::MissingDoctypePublicIdentifier);
                    self.doctype.force_quirks = true;
                    self.state = St::Data;
                    self.emit_doctype();
                }
                None => self.eof_in_doctype(),
                Some(_) => {
                    self.error(ErrorCode::MissingQuoteBeforeDoctypePublicIdentifier);
                    self.doctype.force_quirks = true;
                    self.reconsume(St::BogusDoctype);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#before-doctype-public-identifier-state
            St::BeforeDoctypePublicIdentifier => match consume!(self) {
                Some(c) if is_ws(c) => {}
                Some(q @ ('"' | '\'')) => {
                    self.doctype.public_id = Some(String::new());
                    self.state = if q == '"' {
                        St::DoctypePublicIdentifierDoubleQuoted
                    } else {
                        St::DoctypePublicIdentifierSingleQuoted
                    };
                }
                Some('>') => {
                    self.error(ErrorCode::MissingDoctypePublicIdentifier);
                    self.doctype.force_quirks = true;
                    self.state = St::Data;
                    self.emit_doctype();
                }
                None => self.eof_in_doctype(),
                Some(_) => {
                    self.error(ErrorCode::MissingQuoteBeforeDoctypePublicIdentifier);
                    self.doctype.force_quirks = true;
                    self.reconsume(St::BogusDoctype);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#doctype-public-identifier-(double-quoted)-state
            // https://html.spec.whatwg.org/multipage/parsing.html#doctype-public-identifier-(single-quoted)-state
            St::DoctypePublicIdentifierDoubleQuoted | St::DoctypePublicIdentifierSingleQuoted => {
                let quote = if self.state == St::DoctypePublicIdentifierDoubleQuoted {
                    '"'
                } else {
                    '\''
                };
                match consume!(self) {
                    Some(c) if c == quote => self.state = St::AfterDoctypePublicIdentifier,
                    Some('\0') => {
                        self.error(ErrorCode::UnexpectedNullCharacter);
                        self.public_id().push('\u{FFFD}');
                    }
                    Some('>') => {
                        self.error(ErrorCode::AbruptDoctypePublicIdentifier);
                        self.doctype.force_quirks = true;
                        self.state = St::Data;
                        self.emit_doctype();
                    }
                    None => self.eof_in_doctype(),
                    Some(c) => self.public_id().push(c),
                }
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#after-doctype-public-identifier-state
            St::AfterDoctypePublicIdentifier => match consume!(self) {
                Some(c) if is_ws(c) => self.state = St::BetweenDoctypePublicAndSystemIdentifiers,
                Some('>') => {
                    self.state = St::Data;
                    self.emit_doctype();
                }
                Some(q @ ('"' | '\'')) => {
                    self.error(
                        ErrorCode::MissingWhitespaceBetweenDoctypePublicAndSystemIdentifiers,
                    );
                    self.doctype.system_id = Some(String::new());
                    self.state = if q == '"' {
                        St::DoctypeSystemIdentifierDoubleQuoted
                    } else {
                        St::DoctypeSystemIdentifierSingleQuoted
                    };
                }
                None => self.eof_in_doctype(),
                Some(_) => {
                    self.error(ErrorCode::MissingQuoteBeforeDoctypeSystemIdentifier);
                    self.doctype.force_quirks = true;
                    self.reconsume(St::BogusDoctype);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#between-doctype-public-and-system-identifiers-state
            St::BetweenDoctypePublicAndSystemIdentifiers => match consume!(self) {
                Some(c) if is_ws(c) => {}
                Some('>') => {
                    self.state = St::Data;
                    self.emit_doctype();
                }
                Some(q @ ('"' | '\'')) => {
                    self.doctype.system_id = Some(String::new());
                    self.state = if q == '"' {
                        St::DoctypeSystemIdentifierDoubleQuoted
                    } else {
                        St::DoctypeSystemIdentifierSingleQuoted
                    };
                }
                None => self.eof_in_doctype(),
                Some(_) => {
                    self.error(ErrorCode::MissingQuoteBeforeDoctypeSystemIdentifier);
                    self.doctype.force_quirks = true;
                    self.reconsume(St::BogusDoctype);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#after-doctype-system-keyword-state
            St::AfterDoctypeSystemKeyword => match consume!(self) {
                Some(c) if is_ws(c) => self.state = St::BeforeDoctypeSystemIdentifier,
                Some(q @ ('"' | '\'')) => {
                    self.error(ErrorCode::MissingWhitespaceAfterDoctypeSystemKeyword);
                    self.doctype.system_id = Some(String::new());
                    self.state = if q == '"' {
                        St::DoctypeSystemIdentifierDoubleQuoted
                    } else {
                        St::DoctypeSystemIdentifierSingleQuoted
                    };
                }
                Some('>') => {
                    self.error(ErrorCode::MissingDoctypeSystemIdentifier);
                    self.doctype.force_quirks = true;
                    self.state = St::Data;
                    self.emit_doctype();
                }
                None => self.eof_in_doctype(),
                Some(_) => {
                    self.error(ErrorCode::MissingQuoteBeforeDoctypeSystemIdentifier);
                    self.doctype.force_quirks = true;
                    self.reconsume(St::BogusDoctype);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#before-doctype-system-identifier-state
            St::BeforeDoctypeSystemIdentifier => match consume!(self) {
                Some(c) if is_ws(c) => {}
                Some(q @ ('"' | '\'')) => {
                    self.doctype.system_id = Some(String::new());
                    self.state = if q == '"' {
                        St::DoctypeSystemIdentifierDoubleQuoted
                    } else {
                        St::DoctypeSystemIdentifierSingleQuoted
                    };
                }
                Some('>') => {
                    self.error(ErrorCode::MissingDoctypeSystemIdentifier);
                    self.doctype.force_quirks = true;
                    self.state = St::Data;
                    self.emit_doctype();
                }
                None => self.eof_in_doctype(),
                Some(_) => {
                    self.error(ErrorCode::MissingQuoteBeforeDoctypeSystemIdentifier);
                    self.doctype.force_quirks = true;
                    self.reconsume(St::BogusDoctype);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#doctype-system-identifier-(double-quoted)-state
            // https://html.spec.whatwg.org/multipage/parsing.html#doctype-system-identifier-(single-quoted)-state
            St::DoctypeSystemIdentifierDoubleQuoted | St::DoctypeSystemIdentifierSingleQuoted => {
                let quote = if self.state == St::DoctypeSystemIdentifierDoubleQuoted {
                    '"'
                } else {
                    '\''
                };
                match consume!(self) {
                    Some(c) if c == quote => self.state = St::AfterDoctypeSystemIdentifier,
                    Some('\0') => {
                        self.error(ErrorCode::UnexpectedNullCharacter);
                        self.system_id().push('\u{FFFD}');
                    }
                    Some('>') => {
                        self.error(ErrorCode::AbruptDoctypeSystemIdentifier);
                        self.doctype.force_quirks = true;
                        self.state = St::Data;
                        self.emit_doctype();
                    }
                    None => self.eof_in_doctype(),
                    Some(c) => self.system_id().push(c),
                }
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#after-doctype-system-identifier-state
            St::AfterDoctypeSystemIdentifier => match consume!(self) {
                Some(c) if is_ws(c) => {}
                Some('>') => {
                    self.state = St::Data;
                    self.emit_doctype();
                }
                None => self.eof_in_doctype(),
                Some(_) => {
                    // Does not set the force-quirks flag.
                    self.error(ErrorCode::UnexpectedCharacterAfterDoctypeSystemIdentifier);
                    self.reconsume(St::BogusDoctype);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#bogus-doctype-state
            St::BogusDoctype => match consume!(self) {
                Some('>') => {
                    self.state = St::Data;
                    self.emit_doctype();
                }
                Some('\0') => self.error(ErrorCode::UnexpectedNullCharacter),
                None => {
                    self.emit_doctype();
                    self.emit_eof();
                }
                Some(_) => {}
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#cdata-section-state
            St::CdataSection => {
                let n = scan_plain(&self.buf[self.pos..], |b| b == b']');
                if n > 0 {
                    self.pending_text
                        .push_str(&self.buf[self.pos..self.pos + n]);
                    self.advance_run(n);
                    return Progress::Continue;
                }
                match consume!(self) {
                    Some(']') => self.state = St::CdataSectionBracket,
                    None => {
                        self.error(ErrorCode::EofInCdata);
                        self.emit_eof();
                    }
                    // NULL is handled by tree construction in foreign content.
                    Some(c) => self.emit_char(c),
                }
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#cdata-section-bracket-state
            St::CdataSectionBracket => match consume!(self) {
                Some(']') => self.state = St::CdataSectionEnd,
                _ => {
                    self.emit_char(']');
                    self.reconsume(St::CdataSection);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#cdata-section-end-state
            St::CdataSectionEnd => match consume!(self) {
                Some(']') => self.emit_char(']'),
                Some('>') => self.state = St::Data,
                _ => {
                    self.pending_text.push_str("]]");
                    self.reconsume(St::CdataSection);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#processing-instruction-open-state
            St::ProcessingInstructionOpen => match consume!(self) {
                Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                    self.reconsume(St::ProcessingInstructionTarget);
                }
                None => {
                    self.error(ErrorCode::EofInProcessingInstruction);
                    self.emit_eof();
                }
                Some(_) => {
                    self.error(ErrorCode::InvalidFirstCharacterOfProcessingInstructionTarget);
                    self.temporary_buffer_to_comment();
                    self.reconsume(St::BogusComment);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#processing-instruction-target-state
            St::ProcessingInstructionTarget => match consume!(self) {
                Some(c) if is_ws(c) || c == '?' || c == '>' => {
                    if self.tmp.eq_ignore_ascii_case("xml")
                        || self.tmp.eq_ignore_ascii_case("xml-stylesheet")
                    {
                        self.error(ErrorCode::DisallowedProcessingInstructionTarget);
                        self.temporary_buffer_to_comment();
                        self.reconsume(St::BogusComment);
                    } else {
                        self.pi_target.clear();
                        self.pi_target.push_str(&self.tmp);
                        self.pi_data.clear();
                        self.reconsume(St::AfterProcessingInstructionTarget);
                    }
                }
                Some(c) if c.is_ascii_alphanumeric() || c == '-' || c == '_' => self.tmp.push(c),
                None => {
                    self.error(ErrorCode::EofInProcessingInstruction);
                    self.emit_eof();
                }
                Some(_) => {
                    self.error(ErrorCode::InvalidProcessingInstructionTarget);
                    self.temporary_buffer_to_comment();
                    self.reconsume(St::BogusComment);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#after-processing-instruction-target-state
            St::AfterProcessingInstructionTarget => match consume!(self) {
                Some(c) if is_ws(c) => {}
                _ => self.reconsume(St::ProcessingInstructionData),
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#processing-instruction-data-state
            St::ProcessingInstructionData => match consume!(self) {
                Some('?') => self.state = St::ProcessingInstructionQuestionable,
                Some('>') => {
                    self.state = St::Data;
                    self.emit_processing_instruction();
                }
                None => {
                    self.error(ErrorCode::EofInProcessingInstruction);
                    self.emit_eof();
                }
                Some(c) => self.pi_data.push(c),
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#processing-instruction-questionable-state
            St::ProcessingInstructionQuestionable => match consume!(self) {
                Some('>') => {
                    self.state = St::Data;
                    self.emit_processing_instruction();
                }
                None => {
                    self.error(ErrorCode::EofInProcessingInstruction);
                    self.emit_eof();
                }
                Some(_) => {
                    self.pi_data.push('?');
                    self.reconsume(St::ProcessingInstructionData);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#character-reference-state
            St::CharacterReference => match consume!(self) {
                Some(c) if c.is_ascii_alphanumeric() => {
                    self.reconsume(St::NamedCharacterReference);
                }
                Some('#') => {
                    self.tmp.push('#');
                    self.state = St::NumericCharacterReference;
                }
                _ => {
                    self.flush_character_reference();
                    self.reconsume(self.return_state);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#named-character-reference-state
            St::NamedCharacterReference => return self.named_character_reference(),
            // https://html.spec.whatwg.org/multipage/parsing.html#ambiguous-ampersand-state
            St::AmbiguousAmpersand => match consume!(self) {
                Some(c) if c.is_ascii_alphanumeric() => {
                    if self.in_attribute() {
                        self.attr_value.push(c);
                    } else {
                        self.emit_char(c);
                    }
                }
                Some(';') => {
                    self.error(ErrorCode::UnknownNamedCharacterReference);
                    self.reconsume(self.return_state);
                }
                _ => self.reconsume(self.return_state),
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#numeric-character-reference-state
            St::NumericCharacterReference => {
                self.char_ref_code = 0;
                match consume!(self) {
                    Some(c @ ('x' | 'X')) => {
                        self.tmp.push(c);
                        self.state = St::HexadecimalCharacterReferenceStart;
                    }
                    Some(c) if c.is_ascii_digit() => {
                        self.reconsume(St::DecimalCharacterReference);
                    }
                    _ => {
                        self.error(ErrorCode::AbsenceOfDigitsInNumericCharacterReference);
                        self.flush_character_reference();
                        self.reconsume(self.return_state);
                    }
                }
            }
            // https://html.spec.whatwg.org/multipage/parsing.html#hexadecimal-character-reference-start-state
            St::HexadecimalCharacterReferenceStart => match consume!(self) {
                Some(c) if c.is_ascii_hexdigit() => {
                    self.reconsume(St::HexadecimalCharacterReference);
                }
                _ => {
                    self.error(ErrorCode::AbsenceOfDigitsInNumericCharacterReference);
                    self.flush_character_reference();
                    self.reconsume(self.return_state);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#hexadecimal-character-reference-state
            St::HexadecimalCharacterReference => match consume!(self) {
                Some(c) if c.is_ascii_hexdigit() => {
                    let digit = c.to_digit(16).unwrap_or(0);
                    self.char_ref_code = (self.char_ref_code * 16 + digit).min(0x11_0000);
                }
                Some(';') => self.state = St::NumericCharacterReferenceEnd,
                _ => {
                    self.error(ErrorCode::MissingSemicolonAfterCharacterReference);
                    self.reconsume(St::NumericCharacterReferenceEnd);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#decimal-character-reference-state
            St::DecimalCharacterReference => match consume!(self) {
                Some(c) if c.is_ascii_digit() => {
                    let digit = c.to_digit(10).unwrap_or(0);
                    self.char_ref_code = (self.char_ref_code * 10 + digit).min(0x11_0000);
                }
                Some(';') => self.state = St::NumericCharacterReferenceEnd,
                _ => {
                    self.error(ErrorCode::MissingSemicolonAfterCharacterReference);
                    self.reconsume(St::NumericCharacterReferenceEnd);
                }
            },
            // https://html.spec.whatwg.org/multipage/parsing.html#numeric-character-reference-end-state
            St::NumericCharacterReferenceEnd => self.numeric_character_reference_end(),
        }
        Progress::Continue
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#named-character-reference-state>
    fn named_character_reference(&mut self) -> Progress {
        let m = char_ref::match_named(&self.buf[self.pos..]);
        if m.incomplete && !self.closed {
            return Progress::Suspend;
        }
        let Some((len, replacement)) = m.best else {
            self.flush_character_reference();
            self.state = St::AmbiguousAmpersand;
            return Progress::Continue;
        };
        let ends_with_semicolon = self.buf.as_bytes()[self.pos + len - 1] == b';';
        let historical = self.in_attribute() && !ends_with_semicolon;
        let next = self.buf[self.pos + len..].chars().next();
        if historical && next.is_none() && !self.closed {
            // The decision depends on the character after the match.
            return Progress::Suspend;
        }
        self.tmp.push_str(&self.buf[self.pos..self.pos + len]);
        self.advance(len);
        if historical && next.is_some_and(|c| c == '=' || c.is_ascii_alphanumeric()) {
            self.flush_character_reference();
        } else {
            if !ends_with_semicolon {
                // Reported just after the reference, like other
                // character reference errors.
                self.error_at(ErrorCode::MissingSemicolonAfterCharacterReference, self.pos);
            }
            self.tmp.clear();
            self.tmp.push_str(replacement);
            self.flush_character_reference();
        }
        self.state = self.return_state;
        Progress::Continue
    }

    /// <https://html.spec.whatwg.org/multipage/parsing.html#numeric-character-reference-end-state>
    fn numeric_character_reference_end(&mut self) {
        // Errors are reported just after the reference.
        let mut code = self.char_ref_code;
        if code == 0 {
            self.error_at(ErrorCode::NullCharacterReference, self.pos);
            code = 0xFFFD;
        } else if code > 0x10_FFFF {
            self.error_at(ErrorCode::CharacterReferenceOutsideUnicodeRange, self.pos);
            code = 0xFFFD;
        } else if (0xD800..=0xDFFF).contains(&code) {
            self.error_at(ErrorCode::SurrogateCharacterReference, self.pos);
            code = 0xFFFD;
        } else if char_ref::is_noncharacter(code) {
            self.error_at(ErrorCode::NoncharacterCharacterReference, self.pos);
        } else if code == 0x0D
            || (char_ref::is_control(code) && !char_ref::is_ascii_whitespace(code))
        {
            self.error_at(ErrorCode::ControlCharacterReference, self.pos);
            if let Some(c) = char_ref::c1_replacement(code) {
                code = u32::from(c);
            }
        }
        self.tmp.clear();
        self.tmp.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
        self.flush_character_reference();
        self.state = self.return_state;
    }
}
