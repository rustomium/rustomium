//! Serialization of tokens and component values back to CSS text.
//!
//! <https://www.w3.org/TR/css-syntax-3/#serialization>
//! <https://drafts.csswg.org/cssom/#common-serializing-idioms>

use std::fmt::Write;

use crate::parser::{BlockKind, ComponentValue};
use crate::tokenizer::Token;

/// Serializes an identifier, escaping as needed.
///
/// <https://drafts.csswg.org/cssom/#serialize-an-identifier>
pub fn serialize_identifier(ident: &str, out: &mut String) {
    let chars: Vec<char> = ident.chars().collect();
    if chars == ['-'] {
        out.push_str("\\-");
        return;
    }
    for (i, &c) in chars.iter().enumerate() {
        match c {
            '\0' => out.push('\u{FFFD}'),
            '\x01'..='\x1F' | '\x7F' => {
                let _ = write!(out, "\\{:x} ", c as u32);
            }
            '0'..='9' if i == 0 || (i == 1 && chars[0] == '-') => {
                let _ = write!(out, "\\{:x} ", c as u32);
            }
            c if c.is_ascii_alphanumeric() || c == '-' || c == '_' || !c.is_ascii() => out.push(c),
            c => {
                out.push('\\');
                out.push(c);
            }
        }
    }
}

/// Serializes a string, with double quotes.
///
/// <https://drafts.csswg.org/cssom/#serialize-a-string>
pub fn serialize_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '\0' => out.push('\u{FFFD}'),
            '\x01'..='\x1F' | '\x7F' => {
                let _ = write!(out, "\\{:x} ", c as u32);
            }
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn serialize_token(t: &Token, out: &mut String) {
    match t {
        Token::Ident(s) => serialize_identifier(s, out),
        Token::Function(s) => {
            serialize_identifier(s, out);
            out.push('(');
        }
        Token::AtKeyword(s) => {
            out.push('@');
            serialize_identifier(s, out);
        }
        Token::Hash { value, .. } => {
            out.push('#');
            // Hash values may start with digits ("unrestricted").
            for c in value.chars() {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' || !c.is_ascii() {
                    out.push(c);
                } else {
                    let mut tmp = String::new();
                    serialize_identifier(&c.to_string(), &mut tmp);
                    out.push_str(&tmp);
                }
            }
        }
        Token::String(s) => serialize_string(s, out),
        Token::BadString => out.push_str("\"\n"),
        Token::Url(s) => {
            out.push_str("url(");
            for c in s.chars() {
                if matches!(c, '"' | '\'' | '(' | ')' | '\\' | ' ' | '\t' | '\n')
                    || matches!(c, '\0'..='\x1F' | '\x7F')
                {
                    let _ = write!(out, "\\{:x} ", c as u32);
                } else {
                    out.push(c);
                }
            }
            out.push(')');
        }
        Token::BadUrl => out.push_str("url(())"),
        Token::Delim(c) => {
            if *c == '\\' {
                out.push_str("\\\n");
            } else {
                out.push(*c);
            }
        }
        Token::Number(n) => out.push_str(&n.repr),
        Token::Percentage(n) => {
            out.push_str(&n.repr);
            out.push('%');
        }
        Token::Dimension(n, unit) => {
            out.push_str(&n.repr);
            // A unit like "e3" would be read back as an exponent.
            let mut tmp = String::new();
            serialize_identifier(unit, &mut tmp);
            if tmp.starts_with(['e', 'E'])
                && tmp[1..].starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '+')
            {
                out.push_str("\\65 ");
                out.push_str(&tmp[1..]);
            } else {
                out.push_str(&tmp);
            }
        }
        Token::UnicodeRange { start, end } => {
            if start == end {
                let _ = write!(out, "U+{start:X}");
            } else {
                let _ = write!(out, "U+{start:X}-{end:X}");
            }
        }
        Token::Whitespace => out.push(' '),
        Token::Cdo => out.push_str("<!--"),
        Token::Cdc => out.push_str("-->"),
        Token::Colon => out.push(':'),
        Token::Semicolon => out.push(';'),
        Token::Comma => out.push(','),
        Token::OpenSquare => out.push('['),
        Token::CloseSquare => out.push(']'),
        Token::OpenParen => out.push('('),
        Token::CloseParen => out.push(')'),
        Token::OpenCurly => out.push('{'),
        Token::CloseCurly => out.push('}'),
    }
}

/// A coarse token class for deciding where `/**/` must be inserted so the
/// text re-tokenizes identically (CSS Syntax §9 table).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Ident,
    AtKeyword,
    Hash,
    Dimension,
    Number,
    Percentage,
    Url,
    Function,
    Cdc,
    OpenParen,
    Delim(char),
    Other,
}

fn class_of(v: &ComponentValue) -> Class {
    match v {
        ComponentValue::Token(t, _) => match t {
            Token::Ident(_) => Class::Ident,
            Token::AtKeyword(_) => Class::AtKeyword,
            Token::Hash { .. } => Class::Hash,
            Token::Dimension(..) => Class::Dimension,
            Token::Number(_) => Class::Number,
            Token::Percentage(_) => Class::Percentage,
            Token::Url(_) | Token::BadUrl => Class::Url,
            Token::Cdc => Class::Cdc,
            Token::OpenParen => Class::OpenParen,
            Token::Delim(c) => Class::Delim(*c),
            _ => Class::Other,
        },
        ComponentValue::Function(_) => Class::Function,
        ComponentValue::Block(b) if b.kind == BlockKind::Paren => Class::OpenParen,
        ComponentValue::Block(_) => Class::Other,
    }
}

fn needs_comment(a: Class, b: Class) -> bool {
    use Class::*;
    let ident_like_b = |b: Class| {
        matches!(
            b,
            Ident | Function | Url | Delim('-') | Number | Percentage | Dimension | Cdc
        )
    };
    match a {
        Ident => ident_like_b(b) || b == OpenParen,
        AtKeyword | Hash | Dimension => ident_like_b(b),
        Delim('#') | Delim('-') => ident_like_b(b),
        Number => matches!(
            b,
            Ident | Function | Url | Number | Percentage | Dimension | Delim('%')
        ),
        Delim('@') => matches!(b, Ident | Function | Url | Delim('-')),
        Delim('.') | Delim('+') => matches!(b, Number | Percentage | Dimension),
        Delim('/') => b == Delim('*'),
        _ => false,
    }
}

/// Serializes component values so that they re-parse to the same values.
pub fn serialize_component_values(values: &[ComponentValue]) -> String {
    let mut out = String::new();
    write_values(values, &mut out);
    out
}

fn write_values(values: &[ComponentValue], out: &mut String) {
    let mut prev: Option<Class> = None;
    for v in values {
        let class = class_of(v);
        if let Some(p) = prev
            && needs_comment(p, class)
        {
            out.push_str("/**/");
        }
        match v {
            ComponentValue::Token(t, _) => serialize_token(t, out),
            ComponentValue::Function(f) => {
                serialize_identifier(&f.name, out);
                out.push('(');
                write_values(&f.arguments, out);
                out.push(')');
            }
            ComponentValue::Block(b) => {
                let (open, close) = match b.kind {
                    BlockKind::Curly => ('{', '}'),
                    BlockKind::Square => ('[', ']'),
                    BlockKind::Paren => ('(', ')'),
                };
                out.push(open);
                write_values(&b.contents, out);
                out.push(close);
            }
        }
        prev = Some(class);
    }
}
