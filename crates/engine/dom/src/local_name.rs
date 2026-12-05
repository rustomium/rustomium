//! Local names of elements and attributes.
//!
//! Most names a page uses are the HTML element and attribute names of a
//! fixed list: those are a `&'static str` from the list, so creating,
//! cloning and freeing an element or attribute with one allocates and
//! frees nothing for its name. Other names own their text.

use std::borrow::Borrow;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Deref;

/// The local name of an element or attribute: a string, static when it is
/// one of the common names ([`LocalName::common`]).
#[derive(Clone)]
pub struct LocalName(Repr);

#[derive(Clone)]
enum Repr {
    Static(&'static str),
    Owned(Box<str>),
}

impl LocalName {
    /// The name as a string slice.
    #[inline]
    pub fn as_str(&self) -> &str {
        match &self.0 {
            Repr::Static(s) => s,
            Repr::Owned(s) => s,
        }
    }

    /// The static copy of `name` if it is one of the common element and
    /// attribute names ([`COMMON`]).
    pub fn common(name: &str) -> Option<&'static str> {
        COMMON.binary_search(&name).ok().map(|i| COMMON[i])
    }
}

/// HTML and SVG element names and attribute names frequent enough on
/// pages that their elements and attributes should not allocate them;
/// sorted (binary search).
const COMMON: &[&str] = &[
    "a",
    "abbr",
    "accept",
    "accept-charset",
    "accesskey",
    "action",
    "address",
    "align",
    "alt",
    "area",
    "aria-checked",
    "aria-controls",
    "aria-current",
    "aria-describedby",
    "aria-disabled",
    "aria-expanded",
    "aria-hidden",
    "aria-label",
    "aria-labelledby",
    "aria-live",
    "aria-pressed",
    "aria-selected",
    "article",
    "aside",
    "async",
    "audio",
    "autocomplete",
    "autofocus",
    "autoplay",
    "b",
    "base",
    "bdi",
    "bdo",
    "blockquote",
    "body",
    "border",
    "br",
    "button",
    "canvas",
    "caption",
    "checked",
    "circle",
    "cite",
    "class",
    "clip",
    "code",
    "col",
    "colgroup",
    "color",
    "colspan",
    "content",
    "contenteditable",
    "controls",
    "coords",
    "crossorigin",
    "cx",
    "cy",
    "d",
    "data",
    "datalist",
    "dd",
    "decoding",
    "defer",
    "defs",
    "del",
    "details",
    "dfn",
    "dialog",
    "dir",
    "disabled",
    "div",
    "dl",
    "download",
    "draggable",
    "dt",
    "dx",
    "dy",
    "ellipse",
    "em",
    "embed",
    "enctype",
    "enterkeyhint",
    "fieldset",
    "figcaption",
    "figure",
    "fill",
    "fill-rule",
    "filter",
    "font",
    "footer",
    "for",
    "form",
    "formaction",
    "formmethod",
    "formtarget",
    "frameborder",
    "g",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "header",
    "headers",
    "height",
    "hgroup",
    "hidden",
    "high",
    "hr",
    "href",
    "hreflang",
    "html",
    "i",
    "id",
    "iframe",
    "img",
    "inert",
    "ins",
    "integrity",
    "itemprop",
    "itemscope",
    "kbd",
    "kind",
    "label",
    "lang",
    "legend",
    "li",
    "line",
    "link",
    "list",
    "loading",
    "loop",
    "low",
    "main",
    "map",
    "mark",
    "max",
    "maxlength",
    "media",
    "menu",
    "meta",
    "meter",
    "method",
    "min",
    "minlength",
    "multiple",
    "muted",
    "name",
    "nav",
    "nonce",
    "noscript",
    "novalidate",
    "object",
    "ol",
    "open",
    "optgroup",
    "option",
    "output",
    "p",
    "param",
    "path",
    "pattern",
    "picture",
    "placeholder",
    "points",
    "polygon",
    "polyline",
    "poster",
    "pre",
    "preload",
    "progress",
    "q",
    "r",
    "readonly",
    "rect",
    "referrerpolicy",
    "rel",
    "required",
    "rev",
    "role",
    "rows",
    "rowspan",
    "rp",
    "rt",
    "ruby",
    "rx",
    "ry",
    "s",
    "samp",
    "scope",
    "script",
    "search",
    "section",
    "select",
    "selected",
    "shape",
    "size",
    "sizes",
    "slot",
    "small",
    "source",
    "span",
    "spellcheck",
    "src",
    "srcdoc",
    "srclang",
    "srcset",
    "start",
    "step",
    "stroke",
    "stroke-width",
    "strong",
    "style",
    "sub",
    "summary",
    "sup",
    "svg",
    "symbol",
    "tabindex",
    "table",
    "target",
    "tbody",
    "td",
    "template",
    "text",
    "textarea",
    "tfoot",
    "th",
    "thead",
    "time",
    "title",
    "tr",
    "track",
    "transform",
    "translate",
    "type",
    "u",
    "ul",
    "use",
    "usemap",
    "value",
    "var",
    "video",
    "viewBox",
    "wbr",
    "width",
    "wrap",
    "x",
    "x1",
    "x2",
    "xmlns",
    "y",
    "y1",
    "y2",
];

