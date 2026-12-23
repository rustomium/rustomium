//! Structured field values for HTTP (RFC 9651): dictionaries, which every
//! header here is, with their inner lists, items and parameters.

use std::fmt::Write as _;

/// A bare item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    /// An integer.
    Integer(i64),
    /// A decimal, in thousandths.
    Decimal(i64),
    /// A string (ASCII).
    String(String),
    /// A token.
    Token(String),
    /// A byte sequence.
    Bytes(Vec<u8>),
    /// A boolean.
    Boolean(bool),
    /// A date, in seconds since the Unix epoch.
    Date(i64),
    /// A display string (Unicode).
    Display(String),
}

/// Parameters, in order, each name once.
pub type Params = Vec<(String, Item)>;

/// The value of a dictionary member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Member {
    /// An item with its parameters.
    Item(Item, Params),
    /// An inner list: items with their parameters, and the list's own.
    List(Vec<(Item, Params)>, Params),
}

/// A dictionary, in order, each key once.
pub type Dictionary = Vec<(String, Member)>;

/// Looks up a dictionary member or a parameter.
pub fn get<'a, T>(entries: &'a [(String, T)], name: &str) -> Option<&'a T> {
    entries.iter().find(|(k, _)| k == name).map(|(_, v)| v)
}

/// Adds an entry; a later one with the same name replaces the value.
fn insert<T>(entries: &mut Vec<(String, T)>, name: String, value: T) {
    match entries.iter_mut().find(|(k, _)| *k == name) {
        Some((_, v)) => *v = value,
        None => entries.push((name, value)),
    }
}

/// Parses a dictionary (the lines of the header joined with commas);
/// `None` if it is malformed: the whole header is ignored then.
pub fn parse_dictionary(value: &str) -> Option<Dictionary> {
    let mut p = Parser {
        rest: value.as_bytes(),
    };
    p.skip(b" ");
    let mut out = Dictionary::new();
    while !p.rest.is_empty() {
        let key = p.key()?;
        let member = if p.eat(b'=') {
            p.member()?
        } else {
            Member::Item(Item::Boolean(true), p.params()?)
        };
        insert(&mut out, key, member);
        p.skip(b" \t");
        if p.rest.is_empty() {
            return Some(out);
        }
        if !p.eat(b',') {
            return None;
        }
        p.skip(b" \t");
        if p.rest.is_empty() {
            return None;
        }
    }
    Some(out)
}

struct Parser<'a> {
    rest: &'a [u8],
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.rest.first().copied()
    }

    fn next(&mut self) -> Option<u8> {
        let (first, rest) = self.rest.split_first()?;
        self.rest = rest;
        Some(*first)
    }

    fn eat(&mut self, b: u8) -> bool {
        let found = self.peek() == Some(b);
        if found {
            self.rest = &self.rest[1..];
        }
        found
    }

    fn skip(&mut self, set: &[u8]) {
        self.take(|b| set.contains(&b));
    }

    fn take(&mut self, accept: impl Fn(u8) -> bool) -> String {
        let n = self
            .rest
            .iter()
            .position(|b| !accept(*b))
            .unwrap_or(self.rest.len());
        let (taken, rest) = self.rest.split_at(n);
        self.rest = rest;
        taken.iter().map(|b| char::from(*b)).collect()
    }

    fn key(&mut self) -> Option<String> {
        self.peek()
            .filter(|b| b.is_ascii_lowercase() || *b == b'*')?;
        Some(self.take(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.' | b'*')
        }))
    }

    fn member(&mut self) -> Option<Member> {
        if !self.eat(b'(') {
            let item = self.item()?;
            return Some(Member::Item(item, self.params()?));
        }
        let mut items = Vec::new();
        loop {
            self.skip(b" ");
            if self.eat(b')') {
                return Some(Member::List(items, self.params()?));
            }
            let item = self.item()?;
            items.push((item, self.params()?));
            if !matches!(self.peek()?, b' ' | b')') {
                return None;
            }
        }
    }

    fn params(&mut self) -> Option<Params> {
        let mut out = Params::new();
        while self.eat(b';') {
            self.skip(b" ");
            let key = self.key()?;
            let value = if self.eat(b'=') {
                self.item()?
            } else {
                Item::Boolean(true)
            };
            insert(&mut out, key, value);
        }
        Some(out)
    }

    fn item(&mut self) -> Option<Item> {
        match self.peek()? {
            b'-' | b'0'..=b'9' => self.number(),
            b'"' => {
                self.next();
                let mut out = String::new();
                loop {
                    match self.next()? {
                        b'"' => return Some(Item::String(out)),
                        b'\\' => match self.next()? {
                            b @ (b'"' | b'\\') => out.push(char::from(b)),
                            _ => return None,
                        },
                        b @ 0x20..=0x7e => out.push(char::from(b)),
                        _ => return None,
                    }
                }
            }
            b':' => {
                self.next();
                let text = self.take(|b| b != b':');
                // (base64url is not allowed here.)
                if !self.eat(b':') || text.contains(['-', '_']) {
                    return None;
                }
                crate::base64::decode(&text).map(Item::Bytes)
            }
            b'?' => {
                self.next();
                match self.next()? {
                    b'0' => Some(Item::Boolean(false)),
                    b'1' => Some(Item::Boolean(true)),
                    _ => None,
                }
            }
            b'@' => {
                self.next();
                match self.number()? {
                    Item::Integer(n) => Some(Item::Date(n)),
                    _ => None,
                }
            }
            b'%' => {
                self.next();
                self.display()
            }
            b if b.is_ascii_alphabetic() || b == b'*' => {
                Some(Item::Token(self.take(|b| {
                    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~:/".contains(&b)
                })))
            }
            _ => None,
        }
    }

    fn number(&mut self) -> Option<Item> {
        let negative = self.eat(b'-');
        let whole = self.take(|b| b.is_ascii_digit());
        if whole.is_empty() || whole.len() > 15 {
            return None;
        }
        let sign = if negative { -1 } else { 1 };
        let n: i64 = whole.parse().ok()?;
        if !self.eat(b'.') {
            return Some(Item::Integer(sign * n));
        }
        let fraction = self.take(|b| b.is_ascii_digit());
        if whole.len() > 12 || fraction.is_empty() || fraction.len() > 3 {
            return None;
        }
        let thousandths: i64 = format!("{fraction:0<3}").parse().ok()?;
        Some(Item::Decimal(sign * (n * 1000 + thousandths)))
    }

    fn display(&mut self) -> Option<Item> {
        if !self.eat(b'"') {
            return None;
        }
        let mut out = Vec::new();
        loop {
            match self.next()? {
                b'"' => return String::from_utf8(out).ok().map(Item::Display),
                b'%' => {
                    let mut digit = || match self.next()? {
                        b @ b'0'..=b'9' => Some(b - b'0'),
                        b @ b'a'..=b'f' => Some(b - b'a' + 10),
                        _ => None,
                    };
                    let high = digit()?;
                    out.push(high << 4 | digit()?);
                }
                b @ 0x20..=0x7e => out.push(b),
                _ => return None,
            }
        }
    }
}

