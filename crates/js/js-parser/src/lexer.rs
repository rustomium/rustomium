//! The tokenizer ([§12](https://tc39.es/ecma262/#sec-ecmascript-language-lexical-grammar)).
//!
//! The lexer is pull-based and driven by the parser, which resolves the
//! goal-symbol ambiguities: by default `/` is a punctuator and `}` a brace;
//! the parser calls [`Lexer::rescan_regex`] or
//! [`Lexer::rescan_template_continuation`] where the grammar expects a
//! `RegularExpressionLiteral` or a `TemplateMiddle`/`TemplateTail`.
//! Tokens are `Copy` and never allocate; identifier and string values are
//! interned into the lexer's [`Interner`] (cache hits do not allocate).

use oxide_js_regexp::unicode::{is_identifier_part, is_identifier_start};

use crate::ParseError;
use crate::atom::{Atom, Interner};
use crate::span::Span;

/// Token kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(missing_docs)]
pub(crate) enum T {
    Eof,
    Ident,
    PrivateName,
    String,
    Number,
    BigInt,
    RegExp,
    /// `` `…` `` without substitutions.
    Template,
    TemplateHead,
    TemplateMiddle,
    TemplateTail,
    // Punctuators.
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Dot,
    Ellipsis,
    Semi,
    Comma,
    Lt,
    Gt,
    LtEq,
    GtEq,
    EqEq,
    NotEq,
    EqEqEq,
    NotEqEq,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    StarStar,
    PlusPlus,
    MinusMinus,
    Shl,
    Shr,
    UShr,
    Amp,
    Pipe,
    Caret,
    Bang,
    Tilde,
    AmpAmp,
    PipePipe,
    QQ,
    Question,
    QDot,
    Colon,
    Eq,
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,
    PercentEq,
    StarStarEq,
    ShlEq,
    ShrEq,
    UShrEq,
    AmpEq,
    PipeEq,
    CaretEq,
    AmpAmpEq,
    PipePipeEq,
    QQEq,
    Arrow,
    // Reserved words, in the same order as the first atoms in `atom.rs`.
    Break,
    Case,
    Catch,
    Class,
    Const,
    Continue,
    Debugger,
    Default,
    Delete,
    Do,
    Else,
    Enum,
    Export,
    Extends,
    False,
    Finally,
    For,
    Function,
    If,
    Import,
    In,
    Instanceof,
    New,
    Null,
    Return,
    Super,
    Switch,
    This,
    Throw,
    True,
    Try,
    Typeof,
    Var,
    Void,
    While,
    With,
}

const KEYWORDS: [T; 36] = [
    T::Break,
    T::Case,
    T::Catch,
    T::Class,
    T::Const,
    T::Continue,
    T::Debugger,
    T::Default,
    T::Delete,
    T::Do,
    T::Else,
    T::Enum,
    T::Export,
    T::Extends,
    T::False,
    T::Finally,
    T::For,
    T::Function,
    T::If,
    T::Import,
    T::In,
    T::Instanceof,
    T::New,
    T::Null,
    T::Return,
    T::Super,
    T::Switch,
    T::This,
    T::Throw,
    T::True,
    T::Try,
    T::Typeof,
    T::Var,
    T::Void,
    T::While,
    T::With,
];

impl T {
    /// Whether this is a reserved word token.
    pub(crate) fn is_keyword(self) -> bool {
        (self as u8) >= (T::Break as u8)
    }

    /// Whether the token can be an `IdentifierName` (property names etc.).
    pub(crate) fn is_identifier_name(self) -> bool {
        self == T::Ident || self.is_keyword()
    }
}

/// Token flag: legacy octal literal / escape or `\8` `\9` (strict-mode errors).
pub(crate) const FLAG_OCTAL: u8 = 1;
/// Token flag: template part with an invalid escape (cooked value undefined).
pub(crate) const FLAG_BAD_ESCAPE: u8 = 2;
/// Token flag: numeric literal is a `NonOctalDecimalIntegerLiteral` or
/// legacy octal (used for error messages).
pub(crate) const FLAG_LEGACY_NUMBER: u8 = 4;

/// A token.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Token {
    pub(crate) kind: T,
    pub(crate) start: u32,
    pub(crate) end: u32,
    /// A line terminator precedes the token.
    pub(crate) nl_before: bool,
    /// An identifier containing Unicode escapes.
    pub(crate) escaped: bool,
    pub(crate) flags: u8,
    /// Identifier / private name / string / template cooked / BigInt digits / regexp body.
    pub(crate) atom: Atom,
    /// Template raw / regexp flags.
    pub(crate) atom2: Atom,
    /// Numeric value.
    pub(crate) num: f64,
    /// Regexp: end of the body (offset of the closing `/`).
    pub(crate) aux: u32,
}

impl Token {
    pub(crate) fn span(&self) -> Span {
        Span::new(self.start, self.end)
    }

    fn new(kind: T, start: usize, end: usize, nl_before: bool) -> Token {
        Token {
            kind,
            start: start as u32,
            end: end as u32,
            nl_before,
            escaped: false,
            flags: 0,
            atom: Atom::EMPTY,
            atom2: Atom::EMPTY,
            num: 0.0,
            aux: 0,
        }
    }
}

/// An entry of the lexer's atom cache: up to 16 bytes of text (zero
/// padded), their length and their atom.
#[derive(Clone, Copy)]
struct AtomCacheEntry {
    lo: u64,
    hi: u64,
    len: u8,
    atom: Atom,
}

