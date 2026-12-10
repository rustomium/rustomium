//! URL patterns: the model behind the `URLPattern` API.
//!
//! An implementation of the [URL Pattern Standard](https://urlpattern.spec.whatwg.org/):
//! the pattern string tokenizer and parser, regular expression and pattern
//! string generation, the constructor string parser, the
//! `URLPatternInit` processing and the canonicalize-* steps (which run the
//! basic URL parser of this crate with a state override). Component
//! patterns are matched with the oxide-js regular expression engine, as
//! the standard builds a `RegExp` with the `v` flag.
//!
//! ```
//! use rustomium_url::pattern::{Input, UrlPattern};
//!
//! let p = UrlPattern::new(&Input::String("https://example.com/books/:id".into()), None, false).unwrap();
//! let m = p.exec(&Input::String("https://example.com/books/123".into()), None).unwrap().unwrap();
//! assert_eq!(m[5].groups, vec![("id".to_owned(), Some("123".to_owned()))]);
//! ```

use oxide_js_regexp::{Flags, Regex};

use crate::parser::{self, State};
use crate::{Path, Url, default_port, is_special_scheme};

/// The URL components a pattern has, in `URLPattern` order.
pub const COMPONENTS: [&str; 8] = [
    "protocol", "username", "password", "hostname", "port", "pathname", "search", "hash",
];

const PROTOCOL: usize = 0;
const USERNAME: usize = 1;
const PASSWORD: usize = 2;
const HOSTNAME: usize = 3;
const PORT: usize = 4;
const PATHNAME: usize = 5;
const SEARCH: usize = 6;
const HASH: usize = 7;

const SPECIAL_SCHEMES: [&str; 6] = ["ftp", "file", "http", "https", "ws", "wss"];

/// Why a pattern or an input was rejected (the API throws a `TypeError`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternError(pub String);

impl std::fmt::Display for PatternError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PatternError {}

fn err<T>(msg: impl Into<String>) -> Result<T, PatternError> {
    Err(PatternError(msg.into()))
}

type Res<T> = Result<T, PatternError>;

/// A `URLPatternInit` dictionary: the components (indexed as
/// [`COMPONENTS`]) and `baseURL`; `None` for members that are absent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Init {
    /// `protocol` ... `hash`.
    pub components: [Option<String>; 8],
    /// `baseURL`.
    pub base_url: Option<String>,
}

impl Init {
    fn has(&self, i: usize) -> bool {
        self.components[i].is_some()
    }

    fn has_any(&self, list: &[usize]) -> bool {
        list.iter().any(|&i| self.has(i))
    }
}

/// A `URLPatternInput`: a URL (pattern) string or an init dictionary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    /// A string.
    String(String),
    /// A `URLPatternInit`.
    Init(Init),
}

/// One component of a match: `URLPatternComponentResult`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentResult {
    /// The component of the input that was matched.
    pub input: String,
    /// The groups by name, in order; `None` for groups that did not
    /// participate.
    pub groups: Vec<(String, Option<String>)>,
}

// ------------------------------------------------------------ tokenizer

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenType {
    Open,
    Close,
    Regexp,
    Name,
    Char,
    EscapedChar,
    OtherModifier,
    Asterisk,
    End,
    InvalidChar,
}

#[derive(Debug, Clone)]
struct Token {
    ty: TokenType,
    index: usize,
    value: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Policy {
    Strict,
    Lenient,
}

struct Tokenizer<'a> {
    input: &'a [char],
    policy: Policy,
    tokens: Vec<Token>,
    index: usize,
    next_index: usize,
    cp: char,
}

/// <https://urlpattern.spec.whatwg.org/#is-a-valid-name-code-point>
fn is_valid_name_code_point(c: char, first: bool) -> bool {
    if first {
        c == '$' || c == '_' || oxide_js_regexp::unicode::is_id_start(c)
    } else {
        c == '$'
            || c == '\u{200C}'
            || c == '\u{200D}'
            || oxide_js_regexp::unicode::is_id_continue(c)
    }
}

impl Tokenizer<'_> {
    fn get_next(&mut self) {
        self.cp = self.input[self.next_index];
        self.next_index += 1;
    }

    fn seek_and_get(&mut self, index: usize) {
        self.next_index = index;
        self.get_next();
    }

    fn add(&mut self, ty: TokenType, next_pos: usize, value_pos: usize, value_len: usize) {
        self.tokens.push(Token {
            ty,
            index: self.index,
            value: self.input[value_pos..value_pos + value_len]
                .iter()
                .collect(),
        });
        self.index = next_pos;
    }

    fn add_default_len(&mut self, ty: TokenType, next_pos: usize, value_pos: usize) {
        self.add(ty, next_pos, value_pos, next_pos - value_pos);
    }

    fn add_default(&mut self, ty: TokenType) {
        self.add_default_len(ty, self.next_index, self.index);
    }

    fn error(&mut self, next_pos: usize, value_pos: usize) -> Res<()> {
        if self.policy == Policy::Strict {
            return err("Invalid pattern");
        }
        self.add_default_len(TokenType::InvalidChar, next_pos, value_pos);
        Ok(())
    }
}

/// <https://urlpattern.spec.whatwg.org/#tokenize>
fn tokenize(input: &[char], policy: Policy) -> Res<Vec<Token>> {
    let len = input.len();
    let mut t = Tokenizer {
        input,
        policy,
        tokens: Vec::new(),
        index: 0,
        next_index: 0,
        cp: '\0',
    };
    while t.index < len {
        t.next_index = t.index;
        t.get_next();
        match t.cp {
            '*' => t.add_default(TokenType::Asterisk),
            '+' | '?' => t.add_default(TokenType::OtherModifier),
            '\\' => {
                if t.index == len - 1 {
                    t.error(t.next_index, t.index)?;
                    continue;
                }
                let escaped = t.next_index;
                t.get_next();
                t.add_default_len(TokenType::EscapedChar, t.next_index, escaped);
            }
            '{' => t.add_default(TokenType::Open),
            '}' => t.add_default(TokenType::Close),
            ':' => {
                let start = t.next_index;
                let mut pos = start;
                while pos < len {
                    t.seek_and_get(pos);
                    if !is_valid_name_code_point(t.cp, pos == start) {
                        break;
                    }
                    pos = t.next_index;
                }
                if pos <= start {
                    t.error(start, t.index)?;
                    continue;
                }
                t.add(TokenType::Name, pos, start, pos - start);
            }
            '(' => {
                let mut depth = 1;
                let start = t.next_index;
                let mut pos = start;
                let mut error = false;
                while pos < len {
                    t.seek_and_get(pos);
                    let c = t.cp;
                    if !c.is_ascii() || (pos == start && c == '?') {
                        t.error(start, t.index)?;
                        error = true;
                        break;
                    }
                    if c == '\\' {
                        if pos == len - 1 {
                            t.error(start, t.index)?;
                            error = true;
                            break;
                        }
                        t.get_next();
                        if !t.cp.is_ascii() {
                            t.error(start, t.index)?;
                            error = true;
                            break;
                        }
                        pos = t.next_index;
                        continue;
                    }
                    if c == ')' {
                        depth -= 1;
                        if depth == 0 {
                            pos = t.next_index;
                            break;
                        }
                    } else if c == '(' {
                        depth += 1;
                        if pos == len - 1 {
                            t.error(start, t.index)?;
                            error = true;
                            break;
                        }
                        let temp = t.next_index;
                        t.seek_and_get(temp);
                        if t.cp != '?' {
                            t.error(start, t.index)?;
                            error = true;
                            break;
                        }
                        pos = t.next_index;
                        continue;
                    }
                    pos = t.next_index;
                }
                if error {
                    continue;
                }
                if depth != 0 {
                    t.error(start, t.index)?;
                    continue;
                }
                let rlen = pos - start - 1;
                if rlen == 0 {
                    t.error(start, t.index)?;
                    continue;
                }
                t.add(TokenType::Regexp, pos, start, rlen);
            }
            _ => t.add_default(TokenType::Char),
        }
    }
    t.next_index = t.index;
    t.add_default_len(TokenType::End, t.index, t.index);
    Ok(t.tokens)
}

