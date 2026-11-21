//! Input preprocessing and tokenization.
//!
//! <https://www.w3.org/TR/css-syntax-3/#tokenization>

use std::borrow::Cow;

/// A position in the (preprocessed) source text.
///
/// `line` and `column` are 1-based; `column` counts UTF-8 bytes from the
/// start of the line (cheap to compute on very long minified lines).
/// Positions refer to the text after [preprocessing](preprocess), which only
/// differs from the original when it contained CR, FF or NUL characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PartialOrd, Ord)]
pub struct SourceLocation {
    /// Byte offset.
    pub offset: u32,
    /// Line number, starting at 1.
    pub line: u32,
    /// Byte column within the line, starting at 1.
    pub column: u32,
}

/// The value of a `<number-token>`, `<percentage-token>` or `<dimension-token>`.
#[derive(Debug, Clone, PartialEq)]
pub struct Numeric {
    /// The numeric value.
    pub value: f64,
    /// `true` for the "integer" type flag, `false` for "number".
    pub is_integer: bool,
    /// Whether the source started with an explicit `+` or `-`.
    pub has_sign: bool,
    /// The source representation (e.g. `+.5e2`), for faithful serialization.
    pub repr: Box<str>,
}

impl Numeric {
    /// The value as `f32`.
    pub fn f32(&self) -> f32 {
        self.value as f32
    }

    /// The value as an integer, if the type flag is "integer" and it fits.
    pub fn int(&self) -> Option<i32> {
        if self.is_integer {
            Some(self.value.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32)
        } else {
            None
        }
    }
}

/// A CSS token.
///
/// <https://www.w3.org/TR/css-syntax-3/#tokenizer-definitions>
#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    /// `<ident-token>`
    Ident(Box<str>),
    /// `<function-token>` (only produced by the tokenizer; the parser turns
    /// it into a [`Function`](crate::Function) component value).
    Function(Box<str>),
    /// `<at-keyword-token>`
    AtKeyword(Box<str>),
    /// `<hash-token>`; `is_id` is the "id" type flag.
    Hash {
        /// The value.
        value: Box<str>,
        /// Type flag "id" (the value would be a valid identifier).
        is_id: bool,
    },
    /// `<string-token>`
    String(Box<str>),
    /// `<bad-string-token>`
    BadString,
    /// `<url-token>`
    Url(Box<str>),
    /// `<bad-url-token>`
    BadUrl,
    /// `<delim-token>`
    Delim(char),
    /// `<number-token>`
    Number(Numeric),
    /// `<percentage-token>`
    Percentage(Numeric),
    /// `<dimension-token>`
    Dimension(Numeric, Box<str>),
    /// A legacy `<unicode-range-token>`, only produced when
    /// [`TokenizerOptions::unicode_range_tokens`] is set (CSS Syntax 3 now
    /// parses `<urange>` from ordinary tokens, see [`parse_urange`](crate::parse_urange)).
    UnicodeRange {
        /// First code point.
        start: u32,
        /// Last code point.
        end: u32,
    },
    /// `<whitespace-token>`
    Whitespace,
    /// `<CDO-token>` (`<!--`)
    Cdo,
    /// `<CDC-token>` (`-->`)
    Cdc,
    /// `<colon-token>`
    Colon,
    /// `<semicolon-token>`
    Semicolon,
    /// `<comma-token>`
    Comma,
    /// `<[-token>`
    OpenSquare,
    /// `<]-token>`
    CloseSquare,
    /// `<(-token>`
    OpenParen,
    /// `<)-token>`
    CloseParen,
    /// `<{-token>`
    OpenCurly,
    /// `<}-token>`
    CloseCurly,
}

impl Token {
    /// Whether this is a `<whitespace-token>`.
    pub fn is_whitespace(&self) -> bool {
        matches!(self, Token::Whitespace)
    }
}

/// Kinds of parse errors. Parsing never fails as a whole; errors are
/// recorded and parsing recovers as the specification describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    /// A comment was not closed before the end of input.
    EofInComment,
    /// A string was not closed before the end of input.
    EofInString,
    /// A `url(` was not closed before the end of input.
    EofInUrl,
    /// A newline inside a string (produces a `<bad-string-token>`).
    NewlineInString,
    /// Invalid characters inside an unquoted `url(` (produces `<bad-url-token>`).
    BadUrl,
    /// A `\` not followed by a valid escape.
    InvalidEscape,
    /// A block or function was not closed before the end of input.
    EofInBlock,
    /// An invalid rule (e.g. a qualified rule without a block).
    InvalidRule,
    /// An invalid declaration.
    InvalidDeclaration,
    /// Nothing to parse (e.g. "parse a rule" on empty input).
    Empty,
    /// Input left over where a single construct was expected.
    ExtraInput,
    /// An unmatched `}`, `)` or `]`.
    UnmatchedClose,
}

