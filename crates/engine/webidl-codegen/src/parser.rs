//! A WebIDL lexer and recursive-descent parser.
//!
//! <https://webidl.spec.whatwg.org/#idl-grammar>

use std::fmt;

use crate::ast::*;

/// A parse error with a 1-based line number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    /// Line of the offending token.
    pub line: usize,
    /// Description.
    pub message: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for ParseError {}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    Int(i64),
    Float(f64),
    Str(String),
    Punct(char),
    Ellipsis,
}

impl fmt::Display for Tok {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Tok::Ident(s) => write!(f, "`{s}`"),
            Tok::Int(i) => write!(f, "{i}"),
            Tok::Float(x) => write!(f, "{x}"),
            Tok::Str(s) => write!(f, "{s:?}"),
            Tok::Punct(c) => write!(f, "`{c}`"),
            Tok::Ellipsis => f.write_str("`...`"),
        }
    }
}

fn lex(src: &str) -> Result<Vec<(Tok, usize)>, ParseError> {
    let b = src.as_bytes();
    let mut i = 0;
    let mut line = 1;
    let mut out = Vec::new();
    let err = |line, m: &str| ParseError {
        line,
        message: m.to_owned(),
    };
    while i < b.len() {
        let c = b[i];
        if c == b'\n' {
            line += 1;
            i += 1;
        } else if c.is_ascii_whitespace() {
            i += 1;
        } else if c == b'/' && b.get(i + 1) == Some(&b'/') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i < b.len() && !(b[i] == b'*' && b.get(i + 1) == Some(&b'/')) {
                if b[i] == b'\n' {
                    line += 1;
                }
                i += 1;
            }
            i += 2;
        } else if c == b'"' {
            let start = i + 1;
            i += 1;
            while i < b.len() && b[i] != b'"' {
                if b[i] == b'\n' {
                    line += 1;
                }
                i += 1;
            }
            if i >= b.len() {
                return Err(err(line, "unterminated string"));
            }
            out.push((Tok::Str(src[start..i].to_owned()), line));
            i += 1;
        } else if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'-') {
                i += 1;
            }
            let word = src[start..i].trim_start_matches('_');
            out.push((Tok::Ident(word.to_owned()), line));
        } else if c.is_ascii_digit() || (c == b'-' && b.get(i + 1).is_some_and(u8::is_ascii_digit))
        {
            let start = i;
            if c == b'-' {
                i += 1;
            }
            let is_hex = b.get(i) == Some(&b'0') && matches!(b.get(i + 1), Some(b'x' | b'X'));
            if is_hex {
                i += 2;
                while i < b.len() && b[i].is_ascii_hexdigit() {
                    i += 1;
                }
                let text = src[start..i].replace("0x", "").replace("0X", "");
                let (neg, digits) = match text.strip_prefix('-') {
                    Some(d) => (true, d.to_owned()),
                    None => (false, text),
                };
                let v = i64::from_str_radix(&digits, 16).map_err(|_| err(line, "bad hex"))?;
                out.push((Tok::Int(if neg { -v } else { v }), line));
                continue;
            }
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            let mut float = false;
            if b.get(i) == Some(&b'.') {
                float = true;
                i += 1;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if matches!(b.get(i), Some(b'e' | b'E')) {
                float = true;
                i += 1;
                if matches!(b.get(i), Some(b'+' | b'-')) {
                    i += 1;
                }
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
            }
            let text = &src[start..i];
            if float {
                let v: f64 = text.parse().map_err(|_| err(line, "bad number"))?;
                out.push((Tok::Float(v), line));
            } else {
                let octal = text.trim_start_matches('-');
                let v = if octal.len() > 1 && octal.starts_with('0') {
                    let v = i64::from_str_radix(octal, 8).map_err(|_| err(line, "bad octal"))?;
                    if text.starts_with('-') { -v } else { v }
                } else {
                    text.parse().map_err(|_| err(line, "bad integer"))?
                };
                out.push((Tok::Int(v), line));
            }
        } else if c == b'.' && b.get(i + 1) == Some(&b'.') && b.get(i + 2) == Some(&b'.') {
            out.push((Tok::Ellipsis, line));
            i += 3;
        } else if b"{}()[]<>;:,=?*-.".contains(&c) {
            out.push((Tok::Punct(c as char), line));
            i += 1;
        } else {
            return Err(err(line, &format!("unexpected character {:?}", c as char)));
        }
    }
    Ok(out)
}

