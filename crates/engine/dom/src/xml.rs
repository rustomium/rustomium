//! A small, non-validating XML 1.0 parser with namespaces, for XML
//! documents (`DOMParser`, XHTML/SVG documents).
//!
//! Supported: elements, attributes, namespace declarations, character and
//! predefined entity references, entities declared in the internal DTD
//! subset (simple internal general entities), comments, processing
//! instructions, CDATA sections (as text) and the doctype. Well-formedness
//! errors produce a Gecko-style `<parsererror>` document, as browsers do.
//!
//! <https://www.w3.org/TR/xml/>

use std::collections::HashMap;

use crate::node::{Attribute, Dom, Namespace, NodeId};

/// The namespace of `parsererror` documents.
pub const PARSER_ERROR_NAMESPACE: &str = "http://www.mozilla.org/newlayout/xml/parsererror.xml";

struct Parser<'a> {
    s: &'a str,
    i: usize,
    entities: HashMap<String, String>,
}

type R<T> = Result<T, String>;

fn is_name_start(c: char) -> bool {
    matches!(c, ':' | 'A'..='Z' | '_' | 'a'..='z'
        | '\u{C0}'..='\u{D6}' | '\u{D8}'..='\u{F6}' | '\u{F8}'..='\u{2FF}'
        | '\u{370}'..='\u{37D}' | '\u{37F}'..='\u{1FFF}' | '\u{200C}'..='\u{200D}'
        | '\u{2070}'..='\u{218F}' | '\u{2C00}'..='\u{2FEF}' | '\u{3001}'..='\u{D7FF}'
        | '\u{F900}'..='\u{FDCF}' | '\u{FDF0}'..='\u{FFFD}' | '\u{10000}'..='\u{EFFFF}')
}

fn is_name_char(c: char) -> bool {
    is_name_start(c)
        || matches!(c, '-' | '.' | '0'..='9' | '\u{B7}' | '\u{300}'..='\u{36F}' | '\u{203F}'..='\u{2040}')
}

fn is_ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