/// A recorded parse error with its position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseError {
    /// What went wrong.
    pub kind: ErrorKind,
    /// Where.
    pub location: SourceLocation,
}

/// Tokenizer options.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenizerOptions {
    /// Produce legacy [`Token::UnicodeRange`] tokens for `U+…` (as CSS 2.1
    /// and older Syntax drafts did). Off by default: current CSS Syntax
    /// parses `<urange>` from ordinary tokens.
    pub unicode_range_tokens: bool,
}

/// Preprocesses the input stream: CR LF, CR and FF become LF, and NUL
/// becomes U+FFFD. (Surrogates cannot occur in a Rust `str`.)
///
/// <https://www.w3.org/TR/css-syntax-3/#input-preprocessing>
pub fn preprocess(input: &str) -> Cow<'_, str> {
    if !input.bytes().any(|b| matches!(b, b'\r' | b'\x0C' | b'\0')) {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\x0C' => out.push('\n'),
            '\0' => out.push('\u{FFFD}'),
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// Splits preprocessed text into tokens.
///
/// <https://www.w3.org/TR/css-syntax-3/#consume-token>
#[derive(Debug)]
pub struct Tokenizer<'a> {
    input: &'a str,
    pos: usize,
    options: TokenizerOptions,
    line_starts: Vec<u32>,
    errors: Vec<ParseError>,
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || !c.is_ascii()
}

fn is_ident_char(c: char) -> bool {
    is_ident_start(c) || c.is_ascii_digit() || c == '-'
}

fn is_non_printable(c: char) -> bool {
    matches!(c, '\0'..='\x08' | '\x0B' | '\x0E'..='\x1F' | '\x7F')
}

fn is_ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n')
}

/// Whether the two code points are a valid escape.
/// <https://www.w3.org/TR/css-syntax-3/#starts-with-a-valid-escape>
fn valid_escape(a: Option<char>, b: Option<char>) -> bool {
    a == Some('\\') && b != Some('\n')
}

/// <https://www.w3.org/TR/css-syntax-3/#would-start-an-identifier>
fn starts_ident(a: Option<char>, b: Option<char>, c: Option<char>) -> bool {
    match a {
        Some('-') => matches!(b, Some(b) if is_ident_start(b) || b == '-') || valid_escape(b, c),
        Some('\\') => valid_escape(a, b),
        Some(a) => is_ident_start(a),
        None => false,
    }
}

/// <https://www.w3.org/TR/css-syntax-3/#starts-with-a-number>
fn starts_number(a: Option<char>, b: Option<char>, c: Option<char>) -> bool {
    match a {
        Some('+' | '-') => {
            matches!(b, Some(d) if d.is_ascii_digit())
                || (b == Some('.') && matches!(c, Some(d) if d.is_ascii_digit()))
        }
        Some('.') => matches!(b, Some(d) if d.is_ascii_digit()),
        Some(d) => d.is_ascii_digit(),
        None => false,
    }
}

impl<'a> Tokenizer<'a> {
    /// A tokenizer over already [preprocessed](preprocess) text.
    pub fn new(input: &'a str) -> Self {
        Self::with_options(input, TokenizerOptions::default())
    }