/// Serializes a bare item.
pub fn serialize_item(item: &Item) -> String {
    match item {
        Item::Integer(n) => n.to_string(),
        Item::Decimal(n) => {
            let sign = if *n < 0 { "-" } else { "" };
            let n = n.unsigned_abs();
            let fraction = format!("{:03}", n % 1000);
            let digits = fraction.trim_end_matches('0');
            let digits = if digits.is_empty() { "0" } else { digits };
            format!("{sign}{}.{digits}", n / 1000)
        }
        Item::String(s) => format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")),
        Item::Token(t) => t.clone(),
        Item::Bytes(b) => format!(":{}:", crate::base64::encode(b)),
        Item::Boolean(b) => format!("?{}", u8::from(*b)),
        Item::Date(n) => format!("@{n}"),
        Item::Display(s) => {
            let mut out = String::from("%\"");
            for b in s.bytes() {
                if matches!(b, b'%' | b'"') || !(0x20..=0x7e).contains(&b) {
                    let _ = write!(out, "%{b:02x}");
                } else {
                    out.push(char::from(b));
                }
            }
            out.push('"');
            out
        }
    }
}

/// Serializes parameters (`;name=value…`).
pub fn serialize_params(params: &Params) -> String {
    let mut out = String::new();
    for (name, value) in params {
        out.push(';');
        out.push_str(name);
        if *value != Item::Boolean(true) {
            out.push('=');
            out.push_str(&serialize_item(value));
        }
    }
    out
}

/// Serializes the value of a dictionary member.
pub fn serialize_member(member: &Member) -> String {
    match member {
        Member::Item(item, params) => serialize_item(item) + &serialize_params(params),
        Member::List(items, params) => {
            let items: Vec<String> = items
                .iter()
                .map(|(i, p)| serialize_item(i) + &serialize_params(p))
                .collect();
            format!("({}){}", items.join(" "), serialize_params(params))
        }
    }
}

/// Serializes a dictionary.
pub fn serialize_dictionary(dictionary: &Dictionary) -> String {
    let members: Vec<String> = dictionary
        .iter()
        .map(|(key, member)| match member {
            Member::Item(Item::Boolean(true), params) => key.clone() + &serialize_params(params),
            member => format!("{key}={}", serialize_member(member)),
        })
        .collect();
    members.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictionaries_round_trip() {
        for text in [
            r#"sig=("unencoded-digest";sf "@path";req);keyid="a\"b=";tag="sri";unknown=1"#,
            "a=1, b=-2.5, c=?0, d, e;x=tok/en, f=:Zm9v:, g=@17, h=%\"f%c3%bc\", i=()",
            "",
        ] {
            let d = parse_dictionary(text).expect(text);
            assert_eq!(serialize_dictionary(&d), text);
        }
        // Optional white space, and a repeated key.
        let d = parse_dictionary(" a=1 ,\tb=(x  y ), a=3 ").expect("parses");
        assert_eq!(serialize_dictionary(&d), "a=3, b=(x y)");
    }

    #[test]
    fn malformed_dictionaries_are_refused() {
        for bad in [
            "a=",
            "a=1,",
            "a=(x",
            "a=(x,y)",
            "a=('x')",
            "A=1",
            "a=1 b=2",
            "a=\"x",
            "a=:Zm9v",
            "a=:Zm_v:",
            "a=1.",
            "a=1.2345",
            "a=1234567890123456",
            "a=?2",
            "a=\"\u{e9}\"",
            ",",
            "a=%\"%C3\"",
            "a=@1.5",
        ] {
            assert_eq!(parse_dictionary(bad), None, "{bad}");
        }
    }
}