impl Parser<'_> {
    fn rest(&self) -> &str {
        &self.s[self.i..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn eat(&mut self, p: &str) -> bool {
        if self.rest().starts_with(p) {
            self.i += p.len();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, p: &str) -> R<()> {
        if self.eat(p) {
            Ok(())
        } else {
            Err(format!("expected '{p}' at offset {}", self.i))
        }
    }

    fn skip_ws(&mut self) -> bool {
        let start = self.i;
        while let Some(c) = self.peek() {
            if !is_ws(c) {
                break;
            }
            self.i += c.len_utf8();
        }
        self.i > start
    }

    fn name(&mut self) -> R<String> {
        let start = self.i;
        match self.peek() {
            Some(c) if is_name_start(c) => self.i += c.len_utf8(),
            _ => return Err(format!("expected a name at offset {}", self.i)),
        }
        while let Some(c) = self.peek() {
            if !is_name_char(c) {
                break;
            }
            self.i += c.len_utf8();
        }
        Ok(self.s[start..self.i].to_owned())
    }

    fn until(&mut self, end: &str) -> R<String> {
        match self.rest().find(end) {
            Some(n) => {
                let t = self.s[self.i..self.i + n].to_owned();
                self.i += n + end.len();
                Ok(t)
            }
            None => Err(format!("unterminated construct, expected '{end}'")),
        }
    }

    fn reference(&mut self, out: &mut String) -> R<()> {
        let body = self.until(";")?;
        if let Some(num) = body.strip_prefix('#') {
            let n = match num.strip_prefix('x') {
                Some(h) => u32::from_str_radix(h, 16).map_err(|_| "bad character reference")?,
                None => num.parse::<u32>().map_err(|_| "bad character reference")?,
            };
            let c = char::from_u32(n).ok_or("bad character reference")?;
            out.push(c);
            return Ok(());
        }
        match body.as_str() {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            name => match self.entities.get(name) {
                Some(v) => out.push_str(v),
                None => return Err(format!("undefined entity '{name}'")),
            },
        }
        Ok(())
    }

    fn attr_value(&mut self) -> R<String> {
        let q = match self.peek() {
            Some(c @ ('"' | '\'')) => c,
            _ => return Err("expected a quoted attribute value".into()),
        };
        self.i += 1;
        let mut out = String::new();
        loop {
            let c = self.peek().ok_or("unterminated attribute value")?;
            self.i += c.len_utf8();
            match c {
                c if c == q => return Ok(out),
                '<' => return Err("'<' in attribute value".into()),
                '&' => self.reference(&mut out)?,
                '\t' | '\n' | '\r' => out.push(' '),
                c => out.push(c),
            }
        }
    }

    fn doctype(&mut self) -> R<(String, String, String)> {
        self.skip_ws();
        let name = self.name()?;
        self.skip_ws();
        let (mut public, mut system) = (String::new(), String::new());
        if self.eat("PUBLIC") {
            self.skip_ws();
            public = self.literal()?;
            self.skip_ws();
            if matches!(self.peek(), Some('"' | '\'')) {
                system = self.literal()?;
            }
        } else if self.eat("SYSTEM") {
            self.skip_ws();
            system = self.literal()?;
        }
        self.skip_ws();
        if self.eat("[") {
            let subset = self.until("]")?;
            self.internal_subset(&subset);
            self.skip_ws();
        }
        self.expect(">")?;
        Ok((name, public, system))
    }

    fn literal(&mut self) -> R<String> {
        let q = match self.peek() {
            Some(c @ ('"' | '\'')) => c,
            _ => return Err("expected a literal".into()),
        };
        self.i += 1;
        self.until(&q.to_string())
    }

    fn internal_subset(&mut self, subset: &str) {
        let mut rest = subset;
        while let Some(pos) = rest.find("<!ENTITY") {
            rest = &rest[pos + 8..];
            let mut p = Parser {
                s: rest,
                i: 0,
                entities: HashMap::new(),
            };
            p.skip_ws();
            if p.eat("%") {
                continue;
            }
            let Ok(name) = p.name() else { continue };
            p.skip_ws();
            if let Ok(v) = p.literal() {
                self.entities.entry(name).or_insert(v);
            }
        }
    }
}

struct Scope {
    prefixes: Vec<(Option<String>, Option<String>)>,
}

fn resolve(scopes: &[Scope], prefix: Option<&str>) -> Option<Option<String>> {
    match prefix {
        Some("xml") => return Some(Some(Namespace::Xml.url().to_owned())),
        Some("xmlns") => return Some(Some(Namespace::Xmlns.url().to_owned())),
        _ => {}
    }
    for s in scopes.iter().rev() {
        for (p, ns) in s.prefixes.iter().rev() {
            if p.as_deref() == prefix {
                return Some(ns.clone());
            }
        }
    }
    if prefix.is_none() { Some(None) } else { None }
}

fn split(q: &str) -> (Option<&str>, &str) {
    match q.split_once(':') {
        Some((p, l)) if !p.is_empty() && !l.is_empty() => (Some(p), l),
        _ => (None, q),
    }
}

fn parse_into(dom: &mut Dom, doc: NodeId, input: &str) -> R<()> {
    let mut p = Parser {
        s: input,
        i: 0,
        entities: HashMap::new(),
    };
    p.eat("\u{FEFF}");
    if p.rest().starts_with("<?xml") && p.rest()[5..].starts_with(|c: char| is_ws(c) || c == '?') {
        p.until("?>")?;
    }
    let mut stack: Vec<(NodeId, String)> = Vec::new();
    let mut scopes: Vec<Scope> = Vec::new();
    let mut seen_root = false;
    let mut text = String::new();
    loop {
        let parent = stack.last().map_or(doc, |(n, _)| *n);
        if p.i >= input.len() {
            break;
        }
        if !p.rest().starts_with('<') {
            // Character data.
            text.clear();
            while let Some(c) = p.peek() {
                if c == '<' {
                    break;
                }
                p.i += c.len_utf8();
                if c == '&' {
                    p.reference(&mut text)?;
                } else if c == '\r' {
                    if p.peek() != Some('\n') {
                        text.push('\n');
                    }
                } else {
                    text.push(c);
                }
            }
            if stack.is_empty() {
                if !text.chars().all(is_ws) {
                    return Err("text outside the document element".into());
                }
                continue;
            }
            append_text(dom, doc, parent, &text);
            continue;
        }
        if p.eat("<!--") {
            let c = p.until("-->")?;
            let n = dom.create_comment(doc, &c);
            dom.link_before(n, parent, None);
        } else if p.eat("<![CDATA[") {
            if stack.is_empty() {
                return Err("CDATA outside the document element".into());
            }
            let c = p.until("]]>")?;
            append_text(dom, doc, parent, &c);
        } else if p.eat("<!DOCTYPE") {
            if seen_root || !stack.is_empty() {
                return Err("misplaced doctype".into());
            }
            let (name, public, system) = p.doctype()?;
            let n = dom.create_document_type(doc, &name, &public, &system);
            dom.link_before(n, doc, None);
        } else if p.eat("<?") {
            let target = p.name()?;
            if target.eq_ignore_ascii_case("xml") {
                return Err("misplaced XML declaration".into());
            }
            let data = if p.skip_ws() {
                p.until("?>")?
            } else {
                p.expect("?>")?;
                String::new()
            };
            let n = dom.create_processing_instruction(doc, &target, &data);
            dom.link_before(n, parent, None);
        } else if p.eat("</") {
            let name = p.name()?;
            p.skip_ws();
            p.expect(">")?;
            match stack.pop() {
                Some((_, open)) if open == name => {
                    scopes.pop();
                }
                _ => return Err(format!("mismatched end tag </{name}>")),
            }
        } else {
            p.expect("<")?;
            let qname = p.name()?;
            let mut raw_attrs: Vec<(String, String)> = Vec::new();
            loop {
                let had_ws = p.skip_ws();
                if p.eat("/>") || p.rest().starts_with('>') {
                    break;
                }
                if !had_ws {
                    return Err("expected whitespace between attributes".into());
                }
                let an = p.name()?;
                p.skip_ws();
                p.expect("=")?;
                p.skip_ws();
                let v = p.attr_value()?;
                if raw_attrs.iter().any(|(n, _)| *n == an) {
                    return Err(format!("duplicate attribute '{an}'"));
                }
                raw_attrs.push((an, v));
            }
            let empty = p.s[..p.i].ends_with("/>");
            if !empty {
                p.expect(">")?;
            }
            if stack.is_empty() && seen_root {
                return Err("more than one document element".into());
            }
            seen_root = true;
            let mut scope = Scope {
                prefixes: Vec::new(),
            };
            for (n, v) in &raw_attrs {
                if n == "xmlns" {
                    scope
                        .prefixes
                        .push((None, (!v.is_empty()).then(|| v.clone())));
                } else if let Some(pfx) = n.strip_prefix("xmlns:") {
                    if v.is_empty() {
                        return Err("empty namespace for a prefix".into());
                    }
                    scope.prefixes.push((Some(pfx.to_owned()), Some(v.clone())));
                }
            }
            scopes.push(scope);
            let (prefix, local) = split(&qname);
            let ns = resolve(&scopes, prefix).ok_or(format!("unbound prefix in <{qname}>"))?;
            let mut attrs = Vec::with_capacity(raw_attrs.len());
            for (n, v) in raw_attrs {
                let (ap, al) = split(&n);
                let ans = if n == "xmlns" {
                    Some(Namespace::Xmlns.url().to_owned())
                } else if ap.is_some() {
                    resolve(&scopes, ap).ok_or(format!("unbound prefix in attribute {n}"))?
                } else {
                    None
                };
                attrs.push(Attribute {
                    namespace: ans.map(|u| Namespace::from_url(&u)),
                    prefix: ap.map(Into::into),
                    local_name: al.into(),
                    value: v,
                });
            }
            let el = dom.create_element(
                doc,
                ns.map(|u| Namespace::from_url(&u)),
                prefix,
                local,
                attrs,
            );
            dom.link_before(el, parent, None);
            if empty {
                scopes.pop();
            } else {
                stack.push((el, qname));
            }
        }
    }
    if !stack.is_empty() {
        return Err("unclosed element".into());
    }
    if !seen_root {
        return Err("no document element".into());
    }
    Ok(())
}

fn append_text(dom: &mut Dom, doc: NodeId, parent: NodeId, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = dom.last_child(parent)
        && let Some(s) = match dom.data_mut(last) {
            crate::NodeData::Text(s) => Some(s),
            _ => None,
        }
    {
        s.push_str(text);
        return;
    }
    let n = dom.create_text(doc, text);
    dom.link_before(n, parent, None);
}

/// Parses `input` as an XML document with content type `content_type`.
/// Returns the document and the error message, if the input was not
/// well-formed (the document then holds a `parsererror` element).
pub fn parse_xml_document(
    dom: &mut Dom,
    input: &str,
    content_type: &str,
) -> (NodeId, Option<String>) {
    parse_xml(dom, input, content_type, None)
}

/// [`parse_xml_document`] for input cut short by a fatal error found before
/// parsing (bytes that cannot be decoded, XML 1.0 section 4.3.3): what
/// precedes it is parsed, then `error` is reported like a well-formedness
/// error.
pub fn parse_xml_document_with_error(
    dom: &mut Dom,
    input: &str,
    content_type: &str,
    error: &str,
) -> (NodeId, Option<String>) {
    parse_xml(dom, input, content_type, Some(error))
}

fn parse_xml(
    dom: &mut Dom,
    input: &str,
    content_type: &str,
    error: Option<&str>,
) -> (NodeId, Option<String>) {
    let doc = dom.create_document();
    if let Some(d) = dom.document_data_mut(doc) {
        d.xml = true;
        d.content_type = Some(content_type.into());
        d.xml_document_interface = true;
    }
    let result = match (parse_into(dom, doc, input), error) {
        (Err(e), _) => Err(e),
        (Ok(()), Some(e)) => Err(e.to_owned()),
        (Ok(()), None) => Ok(()),
    };
    match result {
        Ok(()) => (doc, None),
        Err(e) => {
            // Like Blink: keep what was parsed and add a parsererror
            // element (as the document element, or first in it).
            let existing_root = dom.document_element(doc);
            let root = dom.create_element(
                doc,
                Some(Namespace::from_url(PARSER_ERROR_NAMESPACE)),
                None,
                "parsererror",
                Vec::new(),
            );
            match existing_root {
                Some(r) => {
                    let first = dom.first_child(r);
                    dom.link_before(root, r, first);
                }
                None => dom.link_before(root, doc, None),
            }
            let t = dom.create_text(doc, &format!("XML Parsing Error: {e}"));
            dom.link_before(t, root, None);
            (doc, Some(e))
        }
    }
}