struct Parser {
    toks: Vec<(Tok, usize)>,
    pos: usize,
}

type PResult<T> = Result<T, ParseError>;

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos).map(|t| &t.0)
    }

    fn peek_at(&self, n: usize) -> Option<&Tok> {
        self.toks.get(self.pos + n).map(|t| &t.0)
    }

    fn line(&self) -> usize {
        self.toks
            .get(self.pos)
            .or(self.toks.last())
            .map_or(0, |t| t.1)
    }

    fn err<T>(&self, msg: &str) -> PResult<T> {
        let found = match self.peek() {
            Some(t) => t.to_string(),
            None => "end of input".to_owned(),
        };
        Err(ParseError {
            line: self.line(),
            message: format!("{msg}, found {found}"),
        })
    }

    fn next(&mut self) -> Option<Tok> {
        let t = self.toks.get(self.pos).map(|t| t.0.clone());
        self.pos += 1;
        t
    }

    fn is_punct(&self, c: char) -> bool {
        self.peek() == Some(&Tok::Punct(c))
    }

    fn eat_punct(&mut self, c: char) -> bool {
        if self.is_punct(c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_punct(&mut self, c: char) -> PResult<()> {
        if self.eat_punct(c) {
            Ok(())
        } else {
            self.err(&format!("expected `{c}`"))
        }
    }

    fn is_word(&self, w: &str) -> bool {
        matches!(self.peek(), Some(Tok::Ident(s)) if s == w)
    }

    fn eat_word(&mut self, w: &str) -> bool {
        if self.is_word(w) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_word(&mut self, w: &str) -> PResult<()> {
        if self.eat_word(w) {
            Ok(())
        } else {
            self.err(&format!("expected `{w}`"))
        }
    }

    fn ident(&mut self) -> PResult<String> {
        match self.peek() {
            Some(Tok::Ident(s)) => {
                let s = s.clone();
                self.pos += 1;
                Ok(s)
            }
            _ => self.err("expected an identifier"),
        }
    }

    // ---------------------------------------------------------------

    fn definitions(&mut self) -> PResult<Vec<Definition>> {
        let mut out = Vec::new();
        while self.peek().is_some() {
            let ext = self.ext_attrs()?;
            out.push(self.definition(ext)?);
        }
        Ok(out)
    }

    fn definition(&mut self, ext_attrs: Vec<ExtAttr>) -> PResult<Definition> {
        if self.eat_word("callback") {
            if self.eat_word("interface") {
                return self.interface_body(InterfaceKind::Callback, false, ext_attrs);
            }
            let name = self.ident()?;
            self.expect_punct('=')?;
            let ret = self.ty()?;
            self.expect_punct('(')?;
            let args = self.arguments()?;
            self.expect_punct(')')?;
            self.expect_punct(';')?;
            return Ok(Definition::Callback {
                name,
                ret,
                args,
                ext_attrs,
            });
        }
        let partial = self.eat_word("partial");
        if self.eat_word("interface") {
            let kind = if self.eat_word("mixin") {
                InterfaceKind::Mixin
            } else {
                InterfaceKind::Interface
            };
            return self.interface_body(kind, partial, ext_attrs);
        }
        if self.eat_word("namespace") {
            return self.interface_body(InterfaceKind::Namespace, partial, ext_attrs);
        }
        if self.eat_word("dictionary") {
            return self.dictionary(partial, ext_attrs);
        }
        if partial {
            return self.err("expected interface, dictionary or namespace after `partial`");
        }
        if self.eat_word("enum") {
            let name = self.ident()?;
            self.expect_punct('{')?;
            let mut values = Vec::new();
            while !self.is_punct('}') {
                match self.next() {
                    Some(Tok::Str(s)) => values.push(s),
                    _ => return self.err("expected an enum string"),
                }
                if !self.eat_punct(',') {
                    break;
                }
            }
            self.expect_punct('}')?;
            self.expect_punct(';')?;
            return Ok(Definition::Enum {
                name,
                values,
                ext_attrs,
            });
        }
        if self.eat_word("typedef") {
            let ty = self.ty()?;
            let name = self.ident()?;
            self.expect_punct(';')?;
            return Ok(Definition::Typedef { name, ty });
        }
        let target = self.ident()?;
        self.expect_word("includes")?;
        let mixin = self.ident()?;
        self.expect_punct(';')?;
        Ok(Definition::Includes { target, mixin })
    }

    fn interface_body(
        &mut self,
        kind: InterfaceKind,
        partial: bool,
        ext_attrs: Vec<ExtAttr>,
    ) -> PResult<Definition> {
        let name = self.ident()?;
        let inherits = if self.eat_punct(':') {
            Some(self.ident()?)
        } else {
            None
        };
        self.expect_punct('{')?;
        let mut members = Vec::new();
        while !self.eat_punct('}') {
            let ext = self.ext_attrs()?;
            members.push(self.member(ext)?);
        }
        self.expect_punct(';')?;
        Ok(Definition::Interface(Interface {
            kind,
            name,
            inherits,
            members,
            partial,
            ext_attrs,
        }))
    }

    fn member(&mut self, ext_attrs: Vec<ExtAttr>) -> PResult<Member> {
        if self.eat_word("const") {
            let ty = self.ty()?;
            let name = self.ident()?;
            self.expect_punct('=')?;
            let value = self.default_value()?;
            self.expect_punct(';')?;
            return Ok(Member::Const {
                name,
                ty,
                value,
                ext_attrs,
            });
        }
        if self.eat_word("constructor") {
            self.expect_punct('(')?;
            let args = self.arguments()?;
            self.expect_punct(')')?;
            self.expect_punct(';')?;
            return Ok(Member::Constructor { args, ext_attrs });
        }
        if self.is_word("stringifier") && self.peek_at(1) == Some(&Tok::Punct(';')) {
            self.pos += 2;
            return Ok(Member::Stringifier);
        }
        let is_async = self.is_word("async")
            && matches!(self.peek_at(1), Some(Tok::Ident(s)) if s == "iterable");
        if is_async {
            self.pos += 1;
        }
        if self.eat_word("iterable") {
            self.expect_punct('<')?;
            let first = self.ty()?;
            let second = if self.eat_punct(',') {
                Some(self.ty()?)
            } else {
                None
            };
            self.expect_punct('>')?;
            if self.eat_punct('(') {
                self.arguments()?;
                self.expect_punct(')')?;
            }
            self.expect_punct(';')?;
            let (key, value) = match second {
                Some(v) => (Some(first), v),
                None => (None, first),
            };
            return Ok(Member::Iterable {
                key,
                value,
                is_async,
            });
        }
        let readonly_like = self.is_word("readonly")
            && matches!(self.peek_at(1), Some(Tok::Ident(s)) if s == "maplike" || s == "setlike");
        let readonly = readonly_like && self.eat_word("readonly");
        if self.eat_word("maplike") {
            self.expect_punct('<')?;
            let key = self.ty()?;
            self.expect_punct(',')?;
            let value = self.ty()?;
            self.expect_punct('>')?;
            self.expect_punct(';')?;
            return Ok(Member::Maplike {
                readonly,
                key,
                value,
            });
        }
        if self.eat_word("setlike") {
            self.expect_punct('<')?;
            let value = self.ty()?;
            self.expect_punct('>')?;
            self.expect_punct(';')?;
            return Ok(Member::Setlike { readonly, value });
        }
        let mut is_static = false;
        let mut stringifier = false;
        let mut inherit = false;
        let mut readonly = false;
        let mut specials = Vec::new();
        loop {
            if self.eat_word("static") {
                is_static = true;
            } else if self.eat_word("stringifier") {
                stringifier = true;
            } else if self.is_word("inherit")
                && matches!(self.peek_at(1), Some(Tok::Ident(s)) if s == "attribute" || s == "readonly")
            {
                self.pos += 1;
                inherit = true;
            } else if self.is_word("readonly")
                && matches!(self.peek_at(1), Some(Tok::Ident(s)) if s == "attribute")
            {
                self.pos += 1;
                readonly = true;
            } else if self.eat_word("getter") {
                specials.push(Special::Getter);
            } else if self.eat_word("setter") {
                specials.push(Special::Setter);
            } else if self.eat_word("deleter") {
                specials.push(Special::Deleter);
            } else {
                break;
            }
        }
        if self.eat_word("attribute") {
            let ty = self.ty()?;
            let name = self.ident()?;
            self.expect_punct(';')?;
            return Ok(Member::Attribute(Attribute {
                name,
                ty,
                readonly,
                is_static,
                stringifier,
                inherit,
                ext_attrs,
            }));
        }
        let ret = self.ty()?;
        let name = match self.peek() {
            Some(Tok::Ident(_)) => Some(self.ident()?),
            _ => None,
        };
        self.expect_punct('(')?;
        let args = self.arguments()?;
        self.expect_punct(')')?;
        self.expect_punct(';')?;
        Ok(Member::Operation(Operation {
            name,
            ret,
            args,
            specials,
            is_static,
            stringifier,
            ext_attrs,
        }))
    }

    fn dictionary(&mut self, partial: bool, ext_attrs: Vec<ExtAttr>) -> PResult<Definition> {
        let name = self.ident()?;
        let inherits = if self.eat_punct(':') {
            Some(self.ident()?)
        } else {
            None
        };
        self.expect_punct('{')?;
        let mut members = Vec::new();
        while !self.eat_punct('}') {
            let ext = self.ext_attrs()?;
            let required = self.eat_word("required");
            let ty = self.ty()?;
            let mname = self.ident()?;
            let default = if self.eat_punct('=') {
                Some(self.default_value()?)
            } else {
                None
            };
            self.expect_punct(';')?;
            members.push(DictionaryMember {
                name: mname,
                ty,
                required,
                default,
                ext_attrs: ext,
            });
        }
        self.expect_punct(';')?;
        Ok(Definition::Dictionary(Dictionary {
            name,
            inherits,
            members,
            partial,
            ext_attrs,
        }))
    }

    fn arguments(&mut self) -> PResult<Vec<Argument>> {
        let mut out = Vec::new();
        while !self.is_punct(')') {
            let ext_attrs = self.ext_attrs()?;
            let optional = self.eat_word("optional");
            let mut ty = self.ty()?;
            // Extended attributes before an argument's type apply to the type
            // when they are type annotations.
            for a in &ext_attrs {
                if matches!(
                    a.name.as_str(),
                    "EnforceRange" | "Clamp" | "LegacyNullToEmptyString" | "AllowShared"
                ) {
                    ty.ext_attrs.push(a.clone());
                }
            }
            let variadic = self.peek() == Some(&Tok::Ellipsis);
            if variadic {
                self.pos += 1;
            }
            let name = self.ident()?;
            let default = if self.eat_punct('=') {
                Some(self.default_value()?)
            } else {
                None
            };
            out.push(Argument {
                name,
                ty,
                optional,
                variadic,
                default,
                ext_attrs,
            });
            if !self.eat_punct(',') {
                break;
            }
        }
        Ok(out)
    }

    fn default_value(&mut self) -> PResult<DefaultValue> {
        if self.eat_punct('[') {
            self.expect_punct(']')?;
            return Ok(DefaultValue::EmptySequence);
        }
        if self.eat_punct('{') {
            self.expect_punct('}')?;
            return Ok(DefaultValue::EmptyDictionary);
        }
        if self.eat_punct('-') {
            self.expect_word("Infinity")?;
            return Ok(DefaultValue::Float(f64::NEG_INFINITY));
        }
        match self.next() {
            Some(Tok::Ident(w)) => match w.as_str() {
                "true" => Ok(DefaultValue::Bool(true)),
                "false" => Ok(DefaultValue::Bool(false)),
                "null" => Ok(DefaultValue::Null),
                "undefined" => Ok(DefaultValue::Undefined),
                "Infinity" => Ok(DefaultValue::Float(f64::INFINITY)),
                "NaN" => Ok(DefaultValue::Float(f64::NAN)),
                _ => {
                    self.pos -= 1;
                    self.err("expected a default value")
                }
            },
            Some(Tok::Int(i)) => Ok(DefaultValue::Integer(i)),
            Some(Tok::Float(f)) => Ok(DefaultValue::Float(f)),
            Some(Tok::Str(s)) => Ok(DefaultValue::String(s)),
            _ => {
                self.pos -= 1;
                self.err("expected a default value")
            }
        }
    }

    fn ext_attrs(&mut self) -> PResult<Vec<ExtAttr>> {
        let mut out = Vec::new();
        if !self.eat_punct('[') {
            return Ok(out);
        }
        loop {
            if self.eat_punct(']') {
                break;
            }
            let name = self.ident()?;
            let value = if self.eat_punct('=') {
                if self.eat_punct('(') {
                    let mut list = Vec::new();
                    while !self.eat_punct(')') {
                        match self.next() {
                            Some(Tok::Ident(s) | Tok::Str(s)) => list.push(s),
                            Some(Tok::Int(i)) => list.push(i.to_string()),
                            Some(Tok::Float(f)) => list.push(f.to_string()),
                            _ => return self.err("expected an identifier list"),
                        }
                        self.eat_punct(',');
                    }
                    ExtAttrValue::IdentList(list)
                } else if self.eat_punct('*') {
                    ExtAttrValue::Wildcard
                } else {
                    match self.next() {
                        Some(Tok::Ident(v)) => {
                            if self.eat_punct('(') {
                                let args = self.arguments()?;
                                self.expect_punct(')')?;
                                ExtAttrValue::NamedArgList(v, args)
                            } else {
                                ExtAttrValue::Ident(v)
                            }
                        }
                        Some(Tok::Str(s)) => ExtAttrValue::String(s),
                        Some(Tok::Int(i)) => ExtAttrValue::Literal(i.to_string()),
                        Some(Tok::Float(f)) => ExtAttrValue::Literal(f.to_string()),
                        _ => return self.err("expected an extended attribute value"),
                    }
                }
            } else if self.eat_punct('(') {
                let args = self.arguments()?;
                self.expect_punct(')')?;
                ExtAttrValue::ArgList(args)
            } else {
                ExtAttrValue::None
            };
            out.push(ExtAttr { name, value });
            if !self.eat_punct(',') {
                self.expect_punct(']')?;
                break;
            }
        }
        Ok(out)
    }

    fn ty(&mut self) -> PResult<Type> {
        let ext_attrs = self.ext_attrs()?;
        let mut t = if self.eat_punct('(') {
            let mut members = vec![self.ty()?];
            while self.eat_word("or") {
                members.push(self.ty()?);
            }
            self.expect_punct(')')?;
            Type::new(TypeKind::Union(members))
        } else {
            Type::new(self.single_type()?)
        };
        t.ext_attrs = ext_attrs;
        if self.eat_punct('?') {
            t.nullable = true;
        }
        Ok(t)
    }

    fn generic1(&mut self) -> PResult<Box<Type>> {
        self.expect_punct('<')?;
        let t = self.ty()?;
        self.expect_punct('>')?;
        Ok(Box::new(t))
    }

    fn single_type(&mut self) -> PResult<TypeKind> {
        let w = self.ident()?;
        Ok(match w.as_str() {
            "any" => TypeKind::Any,
            "undefined" | "void" => TypeKind::Undefined,
            "boolean" => TypeKind::Boolean,
            "byte" => TypeKind::Integer(IntKind::Byte),
            "octet" => TypeKind::Integer(IntKind::Octet),
            "short" => TypeKind::Integer(IntKind::Short),
            "long" => {
                if self.eat_word("long") {
                    TypeKind::Integer(IntKind::LongLong)
                } else {
                    TypeKind::Integer(IntKind::Long)
                }
            }
            "unsigned" => {
                if self.eat_word("short") {
                    TypeKind::Integer(IntKind::UnsignedShort)
                } else {
                    self.expect_word("long")?;
                    if self.eat_word("long") {
                        TypeKind::Integer(IntKind::UnsignedLongLong)
                    } else {
                        TypeKind::Integer(IntKind::UnsignedLong)
                    }
                }
            }
            "unrestricted" => {
                let double = if self.eat_word("double") {
                    true
                } else {
                    self.expect_word("float")?;
                    false
                };
                TypeKind::Float {
                    unrestricted: true,
                    double,
                }
            }
            "float" => TypeKind::Float {
                unrestricted: false,
                double: false,
            },
            "double" => TypeKind::Float {
                unrestricted: false,
                double: true,
            },
            "bigint" => TypeKind::BigInt,
            "DOMString" => TypeKind::DomString,
            "ByteString" => TypeKind::ByteString,
            "USVString" => TypeKind::UsvString,
            "object" => TypeKind::Object,
            "symbol" => TypeKind::Symbol,
            "sequence" => TypeKind::Sequence(self.generic1()?),
            "FrozenArray" => TypeKind::FrozenArray(self.generic1()?),
            "ObservableArray" => TypeKind::ObservableArray(self.generic1()?),
            "Promise" => TypeKind::Promise(self.generic1()?),
            "record" => {
                self.expect_punct('<')?;
                let k = self.ty()?;
                self.expect_punct(',')?;
                let v = self.ty()?;
                self.expect_punct('>')?;
                TypeKind::Record(Box::new(k), Box::new(v))
            }
            _ => TypeKind::Named(w),
        })
    }
}

/// Parses WebIDL source text into definitions.
pub fn parse(src: &str) -> Result<Vec<Definition>, ParseError> {
    let toks = lex(src)?;
    let mut p = Parser { toks, pos: 0 };
    p.definitions()
}
