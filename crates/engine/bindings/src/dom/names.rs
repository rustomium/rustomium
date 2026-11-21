//! Name validation for elements, attributes, doctypes and processing
//! instructions.
//!
//! <https://dom.spec.whatwg.org/#namespaces>

use rustomium_dom::Namespace;

use crate::rt::{self, JsResult, Vm};

fn is_ascii_ws(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' ')
}

/// A valid namespace prefix.
pub fn valid_namespace_prefix(s: &str) -> bool {
    !s.is_empty()
        && !s
            .chars()
            .any(|c| is_ascii_ws(c) || matches!(c, '\0' | '/' | '>'))
}

/// A valid attribute local name.
pub fn valid_attribute_local_name(s: &str) -> bool {
    !s.is_empty()
        && !s
            .chars()
            .any(|c| is_ascii_ws(c) || matches!(c, '\0' | '/' | '=' | '>'))
}

/// A valid element local name.
pub fn valid_element_local_name(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first.is_ascii_alphabetic() {
        return !s
            .chars()
            .any(|c| is_ascii_ws(c) || matches!(c, '\0' | '/' | '>'));
    }
    if !(first == ':' || first == '_' || first as u32 >= 0x80) {
        return false;
    }
    chars.all(|c| {
        c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | ':' | '_') || c as u32 >= 0x80
    })
}

/// A valid doctype name.
pub fn valid_doctype_name(s: &str) -> bool {
    !s.chars().any(|c| is_ascii_ws(c) || matches!(c, '\0' | '>'))
}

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

/// The XML `Name` production.
pub fn is_xml_name(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(is_name_start) && chars.all(is_name_char)
}

/// Whether the name is for an element or an attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameContext {
    /// An element.
    Element,
    /// An attribute.
    Attribute,
}

/// "Validate and extract" a namespace and qualified name.
///
/// <https://dom.spec.whatwg.org/#validate-and-extract>
pub fn validate_and_extract(
    vm: &mut Vm,
    namespace: Option<String>,
    qualified_name: &str,
    context: NameContext,
) -> JsResult<(Option<Namespace>, Option<String>, String)> {
    let namespace = namespace.filter(|n| !n.is_empty());
    let (prefix, local) = match qualified_name.split_once(':') {
        Some((p, l)) => (Some(p.to_owned()), l.to_owned()),
        None => (None, qualified_name.to_owned()),
    };
    if let Some(p) = &prefix
        && !valid_namespace_prefix(p)
    {
        return Err(rt::dom_exception(
            vm,
            "InvalidCharacterError",
            "The qualified name has an invalid prefix.",
        ));
    }
    let local_ok = match context {
        NameContext::Attribute => valid_attribute_local_name(&local),
        NameContext::Element => valid_element_local_name(&local),
    };
    if !local_ok {
        return Err(rt::dom_exception(
            vm,
            "InvalidCharacterError",
            "The qualified name has an invalid local name.",
        ));
    }
    let xml = Namespace::Xml.url();
    let xmlns = Namespace::Xmlns.url();
    let bad = (prefix.is_some() && namespace.is_none())
        || (prefix.as_deref() == Some("xml") && namespace.as_deref() != Some(xml))
        || ((qualified_name == "xmlns" || prefix.as_deref() == Some("xmlns"))
            && namespace.as_deref() != Some(xmlns))
        || (namespace.as_deref() == Some(xmlns)
            && qualified_name != "xmlns"
            && prefix.as_deref() != Some("xmlns"));
    if bad {
        return Err(rt::dom_exception(
            vm,
            "NamespaceError",
            "The namespace and qualified name are inconsistent.",
        ));
    }
    Ok((namespace.map(|n| Namespace::from_url(&n)), prefix, local))
}