impl Default for AtomCacheEntry {
    fn default() -> Self {
        AtomCacheEntry {
            lo: 0,
            hi: 0,
            len: 0,
            atom: Atom::EMPTY,
        }
    }
}

pub(crate) struct Lexer<'s> {
    src: &'s str,
    b: &'s [u8],
    pub(crate) pos: usize,
    /// Module goal: no HTML-like comments.
    pub(crate) module: bool,
    pub(crate) atoms: Interner,
    buf: Vec<u16>,
    nbuf: String,
    /// Direct-mapped cache of the atoms of short ASCII identifiers and
    /// string literals, by content (see [`AtomCacheEntry`]). Minified code
    /// repeats the same short names constantly; a hit costs a hash of at
    /// most two words and one comparison instead of widening the text to
    /// UTF-16 and probing the interner.
    ascii_cache: Box<[AtomCacheEntry]>,
    /// Whether a token has been produced (an HTML close comment `-->` is
    /// also allowed before the first token).
    seen_token: bool,
}

impl std::fmt::Debug for Lexer<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lexer").field("pos", &self.pos).finish()
    }
}

fn err<T>(msg: impl Into<String>, start: usize, end: usize) -> Result<T, Box<ParseError>> {
    Err(Box::new(ParseError::new(
        msg,
        Span::new(start as u32, end as u32),
    )))
}

fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// `WhiteSpace` ([§12.2](https://tc39.es/ecma262/#sec-white-space)) for non-ASCII characters.
fn is_unicode_space(c: char) -> bool {
    matches!(
        c,
        '\u{A0}' | '\u{FEFF}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}'
    )
}

fn push_cp(buf: &mut Vec<u16>, cp: u32) {
    if cp > 0xFFFF {
        let v = cp - 0x10000;
        buf.push(0xD800 + (v >> 10) as u16);
        buf.push(0xDC00 + (v & 0x3FF) as u16);
    } else {
        buf.push(cp as u16);
    }
}

/// Converts digits of a power-of-two radix to the nearest `f64`.
fn pow2_radix_to_f64(digits: &[u8], bits_per_digit: u32) -> f64 {
    let mut mant: u64 = 0;
    let mut nbits: u32 = 0; // significant bits seen
    let mut extra: i32 = 0; // bits dropped below `mant`
    let mut sticky = false;
    for &d in digits {
        let v = (d as char).to_digit(1 << bits_per_digit).unwrap_or(0) as u64;
        for i in (0..bits_per_digit).rev() {
            let bit = (v >> i) & 1;
            if nbits == 0 && bit == 0 {
                continue;
            }
            if nbits < 64 {
                mant = (mant << 1) | bit;
                nbits += 1;
            } else {
                extra += 1;
                sticky |= bit == 1;
            }
        }
    }
    if sticky {
        mant |= 1;
    }
    let base = mant as f64;
    if extra == 0 {
        base
    } else {
        base * 2f64.powi(extra)
    }
}

impl<'s> Lexer<'s> {
    pub(crate) fn new(src: &'s str, module: bool) -> Self {
        let mut lx = Lexer {
            src,
            b: src.as_bytes(),
            pos: 0,
            module,
            atoms: Interner::new(),
            buf: Vec::with_capacity(64),
            nbuf: String::with_capacity(32),
            // About one slot per 64 bytes of source (the initial entries
            // are valid: the empty string's atom).
            ascii_cache: vec![
                AtomCacheEntry::default();
                (src.len() / 64).clamp(64, 4096).next_power_of_two()
            ]
            .into_boxed_slice(),
            seen_token: false,
        };
        // Hashbang comment (§12.5).
        if src.starts_with("#!") {
            lx.skip_line();
        }
        lx
    }