    /// A tokenizer with options.
    pub fn with_options(input: &'a str, options: TokenizerOptions) -> Self {
        let mut line_starts = vec![0];
        for (i, b) in input.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(i as u32 + 1);
            }
        }
        Tokenizer {
            input,
            pos: 0,
            options,
            line_starts,
            errors: Vec::new(),
        }
    }

    /// The location of byte offset `offset`.
    pub fn location_of(&self, offset: usize) -> SourceLocation {
        let offset = offset.min(self.input.len()) as u32;
        let line = self.line_starts.partition_point(|&s| s <= offset);
        let start = self.line_starts[line.saturating_sub(1)];
        SourceLocation {
            offset,
            line: line as u32,
            column: offset - start + 1,
        }
    }

    /// The current byte offset.
    pub fn position(&self) -> usize {
        self.pos
    }

    /// The source text.
    pub fn input(&self) -> &'a str {
        self.input
    }

    /// Errors recorded so far.
    pub fn take_errors(&mut self) -> Vec<ParseError> {
        std::mem::take(&mut self.errors)
    }

    fn error(&mut self, kind: ErrorKind, offset: usize) {
        let location = self.location_of(offset);
        self.errors.push(ParseError { kind, location });
    }

    fn peek_n(&self, n: usize) -> Option<char> {
        let rest = &self.input[self.pos..];
        // ASCII fast path.
        let bytes = rest.as_bytes();
        if bytes.len() > n && bytes[..=n].is_ascii() {
            return Some(bytes[n] as char);
        }
        rest.chars().nth(n)
    }

    fn peek(&self) -> Option<char> {
        self.peek_n(0)
    }

    fn peek3(&self) -> (Option<char>, Option<char>, Option<char>) {
        let mut it = self.input[self.pos..].chars();
        (it.next(), it.next(), it.next())
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.input[self.pos..].chars().next()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    /// Returns the next token and its start offset, or `None` at the end.
    pub fn next_token(&mut self) -> Option<(Token, usize)> {
        self.consume_comments();
        let start = self.pos;
        let c = self.bump()?;
        let tok = match c {
            c if is_ws(c) => {
                while self.peek().is_some_and(is_ws) {
                    self.pos += 1;
                }
                Token::Whitespace
            }
            '"' | '\'' => self.consume_string(c, start),
            '#' => {
                let (a, b, c2) = self.peek3();
                if a.is_some_and(is_ident_char) || valid_escape(a, b) {
                    let is_id = starts_ident(a, b, c2);
                    let value = self.consume_ident_sequence();
                    Token::Hash {
                        value: value.into(),
                        is_id,
                    }
                } else {
                    Token::Delim('#')
                }
            }
            '(' => Token::OpenParen,
            ')' => Token::CloseParen,
            '[' => Token::OpenSquare,
            ']' => Token::CloseSquare,
            '{' => Token::OpenCurly,
            '}' => Token::CloseCurly,
            ',' => Token::Comma,
            ':' => Token::Colon,
            ';' => Token::Semicolon,
            '+' | '.' => {
                let (a, b, _) = self.peek3();
                if starts_number(Some(c), a, b) {
                    self.pos = start;
                    self.consume_numeric()
                } else {
                    Token::Delim(c)
                }
            }
            '-' => {
                let (a, b, _) = self.peek3();
                if starts_number(Some('-'), a, b) {
                    self.pos = start;
                    self.consume_numeric()
                } else if a == Some('-') && b == Some('>') {
                    self.pos += 2;
                    Token::Cdc
                } else if starts_ident(Some('-'), a, b) {
                    self.pos = start;
                    self.consume_ident_like()
                } else {
                    Token::Delim('-')
                }
            }
            '<' => {
                if self.input[self.pos..].starts_with("!--") {
                    self.pos += 3;
                    Token::Cdo
                } else {
                    Token::Delim('<')
                }
            }
            '@' => {
                let (a, b, c2) = self.peek3();
                if starts_ident(a, b, c2) {
                    Token::AtKeyword(self.consume_ident_sequence().into())
                } else {
                    Token::Delim('@')
                }
            }
            '\\' => {
                if valid_escape(Some('\\'), self.peek()) {
                    self.pos = start;
                    self.consume_ident_like()
                } else {
                    self.error(ErrorKind::InvalidEscape, start);
                    Token::Delim('\\')
                }
            }
            'u' | 'U'
                if self.options.unicode_range_tokens
                    && self.peek() == Some('+')
                    && matches!(self.peek_n(1), Some(c) if c.is_ascii_hexdigit() || c == '?') =>
            {
                self.pos += 1;
                self.consume_unicode_range()
            }
            c if c.is_ascii_digit() => {
                self.pos = start;
                self.consume_numeric()
            }
            c if is_ident_start(c) => {
                self.pos = start;
                self.consume_ident_like()
            }
            c => Token::Delim(c),
        };
        Some((tok, start))
    }

    fn consume_comments(&mut self) {
        while self.input[self.pos..].starts_with("/*") {
            let start = self.pos;
            match self.input[self.pos + 2..].find("*/") {
                Some(i) => self.pos += 2 + i + 2,
                None => {
                    self.error(ErrorKind::EofInComment, start);
                    self.pos = self.input.len();
                }
            }
        }
    }

    /// <https://www.w3.org/TR/css-syntax-3/#consume-escaped-code-point>
    fn consume_escape(&mut self) -> char {
        match self.bump() {
            None => {
                self.error(ErrorKind::InvalidEscape, self.pos);
                '\u{FFFD}'
            }
            Some(c) if c.is_ascii_hexdigit() => {
                let mut v = c.to_digit(16).unwrap_or(0);
                let mut n = 1;
                while n < 6 {
                    match self.peek() {
                        Some(h) if h.is_ascii_hexdigit() => {
                            v = v * 16 + h.to_digit(16).unwrap_or(0);
                            self.pos += 1;
                            n += 1;
                        }
                        _ => break,
                    }
                }
                if self.peek().is_some_and(is_ws) {
                    self.pos += 1;
                }
                if v == 0 || (0xD800..=0xDFFF).contains(&v) || v > 0x10FFFF {
                    '\u{FFFD}'
                } else {
                    char::from_u32(v).unwrap_or('\u{FFFD}')
                }
            }
            Some(c) => c,
        }
    }

    /// <https://www.w3.org/TR/css-syntax-3/#consume-name>
    fn consume_ident_sequence(&mut self) -> String {
        let mut out = String::new();
        loop {
            // Fast path over plain ident bytes.
            let rest = &self.input.as_bytes()[self.pos..];
            let n = rest
                .iter()
                .take_while(|&&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                .count();
            if n > 0 {
                out.push_str(&self.input[self.pos..self.pos + n]);
                self.pos += n;
            }
            match self.peek() {
                Some(c) if is_ident_char(c) => {
                    out.push(c);
                    self.pos += c.len_utf8();
                }
                Some('\\') if valid_escape(Some('\\'), self.peek_n(1)) => {
                    self.pos += 1;
                    out.push(self.consume_escape());
                }
                _ => return out,
            }
        }
    }

    /// <https://www.w3.org/TR/css-syntax-3/#consume-a-string-token>
    fn consume_string(&mut self, quote: char, start: usize) -> Token {
        let mut out = String::new();
        loop {
            match self.peek() {
                None => {
                    self.error(ErrorKind::EofInString, start);
                    return Token::String(out.into());
                }
                Some(c) if c == quote => {
                    self.pos += 1;
                    return Token::String(out.into());
                }
                Some('\n') => {
                    self.error(ErrorKind::NewlineInString, self.pos);
                    return Token::BadString;
                }
                Some('\\') => {
                    self.pos += 1;
                    match self.peek() {
                        None => {}
                        Some('\n') => self.pos += 1,
                        Some(_) => out.push(self.consume_escape()),
                    }
                }
                Some(c) => {
                    out.push(c);
                    self.pos += c.len_utf8();
                }
            }
        }
    }

    /// <https://www.w3.org/TR/css-syntax-3/#consume-a-number>
    fn consume_number(&mut self) -> Numeric {
        let start = self.pos;
        let bytes = self.input.as_bytes();
        let mut i = self.pos;
        let mut is_integer = true;
        let has_sign = matches!(bytes.get(i), Some(b'+' | b'-'));
        if has_sign {
            i += 1;
        }
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
            is_integer = false;
            i += 2;
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
        }
        if matches!(bytes.get(i), Some(b'e' | b'E')) {
            let j = i + 1;
            let j = if matches!(bytes.get(j), Some(b'+' | b'-')) {
                j + 1
            } else {
                j
            };
            if bytes.get(j).is_some_and(u8::is_ascii_digit) {
                is_integer = false;
                i = j;
                while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                    i += 1;
                }
            }
        }
        self.pos = i;
        let repr = &self.input[start..i];
        let value = repr.parse::<f64>().unwrap_or(0.0);
        Numeric {
            value: if value.is_finite() {
                value
            } else {
                value.signum() * f64::MAX
            },
            is_integer,
            has_sign,
            repr: repr.into(),
        }
    }

    /// <https://www.w3.org/TR/css-syntax-3/#consume-numeric-token>
    fn consume_numeric(&mut self) -> Token {
        let num = self.consume_number();
        let (a, b, c) = self.peek3();
        if starts_ident(a, b, c) {
            let unit = self.consume_ident_sequence();
            Token::Dimension(num, unit.into())
        } else if a == Some('%') {
            self.pos += 1;
            Token::Percentage(num)
        } else {
            Token::Number(num)
        }
    }

    /// <https://www.w3.org/TR/css-syntax-3/#consume-ident-like-token>
    fn consume_ident_like(&mut self) -> Token {
        let name = self.consume_ident_sequence();
        if self.peek() == Some('(') {
            self.pos += 1;
            if name.eq_ignore_ascii_case("url") {
                // Skip whitespace, but keep one if a quote follows.
                let save = self.pos;
                while self.peek().is_some_and(is_ws) {
                    self.pos += 1;
                }
                if matches!(self.peek(), Some('"' | '\'')) {
                    // Leave a single whitespace token (if any) to the parser.
                    if self.pos > save {
                        self.pos -= 1;
                    }
                    return Token::Function(name.into());
                }
                return self.consume_url();
            }
            return Token::Function(name.into());
        }
        Token::Ident(name.into())
    }

    /// <https://www.w3.org/TR/css-syntax-3/#consume-url-token>
    fn consume_url(&mut self) -> Token {
        let start = self.pos;
        let mut out = String::new();
        while self.peek().is_some_and(is_ws) {
            self.pos += 1;
        }
        loop {
            match self.bump() {
                Some(')') => return Token::Url(out.into()),
                None => {
                    self.error(ErrorKind::EofInUrl, start);
                    return Token::Url(out.into());
                }
                Some(c) if is_ws(c) => {
                    while self.peek().is_some_and(is_ws) {
                        self.pos += 1;
                    }
                    match self.peek() {
                        Some(')') => {
                            self.pos += 1;
                            return Token::Url(out.into());
                        }
                        None => {
                            self.error(ErrorKind::EofInUrl, start);
                            return Token::Url(out.into());
                        }
                        _ => {
                            self.consume_bad_url_remnants();
                            self.error(ErrorKind::BadUrl, start);
                            return Token::BadUrl;
                        }
                    }
                }
                Some(c) if c == '"' || c == '\'' || c == '(' || is_non_printable(c) => {
                    self.consume_bad_url_remnants();
                    self.error(ErrorKind::BadUrl, start);
                    return Token::BadUrl;
                }
                Some('\\') => {
                    if valid_escape(Some('\\'), self.peek()) {
                        out.push(self.consume_escape());
                    } else {
                        self.consume_bad_url_remnants();
                        self.error(ErrorKind::BadUrl, start);
                        return Token::BadUrl;
                    }
                }
                Some(c) => out.push(c),
            }
        }
    }

    /// <https://www.w3.org/TR/css-syntax-3/#consume-the-remnants-of-a-bad-url>
    fn consume_bad_url_remnants(&mut self) {
        loop {
            match self.bump() {
                None | Some(')') => return,
                Some('\\') => {
                    if valid_escape(Some('\\'), self.peek()) {
                        self.consume_escape();
                    }
                }
                Some(_) => {}
            }
        }
    }

    /// Legacy `<unicode-range-token>` (CSS Syntax 2014 §4.3.7); the `U+`
    /// has been consumed.
    fn consume_unicode_range(&mut self) -> Token {
        let mut digits = String::new();
        while digits.len() < 6 {
            match self.peek() {
                Some(c) if c.is_ascii_hexdigit() => {
                    digits.push(c);
                    self.pos += 1;
                }
                _ => break,
            }
        }
        let mut q = 0;
        while digits.len() + q < 6 && self.peek() == Some('?') {
            q += 1;
            self.pos += 1;
        }
        if q > 0 {
            let lo = format!("{digits}{}", "0".repeat(q));
            let hi = format!("{digits}{}", "F".repeat(q));
            return Token::UnicodeRange {
                start: u32::from_str_radix(&lo, 16).unwrap_or(0),
                end: u32::from_str_radix(&hi, 16).unwrap_or(0),
            };
        }
        let start = u32::from_str_radix(&digits, 16).unwrap_or(0);
        if self.peek() == Some('-') && self.peek_n(1).is_some_and(|c| c.is_ascii_hexdigit()) {
            self.pos += 1;
            let mut end_digits = String::new();
            while end_digits.len() < 6 {
                match self.peek() {
                    Some(c) if c.is_ascii_hexdigit() => {
                        end_digits.push(c);
                        self.pos += 1;
                    }
                    _ => break,
                }
            }
            return Token::UnicodeRange {
                start,
                end: u32::from_str_radix(&end_digits, 16).unwrap_or(0),
            };
        }
        Token::UnicodeRange { start, end: start }
    }
}

/// Tokenizes `input` (preprocessing it first) into a list of tokens with
/// their start locations.
pub fn tokenize(input: &str) -> Vec<(Token, SourceLocation)> {
    let text = preprocess(input);
    let mut t = Tokenizer::new(&text);
    let mut out = Vec::new();
    while let Some((tok, start)) = t.next_token() {
        out.push((tok, t.location_of(start)));
    }
    out
}