// ------------------------------------------------------------ parts

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PartType {
    FixedText,
    Regexp,
    SegmentWildcard,
    FullWildcard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Modifier {
    None,
    Optional,
    ZeroOrMore,
    OneOrMore,
}

impl Modifier {
    fn as_str(self) -> &'static str {
        match self {
            Modifier::None => "",
            Modifier::Optional => "?",
            Modifier::ZeroOrMore => "*",
            Modifier::OneOrMore => "+",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Part {
    ty: PartType,
    value: String,
    modifier: Modifier,
    name: String,
    prefix: String,
    suffix: String,
}

/// <https://urlpattern.spec.whatwg.org/#options>
#[derive(Debug, Clone, Copy, Default)]
struct Options {
    delimiter: Option<char>,
    prefix: Option<char>,
    ignore_case: bool,
}

const DEFAULT_OPTIONS: Options = Options {
    delimiter: None,
    prefix: None,
    ignore_case: false,
};
const HOSTNAME_OPTIONS: Options = Options {
    delimiter: Some('.'),
    prefix: None,
    ignore_case: false,
};
const PATHNAME_OPTIONS: Options = Options {
    delimiter: Some('/'),
    prefix: Some('/'),
    ignore_case: false,
};

const FULL_WILDCARD: &str = ".*";

/// <https://urlpattern.spec.whatwg.org/#escape-a-regexp-string>
fn escape_regexp(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(
            c,
            '.' | '+'
                | '*'
                | '?'
                | '^'
                | '$'
                | '{'
                | '}'
                | '('
                | ')'
                | '['
                | ']'
                | '|'
                | '/'
                | '\\'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// <https://urlpattern.spec.whatwg.org/#escape-a-pattern-string>
fn escape_pattern(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '+' | '*' | '?' | ':' | '{' | '}' | '(' | ')' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// <https://urlpattern.spec.whatwg.org/#generate-a-segment-wildcard-regexp>
fn segment_wildcard(options: &Options) -> String {
    let d = options.delimiter.map(|c| c.to_string()).unwrap_or_default();
    format!("[^{}]+?", escape_regexp(&d))
}

type Encode<'a> = &'a dyn Fn(&str) -> Res<String>;

struct PatternParser<'a> {
    tokens: Vec<Token>,
    encode: Encode<'a>,
    seg_wildcard: String,
    prefix_cp: Option<char>,
    parts: Vec<Part>,
    pending: String,
    index: usize,
    next_numeric: usize,
}

impl PatternParser<'_> {
    fn try_consume(&mut self, ty: TokenType) -> Option<Token> {
        let t = &self.tokens[self.index];
        if t.ty != ty {
            return None;
        }
        self.index += 1;
        Some(t.clone())
    }

    fn try_consume_modifier(&mut self) -> Option<Token> {
        self.try_consume(TokenType::OtherModifier)
            .or_else(|| self.try_consume(TokenType::Asterisk))
    }

    fn try_consume_regexp_or_wildcard(&mut self, name: &Option<Token>) -> Option<Token> {
        let t = self.try_consume(TokenType::Regexp);
        if name.is_none() && t.is_none() {
            return self.try_consume(TokenType::Asterisk);
        }
        t
    }

    fn consume_required(&mut self, ty: TokenType) -> Res<Token> {
        match self.try_consume(ty) {
            Some(t) => Ok(t),
            None => err("Invalid pattern"),
        }
    }

    fn consume_text(&mut self) -> String {
        let mut s = String::new();
        while let Some(t) = self
            .try_consume(TokenType::Char)
            .or_else(|| self.try_consume(TokenType::EscapedChar))
        {
            s.push_str(&t.value);
        }
        s
    }

    fn maybe_add_pending(&mut self) -> Res<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let encoded = (self.encode)(&std::mem::take(&mut self.pending))?;
        self.parts.push(Part {
            ty: PartType::FixedText,
            value: encoded,
            modifier: Modifier::None,
            name: String::new(),
            prefix: String::new(),
            suffix: String::new(),
        });
        Ok(())
    }

    fn add_part(
        &mut self,
        prefix: &str,
        name: Option<Token>,
        regexp: Option<Token>,
        suffix: &str,
        modifier: Option<Token>,
    ) -> Res<()> {
        let modifier = match modifier.as_ref().map(|t| t.value.as_str()) {
            Some("?") => Modifier::Optional,
            Some("*") => Modifier::ZeroOrMore,
            Some("+") => Modifier::OneOrMore,
            _ => Modifier::None,
        };
        if name.is_none() && regexp.is_none() && modifier == Modifier::None {
            self.pending.push_str(prefix);
            return Ok(());
        }
        self.maybe_add_pending()?;
        if name.is_none() && regexp.is_none() {
            if prefix.is_empty() {
                return Ok(());
            }
            let value = (self.encode)(prefix)?;
            self.parts.push(Part {
                ty: PartType::FixedText,
                value,
                modifier,
                name: String::new(),
                prefix: String::new(),
                suffix: String::new(),
            });
            return Ok(());
        }
        let mut value = match &regexp {
            None => self.seg_wildcard.clone(),
            Some(t) if t.ty == TokenType::Asterisk => FULL_WILDCARD.to_owned(),
            Some(t) => t.value.clone(),
        };
        let mut ty = PartType::Regexp;
        if value == self.seg_wildcard {
            ty = PartType::SegmentWildcard;
            value.clear();
        } else if value == FULL_WILDCARD {
            ty = PartType::FullWildcard;
            value.clear();
        }
        let name = match name {
            Some(t) => t.value,
            None => {
                let n = self.next_numeric.to_string();
                self.next_numeric += 1;
                n
            }
        };
        if self.parts.iter().any(|p| p.name == name) {
            return err("Duplicate group name");
        }
        let prefix = (self.encode)(prefix)?;
        let suffix = (self.encode)(suffix)?;
        self.parts.push(Part {
            ty,
            value,
            modifier,
            name,
            prefix,
            suffix,
        });
        Ok(())
    }
}

/// <https://urlpattern.spec.whatwg.org/#parse-a-pattern-string>
fn parse_pattern_string(input: &str, options: &Options, encode: Encode<'_>) -> Res<Vec<Part>> {
    let chars: Vec<char> = input.chars().collect();
    let mut p = PatternParser {
        tokens: tokenize(&chars, Policy::Strict)?,
        encode,
        seg_wildcard: segment_wildcard(options),
        prefix_cp: options.prefix,
        parts: Vec::new(),
        pending: String::new(),
        index: 0,
        next_numeric: 0,
    };
    while p.index < p.tokens.len() {
        let char_token = p.try_consume(TokenType::Char);
        let name = p.try_consume(TokenType::Name);
        let regexp = p.try_consume_regexp_or_wildcard(&name);
        if name.is_some() || regexp.is_some() {
            let mut prefix = char_token.map(|t| t.value).unwrap_or_default();
            if !prefix.is_empty()
                && Some(prefix.as_str()) != p.prefix_cp.map(|c| c.to_string()).as_deref()
            {
                p.pending.push_str(&prefix);
                prefix.clear();
            }
            p.maybe_add_pending()?;
            let modifier = p.try_consume_modifier();
            p.add_part(&prefix, name, regexp, "", modifier)?;
            continue;
        }
        let fixed = char_token.or_else(|| p.try_consume(TokenType::EscapedChar));
        if let Some(t) = fixed {
            p.pending.push_str(&t.value);
            continue;
        }
        if p.try_consume(TokenType::Open).is_some() {
            let prefix = p.consume_text();
            let name = p.try_consume(TokenType::Name);
            let regexp = p.try_consume_regexp_or_wildcard(&name);
            let suffix = p.consume_text();
            p.consume_required(TokenType::Close)?;
            let modifier = p.try_consume_modifier();
            p.add_part(&prefix, name, regexp, &suffix, modifier)?;
            continue;
        }
        p.maybe_add_pending()?;
        p.consume_required(TokenType::End)?;
    }
    Ok(p.parts)
}

/// <https://urlpattern.spec.whatwg.org/#generate-a-regular-expression-and-name-list>
fn generate_regexp(parts: &[Part], options: &Options) -> (String, Vec<String>) {
    let seg = segment_wildcard(options);
    let mut r = String::from("^");
    let mut names = Vec::new();
    for part in parts {
        if part.ty == PartType::FixedText {
            if part.modifier == Modifier::None {
                r.push_str(&escape_regexp(&part.value));
            } else {
                r.push_str(&format!(
                    "(?:{}){}",
                    escape_regexp(&part.value),
                    part.modifier.as_str()
                ));
            }
            continue;
        }
        names.push(part.name.clone());
        let value = match part.ty {
            PartType::SegmentWildcard => seg.as_str(),
            PartType::FullWildcard => FULL_WILDCARD,
            _ => part.value.as_str(),
        };
        let m = part.modifier.as_str();
        if part.prefix.is_empty() && part.suffix.is_empty() {
            if matches!(part.modifier, Modifier::None | Modifier::Optional) {
                r.push_str(&format!("({value}){m}"));
            } else {
                r.push_str(&format!("((?:{value}){m})"));
            }
            continue;
        }
        let prefix = escape_regexp(&part.prefix);
        let suffix = escape_regexp(&part.suffix);
        if matches!(part.modifier, Modifier::None | Modifier::Optional) {
            r.push_str(&format!("(?:{prefix}({value}){suffix}){m}"));
            continue;
        }
        r.push_str(&format!(
            "(?:{prefix}((?:{value})(?:{suffix}{prefix}(?:{value}))*){suffix})"
        ));
        if part.modifier == Modifier::ZeroOrMore {
            r.push('?');
        }
    }
    r.push('$');
    (r, names)
}

/// <https://urlpattern.spec.whatwg.org/#generate-a-pattern-string>
fn generate_pattern_string(parts: &[Part], options: &Options) -> String {
    let seg = segment_wildcard(options);
    let mut r = String::new();
    for (i, part) in parts.iter().enumerate() {
        let previous = i.checked_sub(1).map(|j| &parts[j]);
        let next = parts.get(i + 1);
        if part.ty == PartType::FixedText {
            if part.modifier == Modifier::None {
                r.push_str(&escape_pattern(&part.value));
            } else {
                r.push('{');
                r.push_str(&escape_pattern(&part.value));
                r.push('}');
                r.push_str(part.modifier.as_str());
            }
            continue;
        }
        let custom_name = !part.name.starts_with(|c: char| c.is_ascii_digit());
        let prefix_is_cp = |s: &str| {
            let mut it = s.chars();
            matches!((it.next(), it.next(), options.prefix), (Some(a), None, Some(p)) if a == p)
        };
        let mut needs_grouping =
            !part.suffix.is_empty() || (!part.prefix.is_empty() && !prefix_is_cp(&part.prefix));
        if !needs_grouping
            && custom_name
            && part.ty == PartType::SegmentWildcard
            && part.modifier == Modifier::None
            && let Some(next) = next
            && next.prefix.is_empty()
            && next.suffix.is_empty()
        {
            if next.ty == PartType::FixedText {
                needs_grouping = next
                    .value
                    .chars()
                    .next()
                    .is_some_and(|c| is_valid_name_code_point(c, false));
            } else {
                needs_grouping = next.name.starts_with(|c: char| c.is_ascii_digit());
            }
        }
        if !needs_grouping
            && part.prefix.is_empty()
            && let Some(prev) = previous
            && prev.ty == PartType::FixedText
            && options.prefix.is_some()
            && prev.value.chars().last() == options.prefix
        {
            needs_grouping = true;
        }
        if needs_grouping {
            r.push('{');
        }
        r.push_str(&escape_pattern(&part.prefix));
        if custom_name {
            r.push(':');
            r.push_str(&part.name);
        }
        match part.ty {
            PartType::Regexp => {
                r.push('(');
                r.push_str(&part.value);
                r.push(')');
            }
            PartType::SegmentWildcard if !custom_name => {
                r.push('(');
                r.push_str(&seg);
                r.push(')');
            }
            PartType::FullWildcard => {
                if !custom_name
                    && (previous.is_none_or(|p| {
                        p.ty == PartType::FixedText || p.modifier != Modifier::None
                    }) || needs_grouping
                        || !part.prefix.is_empty())
                {
                    r.push('*');
                } else {
                    r.push('(');
                    r.push_str(FULL_WILDCARD);
                    r.push(')');
                }
            }
            _ => {}
        }
        if part.ty == PartType::SegmentWildcard
            && custom_name
            && part
                .suffix
                .chars()
                .next()
                .is_some_and(|c| is_valid_name_code_point(c, false))
        {
            r.push('\\');
        }
        r.push_str(&escape_pattern(&part.suffix));
        if needs_grouping {
            r.push('}');
        }
        r.push_str(part.modifier.as_str());
    }
    r
}

// ------------------------------------------------------------ canonicalization

fn dummy_url() -> Url {
    Url::parse("https://dummy.invalid/").expect("dummy URL")
}

fn invalid(what: &str, value: &str) -> PatternError {
    PatternError(format!("Invalid {what} '{value}'"))
}

/// <https://urlpattern.spec.whatwg.org/#canonicalize-a-protocol>
fn canonicalize_protocol(value: &str) -> Res<String> {
    if value.is_empty() {
        return Ok(String::new());
    }
    match Url::parse(&format!("{value}://dummy.invalid/")) {
        Ok(u) => Ok(u.scheme),
        Err(_) => Err(invalid("protocol", value)),
    }
}

/// <https://urlpattern.spec.whatwg.org/#canonicalize-a-username>
fn canonicalize_username(value: &str) -> Res<String> {
    if value.is_empty() {
        return Ok(String::new());
    }
    let mut u = dummy_url();
    u.set_username(value);
    Ok(u.username)
}

/// <https://urlpattern.spec.whatwg.org/#canonicalize-a-password>
fn canonicalize_password(value: &str) -> Res<String> {
    if value.is_empty() {
        return Ok(String::new());
    }
    let mut u = dummy_url();
    u.set_password(value);
    Ok(u.password)
}

/// <https://urlpattern.spec.whatwg.org/#canonicalize-a-hostname>
fn canonicalize_hostname(value: &str) -> Res<String> {
    if value.is_empty() {
        return Ok(String::new());
    }
    let mut u = dummy_url();
    parser::basic_parse(value, None, &mut u, Some(State::Hostname), None)
        .map_err(|_| invalid("hostname", value))?;
    Ok(u.hostname())
}

/// <https://urlpattern.spec.whatwg.org/#canonicalize-an-ipv6-hostname>
fn canonicalize_ipv6_hostname(value: &str) -> Res<String> {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        if !c.is_ascii_hexdigit() && !matches!(c, '[' | ']' | ':') {
            return Err(invalid("IPv6 hostname", value));
        }
        out.push(c.to_ascii_lowercase());
    }
    Ok(out)
}

/// <https://urlpattern.spec.whatwg.org/#canonicalize-a-port>
fn canonicalize_port(value: &str, protocol: Option<&str>) -> Res<String> {
    if value.is_empty() {
        return Ok(String::new());
    }
    let mut u = Url::empty();
    if let Some(p) = protocol {
        p.clone_into(&mut u.scheme);
    }
    parser::basic_parse(value, None, &mut u, Some(State::Port), None)
        .map_err(|_| invalid("port", value))?;
    Ok(u.port.map(|p| p.to_string()).unwrap_or_default())
}

fn canonicalize_port_pattern(value: &str) -> Res<String> {
    canonicalize_port(value, None)
}

/// <https://urlpattern.spec.whatwg.org/#canonicalize-a-pathname>
fn canonicalize_pathname(value: &str) -> Res<String> {
    if value.is_empty() {
        return Ok(String::new());
    }
    let leading_slash = value.starts_with('/');
    let modified = if leading_slash {
        value.to_owned()
    } else {
        format!("/-{value}")
    };
    let mut u = dummy_url();
    u.path = Path::Segments(Vec::new());
    parser::basic_parse(&modified, None, &mut u, Some(State::PathStart), None)
        .map_err(|_| invalid("pathname", value))?;
    let result = u.pathname();
    Ok(if leading_slash {
        result
    } else {
        result.chars().skip(2).collect()
    })
}

/// <https://urlpattern.spec.whatwg.org/#canonicalize-an-opaque-pathname>
fn canonicalize_opaque_pathname(value: &str) -> Res<String> {
    if value.is_empty() {
        return Ok(String::new());
    }
    let mut u = Url::empty();
    u.path = Path::Opaque(String::new());
    parser::basic_parse(value, None, &mut u, Some(State::OpaquePath), None)
        .map_err(|_| invalid("pathname", value))?;
    Ok(u.pathname())
}

/// <https://urlpattern.spec.whatwg.org/#canonicalize-a-search>
fn canonicalize_search(value: &str) -> Res<String> {
    if value.is_empty() {
        return Ok(String::new());
    }
    let mut u = dummy_url();
    u.query = Some(String::new());
    parser::basic_parse(value, None, &mut u, Some(State::Query), None)
        .map_err(|_| invalid("search", value))?;
    Ok(u.query.unwrap_or_default())
}

/// <https://urlpattern.spec.whatwg.org/#canonicalize-a-hash>
fn canonicalize_hash(value: &str) -> Res<String> {
    if value.is_empty() {
        return Ok(String::new());
    }
    let mut u = dummy_url();
    u.fragment = Some(String::new());
    parser::basic_parse(value, None, &mut u, Some(State::Fragment), None)
        .map_err(|_| invalid("hash", value))?;
    Ok(u.fragment.unwrap_or_default())
}

// ------------------------------------------------------------ components

/// A compiled component. <https://urlpattern.spec.whatwg.org/#component>
#[derive(Debug, Clone)]
struct Component {
    pattern: String,
    regex: Regex,
    names: Vec<String>,
    has_regexp_groups: bool,
    parts: Vec<Part>,
    encode: fn(&str) -> Res<String>,
    options: Options,
}

fn to_utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// The step budget for one component match (a match that exceeds it
/// fails rather than hanging the page).
const MATCH_BUDGET: u64 = 50_000_000;

impl Component {
    /// <https://urlpattern.spec.whatwg.org/#compile-a-component>
    fn compile(input: &str, encode: fn(&str) -> Res<String>, options: &Options) -> Res<Component> {
        let parts = parse_pattern_string(input, options, &encode)?;
        let (source, names) = generate_regexp(&parts, options);
        let flags = Flags {
            unicode_sets: true,
            ignore_case: options.ignore_case,
            ..Flags::default()
        };
        let regex = Regex::new(&to_utf16(&source), flags).map_err(|e| {
            PatternError(format!(
                "Invalid regular expression /{source}/: {}",
                e.message
            ))
        })?;
        let pattern = generate_pattern_string(&parts, options);
        let has_regexp_groups = parts.iter().any(|p| p.ty == PartType::Regexp);
        Ok(Component {
            pattern,
            regex,
            names,
            has_regexp_groups,
            parts,
            encode,
            options: *options,
        })
    }

    fn exec(&self, input: &str) -> Option<Vec<Option<String>>> {
        let units = to_utf16(input);
        let mut budget = MATCH_BUDGET;
        let caps = self.regex.find_from(&units, 0, &mut budget).ok()??;
        Some(
            caps.iter()
                .skip(1)
                .map(|c| c.map(|(s, e)| String::from_utf16_lossy(&units[s..e])))
                .collect(),
        )
    }

    /// `generate()` (a proposal): the component value the pattern
    /// produces with `groups` substituted for its named segments. Only
    /// fixed text and segment wildcards without modifiers can be generated.
    fn generate(&self, groups: &[(String, String)]) -> Res<String> {
        let mut out = String::new();
        for part in &self.parts {
            if part.modifier != Modifier::None {
                return err("Cannot generate a pattern with modifiers");
            }
            match part.ty {
                PartType::FixedText => out.push_str(&part.value),
                PartType::SegmentWildcard => {
                    let Some((_, value)) = groups.iter().find(|(n, _)| *n == part.name) else {
                        return err(format!("Missing group '{}'", part.name));
                    };
                    let encoded = (self.encode)(value)?;
                    if encoded.is_empty()
                        || self.options.delimiter.is_some_and(|d| encoded.contains(d))
                    {
                        return err(format!("Invalid value for group '{}'", part.name));
                    }
                    out.push_str(&part.prefix);
                    out.push_str(&encoded);
                    out.push_str(&part.suffix);
                }
                _ => return err("Cannot generate a pattern with regular expressions or wildcards"),
            }
        }
        Ok(out)
    }

    /// <https://urlpattern.spec.whatwg.org/#protocol-component-matches-a-special-scheme>
    fn matches_special_scheme(&self) -> bool {
        SPECIAL_SCHEMES.iter().any(|s| self.exec(s).is_some())
    }
}

// ------------------------------------------------------------ constructor string parser

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CState {
    Init,
    Protocol,
    Authority,
    Username,
    Password,
    Hostname,
    Port,
    Pathname,
    Search,
    Hash,
    Done,
}

impl CState {
    fn component(self) -> Option<usize> {
        Some(match self {
            CState::Protocol => PROTOCOL,
            CState::Username => USERNAME,
            CState::Password => PASSWORD,
            CState::Hostname => HOSTNAME,
            CState::Port => PORT,
            CState::Pathname => PATHNAME,
            CState::Search => SEARCH,
            CState::Hash => HASH,
            _ => return None,
        })
    }
}

struct ConstructorParser {
    input: Vec<char>,
    tokens: Vec<Token>,
    result: Init,
    component_start: usize,
    token_index: usize,
    token_increment: usize,
    group_depth: usize,
    ipv6_depth: usize,
    protocol_special: bool,
    state: CState,
}

impl ConstructorParser {
    fn safe_token(&self, i: usize) -> &Token {
        self.tokens
            .get(i)
            .unwrap_or_else(|| &self.tokens[self.tokens.len() - 1])
    }

    fn non_special_char(&self, i: usize, value: &str) -> bool {
        let t = self.safe_token(i);
        t.value == value
            && matches!(
                t.ty,
                TokenType::Char | TokenType::EscapedChar | TokenType::InvalidChar
            )
    }

    fn is(&self, value: &str) -> bool {
        self.non_special_char(self.token_index, value)
    }

    fn is_search_prefix(&self) -> bool {
        if self.is("?") {
            return true;
        }
        if self.tokens[self.token_index].value != "?" {
            return false;
        }
        let Some(prev) = self.token_index.checked_sub(1) else {
            return true;
        };
        !matches!(
            self.safe_token(prev).ty,
            TokenType::Name | TokenType::Regexp | TokenType::Close | TokenType::Asterisk
        )
    }

    fn next_is_authority_slashes(&self) -> bool {
        self.non_special_char(self.token_index + 1, "/")
            && self.non_special_char(self.token_index + 2, "/")
    }

    fn rewind(&mut self) {
        self.token_index = self.component_start;
        self.token_increment = 0;
    }

    fn rewind_and_set(&mut self, s: CState) {
        self.rewind();
        self.state = s;
    }

    fn component_string(&self) -> String {
        let end = self.tokens[self.token_index].index;
        let start = self.safe_token(self.component_start).index;
        self.input[start..end.max(start)].iter().collect()
    }

    fn change_state(&mut self, new: CState, skip: usize) {
        use CState::*;
        if let Some(c) = self.state.component() {
            self.result.components[c] = Some(self.component_string());
        }
        if self.state != Init && new != Done {
            if matches!(self.state, Protocol | Authority | Username | Password)
                && matches!(new, Port | Pathname | Search | Hash)
                && !self.result.has(HOSTNAME)
            {
                self.result.components[HOSTNAME] = Some(String::new());
            }
            if matches!(
                self.state,
                Protocol | Authority | Username | Password | Hostname | Port
            ) && matches!(new, Search | Hash)
                && !self.result.has(PATHNAME)
            {
                self.result.components[PATHNAME] = Some(if self.protocol_special {
                    "/".to_owned()
                } else {
                    String::new()
                });
            }
            if matches!(
                self.state,
                Protocol | Authority | Username | Password | Hostname | Port | Pathname
            ) && new == Hash
                && !self.result.has(SEARCH)
            {
                self.result.components[SEARCH] = Some(String::new());
            }
        }
        self.state = new;
        self.token_index += skip;
        self.component_start = self.token_index;
        self.token_increment = 0;
    }

    fn compute_protocol_special(&mut self) -> Res<()> {
        let s = self.component_string();
        let c = Component::compile(&s, canonicalize_protocol, &DEFAULT_OPTIONS)?;
        if c.matches_special_scheme() {
            self.protocol_special = true;
        }
        Ok(())
    }
}

/// <https://urlpattern.spec.whatwg.org/#parse-a-constructor-string>
fn parse_constructor_string(input: &str) -> Res<Init> {
    use CState::*;
    let chars: Vec<char> = input.chars().collect();
    let tokens = tokenize(&chars, Policy::Lenient)?;
    let mut p = ConstructorParser {
        input: chars,
        tokens,
        result: crate::pattern::Init::default(),
        component_start: 0,
        token_index: 0,
        token_increment: 1,
        group_depth: 0,
        ipv6_depth: 0,
        protocol_special: false,
        state: Init,
    };
    while p.token_index < p.tokens.len() {
        p.token_increment = 1;
        if p.tokens[p.token_index].ty == TokenType::End {
            if p.state == Init {
                p.rewind();
                if p.is("#") {
                    p.change_state(Hash, 1);
                } else if p.is_search_prefix() {
                    p.change_state(Search, 1);
                } else {
                    p.change_state(Pathname, 0);
                }
                p.token_index += p.token_increment;
                continue;
            }
            if p.state == Authority {
                p.rewind_and_set(Hostname);
                p.token_index += p.token_increment;
                continue;
            }
            p.change_state(Done, 0);
            break;
        }
        if p.tokens[p.token_index].ty == TokenType::Open {
            p.group_depth += 1;
            p.token_index += p.token_increment;
            continue;
        }
        if p.group_depth > 0 {
            if p.tokens[p.token_index].ty == TokenType::Close {
                p.group_depth -= 1;
            } else {
                p.token_index += p.token_increment;
                continue;
            }
        }
        match p.state {
            Init => {
                if p.is(":") {
                    p.rewind_and_set(Protocol);
                }
            }
            Protocol => {
                if p.is(":") {
                    p.compute_protocol_special()?;
                    let mut next = Pathname;
                    let mut skip = 1;
                    if p.next_is_authority_slashes() {
                        next = Authority;
                        skip = 3;
                    } else if p.protocol_special {
                        next = Authority;
                    }
                    p.change_state(next, skip);
                }
            }
            Authority => {
                if p.is("@") {
                    p.rewind_and_set(Username);
                } else if p.is("/") || p.is_search_prefix() || p.is("#") {
                    p.rewind_and_set(Hostname);
                }
            }
            Username => {
                if p.is(":") {
                    p.change_state(Password, 1);
                } else if p.is("@") {
                    p.change_state(Hostname, 1);
                }
            }
            Password => {
                if p.is("@") {
                    p.change_state(Hostname, 1);
                }
            }
            Hostname => {
                if p.is("[") {
                    p.ipv6_depth += 1;
                } else if p.is("]") {
                    p.ipv6_depth = p.ipv6_depth.saturating_sub(1);
                } else if p.is(":") && p.ipv6_depth == 0 {
                    p.change_state(Port, 1);
                } else if p.is("/") {
                    p.change_state(Pathname, 0);
                } else if p.is_search_prefix() {
                    p.change_state(Search, 1);
                } else if p.is("#") {
                    p.change_state(Hash, 1);
                }
            }
            Port => {
                if p.is("/") {
                    p.change_state(Pathname, 0);
                } else if p.is_search_prefix() {
                    p.change_state(Search, 1);
                } else if p.is("#") {
                    p.change_state(Hash, 1);
                }
            }
            Pathname => {
                if p.is_search_prefix() {
                    p.change_state(Search, 1);
                } else if p.is("#") {
                    p.change_state(Hash, 1);
                }
            }
            Search => {
                if p.is("#") {
                    p.change_state(Hash, 1);
                }
            }
            Hash | Done => {}
        }
        p.token_index += p.token_increment;
    }
    if p.result.has(HOSTNAME) && !p.result.has(PORT) {
        p.result.components[PORT] = Some(String::new());
    }
    Ok(p.result)
}

// ------------------------------------------------------------ init processing

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InitType {
    Pattern,
    Url,
}

/// <https://urlpattern.spec.whatwg.org/#process-a-base-url-string>
fn process_base(input: &str, ty: InitType) -> String {
    match ty {
        InitType::Pattern => escape_pattern(input),
        InitType::Url => input.to_owned(),
    }
}

/// <https://urlpattern.spec.whatwg.org/#is-an-absolute-pathname>
fn is_absolute_pathname(input: &str, ty: InitType) -> bool {
    let mut it = input.chars();
    let (a, b) = (it.next(), it.next());
    match a {
        None => false,
        Some('/') => true,
        _ if ty == InitType::Url => false,
        Some('\\' | '{') => b == Some('/'),
        _ => false,
    }
}

/// <https://urlpattern.spec.whatwg.org/#process-a-urlpatterninit>
fn process_init(init: &Init, ty: InitType, defaults: Option<&str>) -> Res<Init> {
    let mut result = Init::default();
    if let Some(d) = defaults {
        for c in &mut result.components {
            *c = Some(d.to_owned());
        }
    }
    let mut base: Option<Url> = None;
    if let Some(b) = &init.base_url {
        let Ok(b) = Url::parse(b) else {
            return err(format!("Invalid base URL '{b}'"));
        };
        let set = |result: &mut Init, i: usize, v: &str| {
            result.components[i] = Some(process_base(v, ty));
        };
        if !init.has(PROTOCOL) {
            set(&mut result, PROTOCOL, &b.scheme);
        }
        if ty != InitType::Pattern && !init.has_any(&[PROTOCOL, HOSTNAME, PORT, USERNAME]) {
            set(&mut result, USERNAME, &b.username);
        }
        if ty != InitType::Pattern && !init.has_any(&[PROTOCOL, HOSTNAME, PORT, USERNAME, PASSWORD])
        {
            set(&mut result, PASSWORD, &b.password);
        }
        if !init.has_any(&[PROTOCOL, HOSTNAME]) {
            set(&mut result, HOSTNAME, &b.hostname());
        }
        if !init.has_any(&[PROTOCOL, HOSTNAME, PORT]) {
            set(
                &mut result,
                PORT,
                &b.port.map(|p| p.to_string()).unwrap_or_default(),
            );
        }
        if !init.has_any(&[PROTOCOL, HOSTNAME, PORT, PATHNAME]) {
            set(&mut result, PATHNAME, &b.pathname());
        }
        if !init.has_any(&[PROTOCOL, HOSTNAME, PORT, PATHNAME, SEARCH]) {
            set(&mut result, SEARCH, b.query.as_deref().unwrap_or(""));
        }
        if !init.has_any(&[PROTOCOL, HOSTNAME, PORT, PATHNAME, SEARCH, HASH]) {
            set(&mut result, HASH, b.fragment.as_deref().unwrap_or(""));
        }
        base = Some(b);
    }
    let pattern = ty == InitType::Pattern;
    if let Some(v) = &init.components[PROTOCOL] {
        let stripped = v.strip_suffix(':').unwrap_or(v);
        result.components[PROTOCOL] = Some(if pattern {
            stripped.to_owned()
        } else {
            canonicalize_protocol(stripped)?
        });
    }
    if let Some(v) = &init.components[USERNAME] {
        result.components[USERNAME] = Some(if pattern {
            v.clone()
        } else {
            canonicalize_username(v)?
        });
    }
    if let Some(v) = &init.components[PASSWORD] {
        result.components[PASSWORD] = Some(if pattern {
            v.clone()
        } else {
            canonicalize_password(v)?
        });
    }
    if let Some(v) = &init.components[HOSTNAME] {
        result.components[HOSTNAME] = Some(if pattern {
            v.clone()
        } else {
            canonicalize_hostname(v)?
        });
    }
    if let Some(v) = &init.components[PORT] {
        result.components[PORT] = Some(if pattern {
            v.clone()
        } else {
            canonicalize_port(v, result.components[PROTOCOL].as_deref())?
        });
    }
    if let Some(v) = &init.components[PATHNAME] {
        let mut path = v.clone();
        if let Some(b) = &base
            && !b.has_opaque_path()
            && !is_absolute_pathname(&path, ty)
        {
            let base_path = process_base(&b.pathname(), ty);
            if let Some(slash) = base_path.rfind('/') {
                path = format!("{}{}", &base_path[..=slash], path);
            }
        }
        result.components[PATHNAME] = Some(if pattern {
            path
        } else {
            let protocol = result.components[PROTOCOL].as_deref().unwrap_or("");
            if protocol.is_empty() || is_special_scheme(protocol) {
                canonicalize_pathname(&path)?
            } else {
                canonicalize_opaque_pathname(&path)?
            }
        });
    }
    if let Some(v) = &init.components[SEARCH] {
        let stripped = v.strip_prefix('?').unwrap_or(v);
        result.components[SEARCH] = Some(if pattern {
            stripped.to_owned()
        } else {
            canonicalize_search(stripped)?
        });
    }
    if let Some(v) = &init.components[HASH] {
        let stripped = v.strip_prefix('#').unwrap_or(v);
        result.components[HASH] = Some(if pattern {
            stripped.to_owned()
        } else {
            canonicalize_hash(stripped)?
        });
    }
    Ok(result)
}

/// <https://urlpattern.spec.whatwg.org/#hostname-pattern-is-an-ipv6-address>
fn is_ipv6_pattern(input: &str) -> bool {
    let mut it = input.chars();
    matches!(
        (it.next(), it.next()),
        (Some('['), _) | (Some('{' | '\\'), Some('['))
    )
}

// ------------------------------------------------------------ URLPattern

/// A compiled URL pattern. <https://urlpattern.spec.whatwg.org/#url-pattern>
#[derive(Debug, Clone)]
pub struct UrlPattern {
    components: [Component; 8],
}

impl UrlPattern {
    /// <https://urlpattern.spec.whatwg.org/#url-pattern-create>
    pub fn new(input: &Input, base_url: Option<&str>, ignore_case: bool) -> Res<UrlPattern> {
        let init = match input {
            Input::String(s) => {
                let mut init = parse_constructor_string(s)?;
                if base_url.is_none() && !init.has(PROTOCOL) {
                    return err("Relative constructor string must have a base URL");
                }
                if let Some(b) = base_url {
                    init.base_url = Some(b.to_owned());
                }
                init
            }
            Input::Init(init) => {
                if base_url.is_some() {
                    return err("A base URL is not allowed with a URLPatternInit");
                }
                init.clone()
            }
        };
        let mut p = process_init(&init, InitType::Pattern, None)?;
        for c in &mut p.components {
            if c.is_none() {
                *c = Some("*".to_owned());
            }
        }
        let v: Vec<String> = p
            .components
            .into_iter()
            .map(Option::unwrap_or_default)
            .collect();
        let mut port = v[PORT].clone();
        if is_special_scheme(&v[PROTOCOL])
            && default_port(&v[PROTOCOL]).is_some_and(|d| d.to_string() == port)
        {
            port.clear();
        }
        let protocol = Component::compile(&v[PROTOCOL], canonicalize_protocol, &DEFAULT_OPTIONS)?;
        let username = Component::compile(&v[USERNAME], canonicalize_username, &DEFAULT_OPTIONS)?;
        let password = Component::compile(&v[PASSWORD], canonicalize_password, &DEFAULT_OPTIONS)?;
        let hostname = if is_ipv6_pattern(&v[HOSTNAME]) {
            Component::compile(&v[HOSTNAME], canonicalize_ipv6_hostname, &HOSTNAME_OPTIONS)?
        } else {
            Component::compile(&v[HOSTNAME], canonicalize_hostname, &HOSTNAME_OPTIONS)?
        };
        let port = Component::compile(&port, canonicalize_port_pattern, &DEFAULT_OPTIONS)?;
        let compile_options = Options {
            ignore_case,
            ..DEFAULT_OPTIONS
        };
        let pathname = if protocol.matches_special_scheme() {
            let o = Options {
                ignore_case,
                ..PATHNAME_OPTIONS
            };
            Component::compile(&v[PATHNAME], canonicalize_pathname, &o)?
        } else {
            Component::compile(&v[PATHNAME], canonicalize_opaque_pathname, &compile_options)?
        };
        let search = Component::compile(&v[SEARCH], canonicalize_search, &compile_options)?;
        let hash = Component::compile(&v[HASH], canonicalize_hash, &compile_options)?;
        Ok(UrlPattern {
            components: [
                protocol, username, password, hostname, port, pathname, search, hash,
            ],
        })
    }

    /// The normalized pattern string of component `i` (see [`COMPONENTS`]).
    pub fn component(&self, i: usize) -> &str {
        &self.components[i].pattern
    }

    /// Whether any component uses a custom regular expression group.
    pub fn has_regexp_groups(&self) -> bool {
        self.components.iter().any(|c| c.has_regexp_groups)
    }

    /// <https://urlpattern.spec.whatwg.org/#url-pattern-match>: the
    /// component results, `None` when the input does not match (or is not
    /// a valid URL). An init dictionary with a base URL is an error.
    pub fn exec(&self, input: &Input, base_url: Option<&str>) -> Res<Option<[ComponentResult; 8]>> {
        let values: [String; 8] = match input {
            Input::Init(init) => {
                if base_url.is_some() {
                    return err("A base URL is not allowed with a URLPatternInit");
                }
                match process_init(init, InitType::Url, Some("")) {
                    Ok(r) => r.components.map(Option::unwrap_or_default),
                    Err(_) => return Ok(None),
                }
            }
            Input::String(s) => {
                let base = match base_url {
                    Some(b) => match Url::parse(b) {
                        Ok(u) => Some(u),
                        Err(_) => return Ok(None),
                    },
                    None => None,
                };
                let Ok(u) = Url::parse_with_base(s, base.as_ref()) else {
                    return Ok(None);
                };
                [
                    u.scheme.clone(),
                    u.username.clone(),
                    u.password.clone(),
                    u.hostname(),
                    u.port.map(|p| p.to_string()).unwrap_or_default(),
                    u.pathname(),
                    u.query.clone().unwrap_or_default(),
                    u.fragment.clone().unwrap_or_default(),
                ]
            }
        };
        let mut out: Vec<ComponentResult> = Vec::with_capacity(8);
        for (c, value) in self.components.iter().zip(values) {
            let Some(caps) = c.exec(&value) else {
                return Ok(None);
            };
            let groups = c.names.iter().cloned().zip(caps).collect();
            out.push(ComponentResult {
                input: value,
                groups,
            });
        }
        Ok(out.try_into().ok())
    }

    /// Whether `input` matches.
    pub fn test(&self, input: &Input, base_url: Option<&str>) -> Res<bool> {
        Ok(self.exec(input, base_url)?.is_some())
    }

    /// `generate()` (a proposal) for component `i`.
    pub fn generate(&self, i: usize, groups: &[(String, String)]) -> Res<String> {
        self.components[i].generate(groups)
    }

    /// `URLPattern.compareComponent()` (a proposal): orders two patterns
    /// by component `i`, from the most to the least specific.
    pub fn compare_component(
        i: usize,
        left: &UrlPattern,
        right: &UrlPattern,
    ) -> std::cmp::Ordering {
        compare_parts(&left.components[i].parts, &right.components[i].parts)
    }
}

/// Part ordering for `compareComponent` (greater is more specific): by
/// type (full wildcard < regexp < segment wildcard < fixed text), then by
/// modifier (`*` < `?` < `+` < none), then by prefix, value and suffix.
fn compare_parts(left: &[Part], right: &[Part]) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    fn type_rank(t: PartType) -> u8 {
        // Full wildcards are the least specific, fixed text the most.
        match t {
            PartType::FullWildcard => 0,
            PartType::Regexp => 1,
            PartType::SegmentWildcard => 2,
            PartType::FixedText => 3,
        }
    }
    fn modifier_rank(m: Modifier) -> u8 {
        match m {
            Modifier::ZeroOrMore => 0,
            Modifier::Optional => 1,
            Modifier::OneOrMore => 2,
            Modifier::None => 3,
        }
    }
    let empty_fixed = Part {
        ty: PartType::FixedText,
        value: String::new(),
        modifier: Modifier::None,
        name: String::new(),
        prefix: String::new(),
        suffix: String::new(),
    };
    let full_wildcard = Part {
        ty: PartType::FullWildcard,
        modifier: Modifier::None,
        ..empty_fixed.clone()
    };
    let cmp = |a: &Part, b: &Part| -> Ordering {
        type_rank(a.ty)
            .cmp(&type_rank(b.ty))
            .then(modifier_rank(a.modifier).cmp(&modifier_rank(b.modifier)))
            .then(a.prefix.cmp(&b.prefix))
            .then(a.value.cmp(&b.value))
            .then(a.suffix.cmp(&b.suffix))
    };
    let n = left.len().max(right.len());
    for i in 0..n {
        let (a, b) = match (left.get(i), right.get(i)) {
            (Some(a), Some(b)) => (a, b),
            // A shorter list compares as if it continued with empty fixed
            // text (if it ended in fixed text) or a full wildcard.
            (Some(a), None) => {
                let pad = if right.last().is_some_and(|p| p.ty == PartType::FullWildcard) {
                    &full_wildcard
                } else {
                    &empty_fixed
                };
                (a, pad)
            }
            (None, Some(b)) => {
                let pad = if left.last().is_some_and(|p| p.ty == PartType::FullWildcard) {
                    &full_wildcard
                } else {
                    &empty_fixed
                };
                (pad, b)
            }
            (None, None) => break,
        };
        let o = cmp(a, b);
        if o != Ordering::Equal {
            return o;
        }
    }
    Ordering::Equal
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pat(s: &str) -> UrlPattern {
        UrlPattern::new(&Input::String(s.into()), None, false).unwrap()
    }

    fn init(pairs: &[(usize, &str)]) -> Input {
        let mut i = Init::default();
        for &(k, v) in pairs {
            i.components[k] = Some(v.to_owned());
        }
        Input::Init(i)
    }

    #[test]
    fn tokenizer_kinds() {
        let chars: Vec<char> = "/:id(\\d+)?{x}*\\.".chars().collect();
        let t = tokenize(&chars, Policy::Strict).unwrap();
        let types: Vec<TokenType> = t.iter().map(|t| t.ty).collect();
        use TokenType::*;
        assert_eq!(
            types,
            [
                Char,
                Name,
                Regexp,
                OtherModifier,
                Open,
                Char,
                Close,
                Asterisk,
                EscapedChar,
                End
            ]
        );
        assert_eq!(t[1].value, "id");
        assert_eq!(t[2].value, "\\d+");
        assert!(tokenize(&"(foo".chars().collect::<Vec<_>>(), Policy::Strict).is_err());
        assert!(tokenize(&"(?x)".chars().collect::<Vec<_>>(), Policy::Strict).is_err());
        let lenient = tokenize(&"a(b".chars().collect::<Vec<_>>(), Policy::Lenient).unwrap();
        assert_eq!(lenient[1].ty, InvalidChar);
    }

    #[test]
    fn pattern_strings_round_trip() {
        let p = UrlPattern::new(&init(&[(PATHNAME, "/foo/:bar/(.*)")]), None, false).unwrap();
        assert_eq!(p.component(PATHNAME), "/foo/:bar/*");
        assert_eq!(p.component(PROTOCOL), "*");
        let p = UrlPattern::new(&init(&[(PATHNAME, "/foo/{:bar}?")]), None, false).unwrap();
        assert_eq!(p.component(PATHNAME), "/foo/{:bar}?");
        let p = UrlPattern::new(&init(&[(PATHNAME, "/foo{/:bar}?")]), None, false).unwrap();
        assert_eq!(p.component(PATHNAME), "/foo/:bar?");
        let p = UrlPattern::new(&init(&[(PATHNAME, "/:foo\\bar")]), None, false).unwrap();
        assert_eq!(p.component(PATHNAME), "{/:foo}bar");
        let (re, names) = generate_regexp(
            &parse_pattern_string("/:a/(\\d+)", &PATHNAME_OPTIONS, &|s| Ok(s.to_owned())).unwrap(),
            &PATHNAME_OPTIONS,
        );
        assert_eq!(re, "^(?:\\/([^\\/]+?))(?:\\/(\\d+))$");
        assert_eq!(names, ["a", "0"]);
    }

    #[test]
    fn duplicate_names_and_bad_regexps_fail() {
        assert!(UrlPattern::new(&init(&[(PATHNAME, "/:a/:a")]), None, false).is_err());
        assert!(UrlPattern::new(&init(&[(PATHNAME, "/([)")]), None, false).is_err());
    }

    #[test]
    fn constructor_string() {
        let p = pat("https://:sub.example.com:8080/books/:id/x?q=1#top");
        assert_eq!(p.component(PROTOCOL), "https");
        assert_eq!(p.component(HOSTNAME), ":sub.example.com");
        assert_eq!(p.component(PORT), "8080");
        assert_eq!(p.component(PATHNAME), "/books/:id/x");
        assert_eq!(p.component(SEARCH), "q=1");
        assert_eq!(p.component(HASH), "top");
        let p = pat("https://example.com:443/");
        assert_eq!(p.component(PORT), "");
        assert!(UrlPattern::new(&Input::String("/foo".into()), None, false).is_err());
        let p = UrlPattern::new(
            &Input::String("/foo/*".into()),
            Some("https://example.com/x"),
            false,
        )
        .unwrap();
        assert_eq!(p.component(HOSTNAME), "example.com");
        assert_eq!(p.component(PATHNAME), "/foo/*");
    }

    #[test]
    fn matching() {
        let p = pat("https://example.com/books/:id");
        let m = p
            .exec(&Input::String("https://example.com/books/123".into()), None)
            .unwrap()
            .unwrap();
        assert_eq!(m[PATHNAME].input, "/books/123");
        assert_eq!(
            m[PATHNAME].groups,
            [("id".to_owned(), Some("123".to_owned()))]
        );
        assert!(
            !p.test(&Input::String("https://example.com/books/1/2".into()), None)
                .unwrap()
        );
        assert!(
            p.test(&init(&[(PATHNAME, "/books/x")]), Some("https://a/"))
                .is_err()
        );
        let p = UrlPattern::new(&init(&[(PATHNAME, "/FOO")]), None, true).unwrap();
        assert!(p.test(&init(&[(PATHNAME, "/foo")]), None).unwrap());
        assert!(!p.test(&init(&[(PORT, "invalid80")]), None).unwrap());
    }

    #[test]
    fn canonicalizers() {
        assert_eq!(
            canonicalize_hostname("café.com").unwrap(),
            "xn--caf-dma.com"
        );
        assert_eq!(canonicalize_hostname("bad/hostname").unwrap(), "bad");
        assert!(canonicalize_hostname("bad%hostname").is_err());
        assert_eq!(canonicalize_port("80x", None).unwrap(), "80");
        assert_eq!(canonicalize_port("443", None).unwrap(), "443");
        assert!(canonicalize_port("x80", None).is_err());
        assert_eq!(canonicalize_port("443", Some("https")).unwrap(), "");
        assert_eq!(
            canonicalize_pathname("/foo/../b%61r baz").unwrap(),
            "/b%61r%20baz"
        );
        assert_eq!(canonicalize_protocol("HTTP").unwrap(), "http");
        assert!(canonicalize_protocol("ht tp").is_err());
        assert_eq!(canonicalize_ipv6_hostname("[::AB]").unwrap(), "[::ab]");
    }

    #[test]
    fn compare() {
        let a = UrlPattern::new(&init(&[(PATHNAME, "/foo/a")]), None, false).unwrap();
        let b = UrlPattern::new(&init(&[(PATHNAME, "/foo/b")]), None, false).unwrap();
        assert_eq!(
            UrlPattern::compare_component(PATHNAME, &a, &b),
            std::cmp::Ordering::Less
        );
        assert_eq!(
            UrlPattern::compare_component(PATHNAME, &a, &a),
            std::cmp::Ordering::Equal
        );
    }
}
