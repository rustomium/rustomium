//! The parsed inline style of an element: its `style` attribute as the
//! CSSOM (`element.style`) and the cascade see it.
//!
//! The CSSOM keeps an [`InlineStyle`] with the element in the DOM
//! ([`Dom::set_inline_style`]): the declarations in order with their
//! values as serialized and their priorities, and the declaration block
//! the cascade applies. A setter (`el.style.transform = …`) parses only
//! the value it writes ([`crate::stylesheet::parse_inline_declaration`]),
//! changes the declarations, and writes the `style` attribute from them
//! (with its mutation records); style resolution then takes the block
//! instead of parsing the attribute, as long as the attribute's value is
//! the text the block was built for ([`InlineStyle::block_for`]). A
//! `setAttribute('style', …)` (or any other change of the attribute)
//! makes the kept style stale: the attribute is parsed again.
//!
//! The block is the one parsing the attribute gives
//! ([`DeclarationBlock::parse_style_attribute`]): built from the
//! declarations one by one only when the text splits into exactly them
//! the way that parse splits it, else parsed from the text.

use std::any::Any;
use std::sync::{Arc, OnceLock};

use rustomium_dom::{Dom, NodeId};

use crate::properties::{Declaration, DeclarationBlock};

/// The parsed `style` attribute of an element.
#[derive(Debug, Clone, Default)]
pub struct InlineStyle {
    /// The attribute value this is the parse of.
    text: String,
    /// The declarations as the CSSOM sees them, in order.
    pub decls: Vec<InlineDeclaration>,
    /// How the cascade gets the declaration block of `text`.
    source: Source,
    /// That block, once asked for.
    block: OnceLock<Arc<DeclarationBlock>>,
}

/// Where the declaration block of an [`InlineStyle`] comes from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Source {
    /// Not known: the cascade parses the attribute.
    #[default]
    Attribute,
    /// The declarations' parses, in order.
    Parts,
    /// The text, parsed whole.
    Text,
}

/// One declaration of an inline style.
#[derive(Debug, Clone, PartialEq)]
pub struct InlineDeclaration {
    /// The property name (lowercase; custom properties as written).
    pub name: String,
    /// The value, as serialized.
    pub value: String,
    /// `!important`.
    pub important: bool,
    /// What the declaration parses to, once known (`None`: not parsed yet,
    /// or since changed).
    pub parsed: Option<Arc<[Declaration]>>,
}

impl InlineDeclaration {
    /// A declaration not parsed yet.
    pub fn new(name: String, value: String, important: bool) -> Self {
        Self {
            name,
            value,
            important,
            parsed: None,
        }
    }

    /// Whether `c` (a trimmed declaration of a plain list) is this
    /// declaration as [`serialize`] writes it.
    fn is_chunk(&self, c: &str) -> bool {
        let rest = c
            .strip_prefix(self.name.as_str())
            .and_then(|r| r.strip_prefix(": "))
            .and_then(|r| r.strip_prefix(self.value.as_str()));
        match rest {
            Some("") => !self.important,
            Some(" !important") => self.important,
            _ => false,
        }
    }
}

/// The text of declaration `name: value` (with ` !important` if
/// `important`) as [`serialize`] writes it, without the `;`.
pub fn chunk(name: &str, value: &str, important: bool) -> String {
    let mut out = String::with_capacity(name.len() + value.len() + 13);
    out.push_str(name);
    out.push_str(": ");
    out.push_str(value);
    if important {
        out.push_str(" !important");
    }
    out
}

/// What one declaration's text (see [`chunk`]) parses to in a `style`
/// attribute.
pub(crate) fn parse_chunk(chunk: &str) -> Arc<[Declaration]> {
    let chunk = chunk.trim_matches(|c: char| c.is_ascii_whitespace());
    if crate::properties::plain(chunk) && !chunk.contains(';') {
        crate::properties::parse_plain_chunk(chunk)
    } else {
        DeclarationBlock::parse_declaration_list(chunk)
            .declarations
            .into()
    }
}

