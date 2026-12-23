//! Tokens produced by the tokenizer.
//!
//! <https://html.spec.whatwg.org/multipage/parsing.html#tokenization>

/// An attribute on a start or end tag.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Attribute {
    /// The attribute name, ASCII-lowercased.
    pub name: String,
    /// The attribute value, with character references resolved.
    pub value: String,
}

/// A start or end tag token.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Tag {
    /// The tag name, ASCII-lowercased.
    pub name: String,
    /// The self-closing flag (`<br/>`).
    pub self_closing: bool,
    /// Attributes in source order. Duplicates (by name) have already been
    /// dropped, keeping the first occurrence, as the spec requires.
    pub attributes: Vec<Attribute>,
    /// Whether any was dropped.
    pub duplicate_attributes: bool,
}

impl Tag {
    /// Returns the value of the attribute called `name`, if present.
    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|a| a.name == name)
            .map(|a| a.value.as_str())
    }
}

/// A DOCTYPE token. Missing identifiers are `None`, which is distinct from
/// the empty string.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Doctype {
    /// The DOCTYPE name, ASCII-lowercased.
    pub name: Option<String>,
    /// The public identifier.
    pub public_id: Option<String>,
    /// The system identifier.
    pub system_id: Option<String>,
    /// The force-quirks flag.
    pub force_quirks: bool,
}

/// A token, handed to the tree construction stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    /// A DOCTYPE token.
    Doctype(Doctype),
    /// A start tag token.
    StartTag(Tag),
    /// An end tag token. The spec allows attributes and the self-closing flag
    /// on end tags (both are parse errors); they are preserved here.
    EndTag(Tag),
    /// A comment token.
    Comment(String),
    /// A processing instruction token, `<?target data?>`.
    ProcessingInstruction {
        /// The target.
        target: String,
        /// The data (possibly empty).
        data: String,
    },
    /// A run of one or more character tokens. Runs may be split at arbitrary
    /// points (e.g. at chunk boundaries or around character references), so
    /// consumers must not rely on a particular segmentation. U+0000 NULL is
    /// passed through in the data state, as the spec requires.
    Characters(String),
    /// The end-of-file token. It is always the last token.
    Eof,
}