impl Deref for LocalName {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for LocalName {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Borrow<str> for LocalName {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl From<&str> for LocalName {
    fn from(s: &str) -> Self {
        match Self::common(s) {
            Some(c) => Self(Repr::Static(c)),
            None => Self(Repr::Owned(s.into())),
        }
    }
}

impl From<String> for LocalName {
    fn from(s: String) -> Self {
        match Self::common(&s) {
            Some(c) => Self(Repr::Static(c)),
            None => Self(Repr::Owned(s.into_boxed_str())),
        }
    }
}

impl From<&String> for LocalName {
    fn from(s: &String) -> Self {
        Self::from(s.as_str())
    }
}

impl From<Box<str>> for LocalName {
    fn from(s: Box<str>) -> Self {
        match Self::common(&s) {
            Some(c) => Self(Repr::Static(c)),
            None => Self(Repr::Owned(s)),
        }
    }
}

impl From<LocalName> for String {
    fn from(n: LocalName) -> String {
        n.as_str().to_owned()
    }
}

impl PartialEq for LocalName {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Repr::Static(a), Repr::Static(b)) if std::ptr::eq(*a, *b) => true,
            _ => self.as_str() == other.as_str(),
        }
    }
}

impl Eq for LocalName {}

impl PartialEq<str> for LocalName {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for LocalName {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<LocalName> for str {
    fn eq(&self, other: &LocalName) -> bool {
        self == other.as_str()
    }
}

impl PartialEq<LocalName> for &str {
    fn eq(&self, other: &LocalName) -> bool {
        *self == other.as_str()
    }
}

impl PartialOrd for LocalName {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for LocalName {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl Hash for LocalName {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl fmt::Debug for LocalName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for LocalName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::LocalName;

    #[test]
    fn common_names_are_static_and_compare_as_strings() {
        for n in [
            "div",
            "class",
            "aria-label",
            "data-id",
            "x-custom",
            "",
            "DIV",
        ] {
            let a = LocalName::from(n);
            let b = LocalName::from(n.to_owned());
            assert_eq!(&*a, n);
            assert_eq!(a, b);
            assert!(a == *n);
        }
        assert_eq!(LocalName::common("div"), Some("div"));
        assert_eq!(LocalName::common("data-id"), None);
        assert_eq!(LocalName::common("DIV"), None);
        assert_ne!(LocalName::from("div"), LocalName::from("span"));
        assert!(
            super::COMMON.windows(2).all(|w| w[0] < w[1]),
            "sorted, no duplicates"
        );
    }
}