    pub(crate) fn source(&self) -> &'s str {
        self.src
    }

    /// The atom of the ASCII source text `start..end` (see `ascii_cache`).
    #[inline]
    fn intern_source_ascii(&mut self, start: usize, end: usize) -> Atom {
        const K: u64 = 0x51_7c_c1_b7_27_22_0a_95;
        let bytes = &self.b[start..end];
        if bytes.len() > 16 {
            return self.atoms.intern_ascii(bytes, &mut self.buf);
        }
        let mut key = [0u8; 16];
        key[..bytes.len()].copy_from_slice(bytes);
        let (lo, hi) = key.split_at(8);
        let lo = u64::from_le_bytes(lo.try_into().unwrap_or_default());
        let hi = u64::from_le_bytes(hi.try_into().unwrap_or_default());
        let h = ((lo ^ (bytes.len() as u64).rotate_right(8))
            .wrapping_mul(K)
            .rotate_left(5)
            ^ hi)
            .wrapping_mul(K);
        let slot = ((h >> 40) as usize) & (self.ascii_cache.len() - 1);
        let e = &self.ascii_cache[slot];
        if e.lo == lo && e.hi == hi && usize::from(e.len) == bytes.len() {
            return e.atom;
        }
        let atom = self.atoms.intern_ascii(bytes, &mut self.buf);
        self.ascii_cache[slot] = AtomCacheEntry {
            lo,
            hi,
            len: bytes.len() as u8,
            atom,
        };
        atom
    }

    fn peek_char(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn byte(&self, k: usize) -> u8 {
        self.b.get(self.pos + k).copied().unwrap_or(0)
    }

    fn skip_line(&mut self) {
        while self.pos < self.b.len() {
            let c = self.b[self.pos];
            if c == b'\n' || c == b'\r' {
                return;
            }
            if c >= 0x80 {
                let ch = self.peek_char().unwrap_or('\0');
                if is_line_terminator(ch) {
                    return;
                }
                self.pos += ch.len_utf8();
            } else {
                self.pos += 1;
            }
        }
    }

    /// Skips whitespace and comments; returns whether a line terminator was crossed.
    fn skip_trivia(&mut self) -> Result<bool, Box<ParseError>> {
        let mut nl = false;
        while self.pos < self.b.len() {
            match self.b[self.pos] {
                b' ' | b'\t' | 0x0B | 0x0C => self.pos += 1,
                b'\n' | b'\r' => {
                    nl = true;
                    self.pos += 1;
                }
                b'/' => match self.byte(1) {
                    b'/' => self.skip_line(),
                    b'*' => {
                        let start = self.pos;
                        self.pos += 2;
                        loop {
                            if self.pos >= self.b.len() {
                                return err("unterminated comment", start, self.pos);
                            }
                            let c = self.b[self.pos];
                            if c == b'*' && self.byte(1) == b'/' {
                                self.pos += 2;
                                break;
                            }
                            if c == b'\n' || c == b'\r' {
                                nl = true;
                                self.pos += 1;
                            } else if c >= 0x80 {
                                let ch = self.peek_char().unwrap_or('\0');
                                nl |= is_line_terminator(ch);
                                self.pos += ch.len_utf8();
                            } else {
                                self.pos += 1;
                            }
                        }
                    }
                    _ => return Ok(nl),
                },
                // Annex B.1.1 HTML-like comments (scripts only).
                b'<' if !self.module && self.src[self.pos..].starts_with("<!--") => {
                    self.skip_line()
                }
                b'-' if !self.module
                    && (nl || !self.seen_token)
                    && self.src[self.pos..].starts_with("-->") =>
                {
                    self.skip_line()
                }
                c if c >= 0x80 => {
                    let ch = self.peek_char().unwrap_or('\0');
                    if is_line_terminator(ch) {
                        nl = true;
                    } else if !is_unicode_space(ch) {
                        return Ok(nl);
                    }
                    self.pos += ch.len_utf8();
                }
                _ => return Ok(nl),
            }
        }
        Ok(nl)
    }

    /// Scans the next token with `/` as a punctuator.
    pub(crate) fn next_token(&mut self) -> Result<Token, Box<ParseError>> {
        let nl = self.skip_trivia()?;
        self.seen_token = true;
        let start = self.pos;
        if start >= self.b.len() {
            return Ok(Token::new(T::Eof, start, start, nl));
        }
        let c = self.b[start];
        let kind = match c {
            b'a'..=b'z' | b'A'..=b'Z' | b'$' | b'_' | b'\\' => return self.identifier(start, nl),
            b'0'..=b'9' => return self.number(start, nl),
            b'"' | b'\'' => return self.string(start, nl, c),
            b'`' => {
                self.pos += 1;
                return self.template_part(start, nl, true);
            }
            b'#' => {
                self.pos += 1;
                let mut tok = self.identifier(self.pos, nl)?;
                if tok.kind != T::Ident && !tok.kind.is_keyword() {
                    return err("invalid private name", start, self.pos);
                }
                tok.kind = T::PrivateName;
                tok.start = start as u32;
                return Ok(tok);
            }
            b'.' => {
                if self.byte(1).is_ascii_digit() {
                    return self.number(start, nl);
                }
                if self.byte(1) == b'.' && self.byte(2) == b'.' {
                    self.pos += 3;
                    return Ok(Token::new(T::Ellipsis, start, self.pos, nl));
                }
                self.pos += 1;
                T::Dot
            }
            b'{' => self.punct(1, T::LBrace),
            b'}' => self.punct(1, T::RBrace),
            b'(' => self.punct(1, T::LParen),
            b')' => self.punct(1, T::RParen),
            b'[' => self.punct(1, T::LBracket),
            b']' => self.punct(1, T::RBracket),
            b';' => self.punct(1, T::Semi),
            b',' => self.punct(1, T::Comma),
            b':' => self.punct(1, T::Colon),
            b'~' => self.punct(1, T::Tilde),
            b'?' => match self.byte(1) {
                b'?' if self.byte(2) == b'=' => self.punct(3, T::QQEq),
                b'?' => self.punct(2, T::QQ),
                // `?.` [lookahead ∉ DecimalDigit]
                b'.' if !self.byte(2).is_ascii_digit() => self.punct(2, T::QDot),
                _ => self.punct(1, T::Question),
            },
            b'<' => match (self.byte(1), self.byte(2)) {
                (b'<', b'=') => self.punct(3, T::ShlEq),
                (b'<', _) => self.punct(2, T::Shl),
                (b'=', _) => self.punct(2, T::LtEq),
                _ => self.punct(1, T::Lt),
            },
            b'>' => match (self.byte(1), self.byte(2), self.byte(3)) {
                (b'>', b'>', b'=') => self.punct(4, T::UShrEq),
                (b'>', b'>', _) => self.punct(3, T::UShr),
                (b'>', b'=', _) => self.punct(3, T::ShrEq),
                (b'>', _, _) => self.punct(2, T::Shr),
                (b'=', _, _) => self.punct(2, T::GtEq),
                _ => self.punct(1, T::Gt),
            },
            b'=' => match (self.byte(1), self.byte(2)) {
                (b'=', b'=') => self.punct(3, T::EqEqEq),
                (b'=', _) => self.punct(2, T::EqEq),
                (b'>', _) => self.punct(2, T::Arrow),
                _ => self.punct(1, T::Eq),
            },
            b'!' => match (self.byte(1), self.byte(2)) {
                (b'=', b'=') => self.punct(3, T::NotEqEq),
                (b'=', _) => self.punct(2, T::NotEq),
                _ => self.punct(1, T::Bang),
            },
            b'+' => match self.byte(1) {
                b'+' => self.punct(2, T::PlusPlus),
                b'=' => self.punct(2, T::PlusEq),
                _ => self.punct(1, T::Plus),
            },
            b'-' => match self.byte(1) {
                b'-' => self.punct(2, T::MinusMinus),
                b'=' => self.punct(2, T::MinusEq),
                _ => self.punct(1, T::Minus),
            },
            b'*' => match (self.byte(1), self.byte(2)) {
                (b'*', b'=') => self.punct(3, T::StarStarEq),
                (b'*', _) => self.punct(2, T::StarStar),
                (b'=', _) => self.punct(2, T::StarEq),
                _ => self.punct(1, T::Star),
            },
            b'/' => match self.byte(1) {
                b'=' => self.punct(2, T::SlashEq),
                _ => self.punct(1, T::Slash),
            },
            b'%' => match self.byte(1) {
                b'=' => self.punct(2, T::PercentEq),
                _ => self.punct(1, T::Percent),
            },
            b'&' => match (self.byte(1), self.byte(2)) {
                (b'&', b'=') => self.punct(3, T::AmpAmpEq),
                (b'&', _) => self.punct(2, T::AmpAmp),
                (b'=', _) => self.punct(2, T::AmpEq),
                _ => self.punct(1, T::Amp),
            },
            b'|' => match (self.byte(1), self.byte(2)) {
                (b'|', b'=') => self.punct(3, T::PipePipeEq),
                (b'|', _) => self.punct(2, T::PipePipe),
                (b'=', _) => self.punct(2, T::PipeEq),
                _ => self.punct(1, T::Pipe),
            },
            b'^' => match self.byte(1) {
                b'=' => self.punct(2, T::CaretEq),
                _ => self.punct(1, T::Caret),
            },
            c if c >= 0x80 => {
                let ch = self.peek_char().unwrap_or('\0');
                if is_identifier_start(ch) {
                    return self.identifier(start, nl);
                }
                return err(
                    format!("unexpected character '{ch}'"),
                    start,
                    start + ch.len_utf8(),
                );
            }
            _ => {
                return err(
                    format!("unexpected character '{}'", c as char),
                    start,
                    start + 1,
                );
            }
        };
        Ok(Token::new(kind, start, self.pos, nl))
    }

    fn punct(&mut self, len: usize, kind: T) -> T {
        self.pos += len;
        kind
    }

    /// `\u` escape inside an identifier (after the backslash); returns the code point.
    fn identifier_escape(&mut self) -> Result<u32, Box<ParseError>> {
        let start = self.pos - 1;
        if self.byte(0) != b'u' {
            return err("invalid escape in identifier", start, self.pos);
        }
        self.pos += 1;
        match self.unicode_escape_body() {
            Some(cp) => Ok(cp),
            None => err("invalid Unicode escape sequence", start, self.pos),
        }
    }

    /// Parses `XXXX` or `{X…}` after `\u`. Returns `None` if malformed
    /// (position is then unspecified).
    fn unicode_escape_body(&mut self) -> Option<u32> {
        if self.byte(0) == b'{' {
            self.pos += 1;
            let mut v: u32 = 0;
            let mut n = 0;
            while let Some(d) = (self.byte(0) as char).to_digit(16) {
                v = v.saturating_mul(16).saturating_add(d);
                n += 1;
                self.pos += 1;
            }
            if n == 0 || v > 0x10FFFF || self.byte(0) != b'}' {
                return None;
            }
            self.pos += 1;
            return Some(v);
        }
        let mut v = 0;
        for k in 0..4 {
            v = v * 16 + (self.byte(k) as char).to_digit(16)?;
        }
        self.pos += 4;
        Some(v)
    }

    fn identifier(&mut self, start: usize, nl: bool) -> Result<Token, Box<ParseError>> {
        self.pos = start;
        // Fast path: ASCII without escapes.
        while self.pos < self.b.len() {
            let c = self.b[self.pos];
            if c.is_ascii_alphanumeric() || c == b'$' || c == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        let next = self.byte(0);
        if next != b'\\' && next < 0x80 && self.pos > start {
            let atom = self.intern_source_ascii(start, self.pos);
            let kind = if atom.is_reserved_word() {
                KEYWORDS[atom.index() as usize]
            } else {
                T::Ident
            };
            let mut t = Token::new(kind, start, self.pos, nl);
            t.atom = atom;
            return Ok(t);
        }
        // Slow path.
        let mut buf = std::mem::take(&mut self.buf);
        buf.clear();
        buf.extend(self.b[start..self.pos].iter().map(|&b| u16::from(b)));
        let mut escaped = false;
        loop {
            if self.pos >= self.b.len() {
                break;
            }
            let c = self.b[self.pos];
            let first = buf.is_empty();
            if c == b'\\' {
                let esc_start = self.pos;
                self.pos += 1;
                let cp = match self.identifier_escape() {
                    Ok(cp) => cp,
                    Err(e) => {
                        self.buf = buf;
                        return Err(e);
                    }
                };
                let ok = char::from_u32(cp).is_some_and(|ch| {
                    if first {
                        is_identifier_start(ch)
                    } else {
                        is_identifier_part(ch)
                    }
                });
                if !ok {
                    self.buf = buf;
                    return err("invalid identifier escape", esc_start, self.pos);
                }
                escaped = true;
                push_cp(&mut buf, cp);
            } else if c < 0x80 {
                if c.is_ascii_alphabetic()
                    || c == b'$'
                    || c == b'_'
                    || (!first && c.is_ascii_digit())
                {
                    buf.push(u16::from(c));
                    self.pos += 1;
                } else {
                    break;
                }
            } else {
                let ch = self.peek_char().unwrap_or('\0');
                let ok = if first {
                    is_identifier_start(ch)
                } else {
                    is_identifier_part(ch)
                };
                if !ok {
                    break;
                }
                push_cp(&mut buf, ch as u32);
                self.pos += ch.len_utf8();
            }
        }
        if buf.is_empty() {
            self.buf = buf;
            return err("unexpected character", start, start + 1);
        }
        let atom = self.atoms.intern_utf16(&buf);
        self.buf = buf;
        let kind = if !escaped && atom.is_reserved_word() {
            KEYWORDS[atom.index() as usize]
        } else {
            T::Ident
        };
        let mut t = Token::new(kind, start, self.pos, nl);
        t.atom = atom;
        t.escaped = escaped;
        Ok(t)
    }

    /// Scans digits of `radix` with numeric separators into `self.nbuf`.
    /// Returns false if no digit was found.
    fn digits(&mut self, radix: u32, allow_sep: bool) -> Result<bool, Box<ParseError>> {
        let mut last_sep = false;
        let mut any = false;
        while self.pos < self.b.len() {
            let c = self.b[self.pos];
            if c == b'_' && allow_sep {
                if !any || last_sep {
                    return err("invalid numeric separator", self.pos, self.pos + 1);
                }
                last_sep = true;
                self.pos += 1;
                continue;
            }
            if (c as char).is_digit(radix) {
                self.nbuf.push(c as char);
                any = true;
                last_sep = false;
                self.pos += 1;
            } else {
                break;
            }
        }
        if last_sep {
            return err("numeric separator at end of digits", self.pos - 1, self.pos);
        }
        Ok(any)
    }

    fn number(&mut self, start: usize, nl: bool) -> Result<Token, Box<ParseError>> {
        self.pos = start;
        self.nbuf.clear();
        let mut tok = Token::new(T::Number, start, start, nl);
        let c0 = self.b[start];
        let c1 = self.byte(1);
        let radix = match (c0, c1 | 0x20) {
            (b'0', b'x') => 16,
            (b'0', b'o') => 8,
            (b'0', b'b') => 2,
            _ => 10,
        };
        if radix != 10 {
            self.pos += 2;
            if !self.digits(radix, true)? {
                return err("missing digits after numeric prefix", start, self.pos);
            }
            if self.byte(0) == b'n' {
                self.pos += 1;
                tok.kind = T::BigInt;
                let prefix = match radix {
                    16 => "0x",
                    8 => "0o",
                    _ => "0b",
                };
                let s = format!("{prefix}{}", self.nbuf.to_ascii_lowercase());
                tok.atom = self.atoms.intern(&s);
            } else {
                let bits = match radix {
                    16 => 4,
                    8 => 3,
                    _ => 1,
                };
                tok.num = pow2_radix_to_f64(self.nbuf.as_bytes(), bits);
            }
        } else if c0 == b'0' && c1.is_ascii_digit() {
            // LegacyOctalIntegerLiteral or NonOctalDecimalIntegerLiteral (§B.1.1 / §12.9.3).
            self.pos += 1;
            self.digits(10, false)?;
            tok.flags |= FLAG_OCTAL | FLAG_LEGACY_NUMBER;
            if self.byte(0) == b'_' {
                return err(
                    "numeric separators are not allowed here",
                    self.pos,
                    self.pos + 1,
                );
            }
            if self.nbuf.bytes().all(|d| d < b'8') {
                tok.num = pow2_radix_to_f64(self.nbuf.as_bytes(), 3);
            } else {
                // Decimal, may have a fraction / exponent.
                self.nbuf.insert(0, '0');
                self.decimal_tail()?;
                tok.num = self.nbuf.parse().unwrap_or(f64::NAN);
            }
            if self.byte(0) == b'n' {
                return err(
                    "BigInt literals cannot be legacy octal",
                    start,
                    self.pos + 1,
                );
            }
        } else {
            if c0 == b'.' {
                self.nbuf.push('0');
            } else if c0 == b'0' && c1 == b'_' {
                return err(
                    "numeric separators are not allowed after a leading 0",
                    start + 1,
                    start + 2,
                );
            } else {
                self.digits(10, true)?;
                if c0 == b'0' && self.byte(0) == b'_' {
                    return err(
                        "numeric separators are not allowed after a leading 0",
                        self.pos,
                        self.pos + 1,
                    );
                }
            }
            let int_end = self.pos;
            let int_len = self.nbuf.len();
            self.decimal_tail()?;
            if self.byte(0) == b'n' {
                if self.pos != int_end || c0 == b'.' {
                    return err("invalid BigInt literal", start, self.pos + 1);
                }
                self.pos += 1;
                tok.kind = T::BigInt;
                let s = self.nbuf[..int_len].to_owned();
                tok.atom = self.atoms.intern(&s);
            } else {
                tok.num = self.nbuf.parse().unwrap_or(f64::NAN);
            }
        }
        // §12.9.3: the source character immediately following a
        // NumericLiteral must not be an IdentifierStart or DecimalDigit.
        let next = self.peek_char();
        if let Some(ch) = next
            && (ch.is_ascii_digit() || ch == '\\' || is_identifier_start(ch))
        {
            return err(
                "identifier starts immediately after numeric literal",
                start,
                self.pos + 1,
            );
        }
        tok.end = self.pos as u32;
        Ok(tok)
    }

    /// Optional `.digits` and exponent of a decimal literal.
    fn decimal_tail(&mut self) -> Result<(), Box<ParseError>> {
        if self.byte(0) == b'.' {
            self.pos += 1;
            self.nbuf.push('.');
            if self.byte(0) == b'_' {
                return err("invalid numeric separator", self.pos, self.pos + 1);
            }
            self.digits(10, true)?;
        }
        if self.byte(0) | 0x20 == b'e' {
            let save = self.pos;
            self.pos += 1;
            self.nbuf.push('e');
            if matches!(self.byte(0), b'+' | b'-') {
                self.nbuf.push(self.byte(0) as char);
                self.pos += 1;
            }
            if self.byte(0) == b'_' || !self.digits(10, true)? {
                return err("missing exponent digits", save, self.pos);
            }
        }
        Ok(())
    }

    /// Decodes an escape after `\` in a string or template into `buf`.
    /// In templates, malformed escapes set `FLAG_BAD_ESCAPE` instead of
    /// failing (their cooked value is undefined).
    fn escape(
        &mut self,
        buf: &mut Vec<u16>,
        flags: &mut u8,
        template: bool,
    ) -> Result<(), Box<ParseError>> {
        let esc_start = self.pos - 1;
        let c = self.byte(0);
        match c {
            b'\n' => self.pos += 1,
            b'\r' => {
                self.pos += 1;
                if self.byte(0) == b'\n' {
                    self.pos += 1;
                }
            }
            b'b' => self.esc_char(buf, 0x08),
            b't' => self.esc_char(buf, 0x09),
            b'n' => self.esc_char(buf, 0x0A),
            b'v' => self.esc_char(buf, 0x0B),
            b'f' => self.esc_char(buf, 0x0C),
            b'r' => self.esc_char(buf, 0x0D),
            b'0' if !self.byte(1).is_ascii_digit() => self.esc_char(buf, 0),
            b'0'..=b'7' => {
                if template {
                    *flags |= FLAG_BAD_ESCAPE;
                    self.pos += 1;
                    return Ok(());
                }
                *flags |= FLAG_OCTAL;
                // LegacyOctalEscapeSequence (§B.1.2).
                let d1 = u16::from(c - b'0');
                self.pos += 1;
                let mut v = d1;
                if (b'0'..=b'7').contains(&self.byte(0)) {
                    v = v * 8 + u16::from(self.byte(0) - b'0');
                    self.pos += 1;
                    if d1 <= 3 && (b'0'..=b'7').contains(&self.byte(0)) {
                        v = v * 8 + u16::from(self.byte(0) - b'0');
                        self.pos += 1;
                    }
                }
                buf.push(v);
            }
            b'8' | b'9' => {
                if template {
                    *flags |= FLAG_BAD_ESCAPE;
                    self.pos += 1;
                    return Ok(());
                }
                *flags |= FLAG_OCTAL;
                self.esc_char(buf, u16::from(c));
            }
            b'x' => {
                let h = (self.byte(1) as char).to_digit(16);
                let l = (self.byte(2) as char).to_digit(16);
                match (h, l) {
                    (Some(h), Some(l)) => {
                        self.pos += 3;
                        buf.push((h * 16 + l) as u16);
                    }
                    _ if template => {
                        *flags |= FLAG_BAD_ESCAPE;
                        self.pos += 1;
                    }
                    _ => {
                        return err(
                            "invalid hexadecimal escape sequence",
                            esc_start,
                            self.pos + 1,
                        );
                    }
                }
            }
            b'u' => {
                self.pos += 1;
                let save = self.pos;
                match self.unicode_escape_body() {
                    Some(cp) => push_cp(buf, cp),
                    None if template => {
                        *flags |= FLAG_BAD_ESCAPE;
                        self.pos = save;
                    }
                    None => return err("invalid Unicode escape sequence", esc_start, self.pos),
                }
            }
            _ => {
                if self.pos >= self.b.len() {
                    return err("unterminated string literal", esc_start, self.pos);
                }
                let ch = self.peek_char().unwrap_or('\0');
                self.pos += ch.len_utf8();
                // LineContinuation with U+2028 / U+2029 produces nothing.
                if ch != '\u{2028}' && ch != '\u{2029}' {
                    push_cp(buf, ch as u32);
                }
            }
        }
        Ok(())
    }

    fn esc_char(&mut self, buf: &mut Vec<u16>, v: u16) {
        self.pos += 1;
        buf.push(v);
    }

    fn string(&mut self, start: usize, nl: bool, quote: u8) -> Result<Token, Box<ParseError>> {
        // Fast path: ASCII without escapes or line terminators.
        let body = start + 1;
        let mut end = body;
        while let Some(&c) = self.b.get(end) {
            if c == quote || c == b'\\' || c == b'\n' || c == b'\r' || c >= 0x80 {
                break;
            }
            end += 1;
        }
        if self.b.get(end) == Some(&quote) {
            let atom = self.intern_source_ascii(body, end);
            self.pos = end + 1;
            let mut t = Token::new(T::String, start, self.pos, nl);
            t.atom = atom;
            return Ok(t);
        }
        self.pos = start + 1;
        let mut buf = std::mem::take(&mut self.buf);
        buf.clear();
        let mut flags = 0;
        let result = loop {
            if self.pos >= self.b.len() {
                break err("unterminated string literal", start, self.pos);
            }
            let c = self.b[self.pos];
            if c == quote {
                self.pos += 1;
                break Ok(());
            }
            match c {
                b'\\' => {
                    self.pos += 1;
                    if let Err(e) = self.escape(&mut buf, &mut flags, false) {
                        break Err(e);
                    }
                }
                b'\n' | b'\r' => break err("unterminated string literal", start, self.pos),
                c if c < 0x80 => {
                    buf.push(u16::from(c));
                    self.pos += 1;
                }
                _ => {
                    let ch = self.peek_char().unwrap_or('\0');
                    push_cp(&mut buf, ch as u32);
                    self.pos += ch.len_utf8();
                }
            }
        };
        let atom = self.atoms.intern_utf16(&buf);
        self.buf = buf;
        result?;
        let mut t = Token::new(T::String, start, self.pos, nl);
        t.atom = atom;
        t.flags = flags;
        Ok(t)
    }

    /// Scans a template part starting after `` ` `` or `}`.
    fn template_part(
        &mut self,
        start: usize,
        nl: bool,
        head: bool,
    ) -> Result<Token, Box<ParseError>> {
        let content_start = self.pos;
        let mut buf = std::mem::take(&mut self.buf);
        buf.clear();
        let mut flags = 0;
        let (kind, content_end) = loop {
            if self.pos >= self.b.len() {
                self.buf = buf;
                return err("unterminated template literal", start, self.pos);
            }
            let c = self.b[self.pos];
            match c {
                b'`' => {
                    let end = self.pos;
                    self.pos += 1;
                    break (if head { T::Template } else { T::TemplateTail }, end);
                }
                b'$' if self.byte(1) == b'{' => {
                    let end = self.pos;
                    self.pos += 2;
                    break (
                        if head {
                            T::TemplateHead
                        } else {
                            T::TemplateMiddle
                        },
                        end,
                    );
                }
                b'\\' => {
                    self.pos += 1;
                    if let Err(e) = self.escape(&mut buf, &mut flags, true) {
                        self.buf = buf;
                        return Err(e);
                    }
                }
                b'\r' => {
                    // TRV/TV normalize CR and CRLF to LF.
                    self.pos += 1;
                    if self.byte(0) == b'\n' {
                        self.pos += 1;
                    }
                    buf.push(0x0A);
                }
                c if c < 0x80 => {
                    buf.push(u16::from(c));
                    self.pos += 1;
                }
                _ => {
                    let ch = self.peek_char().unwrap_or('\0');
                    push_cp(&mut buf, ch as u32);
                    self.pos += ch.len_utf8();
                }
            }
        };
        let cooked = self.atoms.intern_utf16(&buf);
        // Raw value: source text with CRLF / CR normalized to LF.
        buf.clear();
        let raw_src = &self.src[content_start..content_end];
        let mut chars = raw_src.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\r' {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                buf.push(0x0A);
            } else {
                push_cp(&mut buf, ch as u32);
            }
        }
        let raw = self.atoms.intern_utf16(&buf);
        self.buf = buf;
        let mut t = Token::new(kind, start, self.pos, nl);
        t.atom = cooked;
        t.atom2 = raw;
        t.flags = flags;
        Ok(t)
    }

    /// Rescans a template continuation; `rbrace` is the offset of the `}`
    /// closing a substitution.
    pub(crate) fn rescan_template_continuation(
        &mut self,
        rbrace: u32,
        nl: bool,
    ) -> Result<Token, Box<ParseError>> {
        self.pos = rbrace as usize + 1;
        self.template_part(rbrace as usize, nl, false)
    }

    /// Rescans a regular expression literal starting at the `/` at `start`
    /// ([§12.9.5](https://tc39.es/ecma262/#sec-literals-regular-expression-literals)).
    pub(crate) fn rescan_regex(&mut self, start: u32, nl: bool) -> Result<Token, Box<ParseError>> {
        let start = start as usize;
        self.pos = start + 1;
        let mut in_class = false;
        loop {
            if self.pos >= self.b.len() {
                return err("unterminated regular expression literal", start, self.pos);
            }
            let c = self.b[self.pos];
            match c {
                b'\n' | b'\r' => {
                    return err("unterminated regular expression literal", start, self.pos);
                }
                b'\\' => {
                    self.pos += 1;
                    let ch = self.peek_char();
                    match ch {
                        None => {
                            return err("unterminated regular expression literal", start, self.pos);
                        }
                        Some(ch) if is_line_terminator(ch) => {
                            return err("unterminated regular expression literal", start, self.pos);
                        }
                        Some(ch) => self.pos += ch.len_utf8(),
                    }
                }
                b'[' => {
                    in_class = true;
                    self.pos += 1;
                }
                b']' => {
                    in_class = false;
                    self.pos += 1;
                }
                b'/' if !in_class => break,
                c if c < 0x80 => self.pos += 1,
                _ => {
                    let ch = self.peek_char().unwrap_or('\0');
                    if is_line_terminator(ch) {
                        return err("unterminated regular expression literal", start, self.pos);
                    }
                    self.pos += ch.len_utf8();
                }
            }
        }
        let body_end = self.pos;
        self.pos += 1;
        let flags_start = self.pos;
        while let Some(ch) = self.peek_char() {
            if ch == '\\' {
                return err(
                    "invalid regular expression flags",
                    flags_start,
                    self.pos + 1,
                );
            }
            if !is_identifier_part(ch) {
                break;
            }
            self.pos += ch.len_utf8();
        }
        let body = &self.src[start + 1..body_end];
        let flags = &self.src[flags_start..self.pos];
        let mut t = Token::new(T::RegExp, start, self.pos, nl);
        t.atom = self.atoms.intern(body);
        t.atom2 = self.atoms.intern(flags);
        t.aux = body_end as u32;
        Ok(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(src: &str) -> Vec<T> {
        let mut lx = Lexer::new(src, false);
        let mut out = Vec::new();
        loop {
            let t = lx.next_token().expect("lexes");
            if t.kind == T::Eof {
                return out;
            }
            out.push(t.kind);
        }
    }

    fn num(src: &str) -> f64 {
        Lexer::new(src, false).next_token().unwrap().num
    }

    #[test]
    fn punctuators() {
        assert_eq!(
            kinds("a?.b ?.5:1"),
            [
                T::Ident,
                T::QDot,
                T::Ident,
                T::Question,
                T::Number,
                T::Colon,
                T::Number
            ]
        );
        assert_eq!(
            kinds(">>>= **= ??= =>"),
            [T::UShrEq, T::StarStarEq, T::QQEq, T::Arrow]
        );
    }

    #[test]
    fn numbers() {
        assert_eq!(num("0x1F"), 31.0);
        assert_eq!(num("1_000.5e1"), 10005.0);
        assert_eq!(num("017"), 15.0);
        assert_eq!(num("019"), 19.0);
        assert_eq!(num(".5"), 0.5);
        assert_eq!(num("0x20000000000001"), 9007199254740992.0);
        assert_eq!(num("0x20000000000003"), 9007199254740996.0);
        assert_eq!(num("0xFFFFFFFFFFFFFFFFF"), 295147905179352825856.0);
        assert!(Lexer::new("1__0", false).next_token().is_err());
        assert!(Lexer::new("1_", false).next_token().is_err());
        assert!(Lexer::new("0_1", false).next_token().is_err());
        assert!(Lexer::new("3in", false).next_token().is_err());
        assert!(Lexer::new("1.5n", false).next_token().is_err());
        assert!(Lexer::new("01n", false).next_token().is_err());
        let t = Lexer::new("0XFFn", false).next_token().unwrap();
        assert_eq!(t.kind, T::BigInt);
    }

    #[test]
    fn comments_and_newlines() {
        let mut lx = Lexer::new("#!/usr/bin/env node\na /*\n*/ b <!-- c\n--> d\ne", false);
        let a = lx.next_token().unwrap();
        assert!(a.nl_before);
        let b = lx.next_token().unwrap();
        assert!(b.nl_before);
        let e = lx.next_token().unwrap();
        assert_eq!(
            lx.source()[e.start as usize..e.end as usize].to_owned(),
            "e"
        );
    }

    #[test]
    fn strings_and_templates() {
        let mut lx = Lexer::new(r#"'\x41\u{1F600}\101' `a${"#, false);
        let s = lx.next_token().unwrap();
        assert_eq!(lx.atoms.to_string_lossy(s.atom), "A\u{1F600}A");
        assert_eq!(s.flags & FLAG_OCTAL, FLAG_OCTAL);
        let t = lx.next_token().unwrap();
        assert_eq!(t.kind, T::TemplateHead);
        let mut lx = Lexer::new("`\\unicode`", false);
        let t = lx.next_token().unwrap();
        assert_eq!(t.flags & FLAG_BAD_ESCAPE, FLAG_BAD_ESCAPE);
    }

    #[test]
    fn atom_cache_agrees_with_the_interner() {
        // Many distinct names (cache slot collisions), names longer than
        // the cached 16 bytes, strings equal to identifiers, escapes.
        let mut src = String::new();
        for i in 0..3000 {
            src.push_str(&format!("a{i} 'a{i}' "));
        }
        src.push_str(
            "abcdefghijklmnopq 'abcdefghijklmnopq' abcdefghijklmnop \"x\\u0041\" 'xA' '' \"\" ",
        );
        let mut lx = Lexer::new(&src, false);
        let mut toks = Vec::new();
        loop {
            let t = lx.next_token().unwrap();
            if t.kind == T::Eof {
                break;
            }
            toks.push(t);
        }
        for t in &toks {
            let text = match t.kind {
                T::Ident => src[t.start as usize..t.end as usize].to_owned(),
                T::String => {
                    let raw = &src[t.start as usize + 1..t.end as usize - 1];
                    raw.replace("\\u0041", "A")
                }
                k => panic!("unexpected token {k:?}"),
            };
            assert_eq!(lx.atoms.to_string_lossy(t.atom), text);
        }
        // Equal contents, equal atoms.
        for pair in toks.chunks(2).take(3000) {
            assert_eq!(pair[0].atom, pair[1].atom);
        }
        let n = toks.len();
        assert_eq!(toks[n - 7].atom, toks[n - 6].atom);
        assert_ne!(toks[n - 7].atom, toks[n - 5].atom);
        assert_eq!(toks[n - 4].atom, toks[n - 3].atom);
        assert_eq!(toks[n - 2].atom, Atom::EMPTY);
        assert_eq!(toks[n - 1].atom, Atom::EMPTY);
    }

    #[test]
    fn identifiers() {
        let mut lx = Lexer::new("\\u0061bc a\\u{62} \\u0069f ℘", false);
        let t = lx.next_token().unwrap();
        assert!(t.escaped);
        assert_eq!(lx.atoms.to_string_lossy(t.atom), "abc");
        lx.next_token().unwrap();
        let kw = lx.next_token().unwrap();
        assert_eq!((kw.kind, kw.atom), (T::Ident, Atom::IF));
        assert_eq!(lx.next_token().unwrap().kind, T::Ident);
    }
}