/// The `style` attribute text of `decls` (CSSOM "serialize a CSS
/// declaration block", without shorthand recombination):
/// `name: value [!important];`, separated by spaces.
pub fn serialize(decls: &[InlineDeclaration]) -> String {
    let len: usize = decls
        .iter()
        .map(|d| d.name.len() + d.value.len() + 15)
        .sum();
    let mut out = String::with_capacity(len);
    for d in decls {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&d.name);
        out.push_str(": ");
        out.push_str(&d.value);
        if d.important {
            out.push_str(" !important");
        }
        out.push(';');
    }
    out
}

impl InlineStyle {
    /// The inline style of the attribute value `text`, whose declarations
    /// the CSSOM found to be `decls`; the cascade parses `text` itself.
    pub fn unparsed(text: String, decls: Vec<InlineDeclaration>) -> Self {
        Self {
            text,
            decls,
            source: Source::Attribute,
            block: OnceLock::new(),
        }
    }

    /// The inline style of `decls`: the attribute text they serialize to,
    /// and its declaration block, built when the cascade first asks for it
    /// from the declarations' own parses (those not parsed yet are parsed
    /// now).
    pub fn new(mut decls: Vec<InlineDeclaration>) -> Self {
        let text = serialize(&decls);
        let source = if split_into(&text, &mut decls) {
            Source::Parts
        } else {
            Source::Text
        };
        Self {
            text,
            decls,
            source,
            block: OnceLock::new(),
        }
    }

    /// The attribute value this is the parse of.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The declaration block for the cascade (`None`: the attribute is to
    /// be parsed).
    pub fn block(&self) -> Option<&Arc<DeclarationBlock>> {
        match self.source {
            Source::Attribute => None,
            Source::Parts => Some(self.block.get_or_init(|| {
                let n = self
                    .decls
                    .iter()
                    .map(|d| d.parsed.as_ref().map_or(0, |p| p.len()))
                    .sum();
                let mut declarations = Vec::with_capacity(n);
                for d in &self.decls {
                    if let Some(p) = &d.parsed {
                        declarations.extend(p.iter().cloned());
                    }
                }
                Arc::new(DeclarationBlock { declarations })
            })),
            Source::Text => Some(
                self.block
                    .get_or_init(|| Arc::new(DeclarationBlock::parse_style_attribute(&self.text))),
            ),
        }
    }

    /// The inline style kept with element `id` (whatever its attribute's
    /// value now).
    pub fn of(dom: &Dom, id: NodeId) -> Option<&InlineStyle> {
        dom.inline_style(id)?.downcast_ref::<InlineStyle>()
    }

    /// The inline style kept with element `id`, taken out of the DOM for a
    /// change (a copy when it is shared).
    pub fn take(dom: &mut Dom, id: NodeId) -> Option<InlineStyle> {
        let any = dom.take_inline_style(id)?;
        let style = any.downcast::<InlineStyle>().ok()?;
        Some(Arc::try_unwrap(style).unwrap_or_else(|s| (*s).clone()))
    }

    /// Keeps `self` with element `id`.
    pub fn store(self, dom: &mut Dom, id: NodeId) {
        let any: Arc<dyn Any + Send + Sync> = Arc::new(self);
        dom.set_inline_style(id, Some(any));
    }

    /// The declaration block kept for element `id` when its `style`
    /// attribute's value is `text`.
    pub fn block_for<'a>(
        dom: &'a Dom,
        id: NodeId,
        text: &str,
    ) -> Option<&'a Arc<DeclarationBlock>> {
        let s = Self::of(dom, id)?;
        if s.text != text {
            return None;
        }
        s.block()
    }
}

/// Whether attribute value `text` (which `decls` serialize to) splits
/// into `decls` as parsing it does (see
/// [`DeclarationBlock::parse_style_attribute`]), so that its block is the
/// declarations' parses in order; parses those not parsed yet.
fn split_into(text: &str, decls: &mut [InlineDeclaration]) -> bool {
    if !crate::properties::plain(text) {
        return false;
    }
    let mut at = 0;
    let mut same = true;
    crate::properties::plain_chunks(text, |c| {
        if same {
            match decls.get_mut(at) {
                Some(d) if d.is_chunk(c) => {
                    if d.parsed.is_none() {
                        d.parsed = Some(crate::properties::parse_plain_chunk(c));
                    }
                    at += 1;
                }
                _ => same = false,
            }
        }
    });
    same && at == decls.len()
}
