//! The speculative preload scanner: finds the parser-blocking scripts and
//! stylesheets in markup the parser has not reached yet (it is blocked on a
//! script), so they download in parallel instead of one after the other.
//!
//! The scanner looks at the raw document text as it arrives (before the
//! tree builder), with a much simpler tokenizer than the real one: tags
//! and their attributes, comments, and the raw-text elements whose content
//! is not markup. It only *finds* URLs; whether a fetch is used is decided
//! when the parser really requests the resource (the request must be
//! identical, see `Loader::preload`). Misparses cost at most a wasted
//! download.
//!
//! <https://html.spec.whatwg.org/multipage/parsing.html#speculative-html-parsing>

/// What a found URL is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PreloadKind {
    /// A parser-blocking classic script (`<script src>` without
    /// `type=module`, `async` or `defer`).
    Script,
    /// A stylesheet (`<link rel=stylesheet>`).
    Style,
    /// No URL, but a Content Security Policy (`<meta>`): it applies to
    /// what follows.
    Policy,
}

/// A URL found by the scanner (unresolved, as written in the markup).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Found {
    pub(crate) url: String,
    pub(crate) kind: PreloadKind,
    /// The `crossorigin` attribute, if present.
    pub(crate) crossorigin: Option<String>,
    /// The `integrity` attribute (empty: none).
    pub(crate) integrity: String,
    /// The `nonce` attribute (empty: none).
    pub(crate) nonce: String,
}

/// Most bytes of an unfinished tag kept between chunks.
const MAX_CARRY: usize = 64 * 1024;
/// Most URLs reported per document.
const MAX_FOUND: usize = 128;

/// Incremental scanner state for one document.
#[derive(Debug, Default)]
pub(crate) struct PreloadScanner {
    /// Unconsumed text (an unfinished tag or comment) from the last chunk.
    carry: String,
    /// Inside a raw-text element: the end tag name to look for.
    raw_until: Option<&'static str>,
    /// The `<base href>` seen, if any (applies to later URLs).
    pub(crate) base: Option<String>,
    found: usize,
    /// Scripting is enabled (`<noscript>` content is then raw text).
    pub(crate) scripting: bool,
}

/// Elements whose content the tokenizer does not parse as markup.
fn raw_text_end(name: &str, scripting: bool) -> Option<&'static str> {
    Some(match name {
        "script" => "script",
        "style" => "style",
        "textarea" => "textarea",
        "title" => "title",
        "xmp" => "xmp",
        "iframe" => "iframe",
        "noembed" => "noembed",
        "noframes" => "noframes",
        "template" => "template",
        "plaintext" => "plaintext",
        "noscript" if scripting => "noscript",
        _ => return None,
    })
}

/// Position of `</name` (ASCII case-insensitive) in `s`.
fn find_end_tag(s: &str, name: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 0;
    while let Some(off) = s[i..].find("</") {
        let at = i + off;
        let rest = &b[at + 2..];
        if rest.len() >= name.len() && rest[..name.len()].eq_ignore_ascii_case(name.as_bytes()) {
            return Some(at);
        }
        i = at + 2;
    }
    None
}

/// Parses the attributes of a start tag body (after the name).
fn attributes(s: &str) -> Vec<(String, String)> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b'/') {
            i += 1;
        }
        let start = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && !matches!(b[i], b'=' | b'/' | b'>') {
            i += 1;
        }
        if i == start {
            i += 1;
            continue;
        }
        let name = s[start..i].to_ascii_lowercase();
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < b.len() && b[i] == b'=' {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                let q = b[i];
                let vs = i + 1;
                let ve = b[vs..]
                    .iter()
                    .position(|&c| c == q)
                    .map_or(b.len(), |p| vs + p);
                value = s[vs..ve].to_owned();
                i = (ve + 1).min(b.len());
            } else {
                let vs = i;
                while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'>' {
                    i += 1;
                }
                value = s[vs..i].to_owned();
            }
        }
        out.push((name, decode_entities(&value)));
    }
    out
}

/// Decodes the character references of an attribute value: numeric ones
/// (`&#x3D;`, `&#61;`, as templating engines escape `=` in URLs) and the
/// named ones that commonly appear in URLs. Others stay as written (the
/// found URL then differs from the parser's request and goes unused).
fn decode_entities(v: &str) -> String {
    if !v.contains('&') {
        return v.to_owned();
    }
    let mut out = String::with_capacity(v.len());
    let mut rest = v;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some((c, len)) = char_ref(rest) {
            out.push(c);
            rest = &rest[len..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

/// The character reference at the start of `s` (which starts with `&`):
/// the character and the length of the reference.
fn char_ref(s: &str) -> Option<(char, usize)> {
    for (name, c) in [
        ("&amp;", '&'),
        ("&quot;", '"'),
        ("&apos;", '\''),
        ("&lt;", '<'),
        ("&gt;", '>'),
    ] {
        if s.starts_with(name) {
            return Some((c, name.len()));
        }
    }
    let b = s.as_bytes();
    if b.get(1) != Some(&b'#') {
        return None;
    }
    let (radix, start) = match b.get(2) {
        Some(b'x' | b'X') => (16, 3),
        _ => (10, 2),
    };
    let digits = b[start..]
        .iter()
        .take_while(|c| char::from(**c).is_digit(radix))
        .count();
    if digits == 0 {
        return None;
    }
    let mut end = start + digits;
    let code = u32::from_str_radix(&s[start..end], radix).unwrap_or(u32::MAX);
    if b.get(end) == Some(&b';') {
        end += 1;
    }
    // "Numeric character reference end state": null, surrogates and out of
    // range code points become U+FFFD.
    let c = char::from_u32(code)
        .filter(|&c| c != '\0')
        .unwrap_or('\u{FFFD}');
    Some((c, end))
}

/// Whether a `<script type>` value is a JavaScript MIME type (classic
/// script). <https://mimesniff.spec.whatwg.org/#javascript-mime-type>
fn classic_script_type(t: Option<&str>) -> bool {
    match t.map(|t| t.trim().to_ascii_lowercase()) {
        None => true,
        Some(t) => {
            t.is_empty()
                || matches!(
                    t.as_str(),
                    "text/javascript"
                        | "application/javascript"
                        | "application/ecmascript"
                        | "application/x-javascript"
                        | "text/ecmascript"
                        | "text/jscript"
                )
        }
    }
}

impl PreloadScanner {
    pub(crate) fn new(scripting: bool) -> PreloadScanner {
        PreloadScanner {
            scripting,
            ..PreloadScanner::default()
        }
    }

    /// Scans the next chunk of document text.
    pub(crate) fn scan(&mut self, chunk: &str) -> Vec<Found> {
        let mut out = Vec::new();
        if self.found >= MAX_FOUND {
            return out;
        }
        let text = if self.carry.is_empty() {
            chunk.to_owned()
        } else {
            let mut t = std::mem::take(&mut self.carry);
            t.push_str(chunk);
            t
        };
        let mut i = 0;
        let len = text.len();
        while i < len {
            if let Some(end) = self.raw_until {
                match find_end_tag(&text[i..], end) {
                    Some(off) => {
                        self.raw_until = None;
                        i += off + 2;
                    }
                    None => {
                        // Keep a tail that may hold a split end tag.
                        let keep = len.saturating_sub(end.len() + 2).max(i);
                        let keep = (keep..=len)
                            .find(|&k| text.is_char_boundary(k))
                            .unwrap_or(len);
                        self.carry = text[keep..].to_owned();
                        return out;
                    }
                }
                continue;
            }
            let Some(off) = text[i..].find('<') else {
                break;
            };
            let at = i + off;
            let rest = &text[at..];
            if let Some(comment) = rest.strip_prefix("<!--") {
                match comment.find("-->") {
                    Some(e) => {
                        i = at + 4 + e + 3;
                        continue;
                    }
                    None => {
                        self.keep(&text[at..]);
                        return out;
                    }
                }
            }
            let Some(gt) = rest.find('>') else {
                self.keep(rest);
                return out;
            };
            let tag = &rest[1..gt];
            i = at + gt + 1;
            let name_end = tag
                .find(|c: char| c.is_ascii_whitespace() || c == '/')
                .unwrap_or(tag.len());
            let name = &tag[..name_end];
            if name.is_empty() || !name.as_bytes()[0].is_ascii_alphabetic() {
                continue;
            }
            let name = name.to_ascii_lowercase();
            let attrs = || attributes(&tag[name_end..]);
            let get = |attrs: &[(String, String)], n: &str| {
                attrs.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone())
            };
            match name.as_str() {
                "base" => {
                    let a = attrs();
                    if self.base.is_none()
                        && let Some(h) = get(&a, "href")
                    {
                        self.base = Some(h);
                    }
                }
                "meta" => {
                    let a = attrs();
                    let policy = get(&a, "http-equiv")
                        .is_some_and(|h| h.trim().eq_ignore_ascii_case("content-security-policy"));
                    if policy && let Some(content) = get(&a, "content") {
                        out.push(Found {
                            url: content,
                            kind: PreloadKind::Policy,
                            crossorigin: None,
                            integrity: String::new(),
                            nonce: String::new(),
                        });
                    }
                }
                "script" => {
                    let a = attrs();
                    if let Some(src) = get(&a, "src").filter(|s| !s.trim().is_empty())
                        && classic_script_type(get(&a, "type").as_deref())
                        && get(&a, "nomodule").is_none()
                        // `async` and `defer` scripts do not block the
                        // parser; fetched early they would run before the
                        // first paint instead of after it.
                        && get(&a, "async").is_none()
                        && get(&a, "defer").is_none()
                    {
                        out.push(Found {
                            url: src.trim().to_owned(),
                            kind: PreloadKind::Script,
                            crossorigin: get(&a, "crossorigin"),
                            integrity: get(&a, "integrity").unwrap_or_default(),
                            nonce: get(&a, "nonce").unwrap_or_default(),
                        });
                    }
                }
                "link" => {
                    let a = attrs();
                    let rel = get(&a, "rel").unwrap_or_default().to_ascii_lowercase();
                    let rels: Vec<&str> = rel.split_ascii_whitespace().collect();
                    let media_ok = get(&a, "media").is_none_or(|m| {
                        let m = m.trim().to_ascii_lowercase();
                        m.is_empty() || m == "all" || m == "screen"
                    });
                    if rels.contains(&"stylesheet")
                        && !rels.contains(&"alternate")
                        && media_ok
                        && get(&a, "disabled").is_none()
                        && let Some(href) = get(&a, "href").filter(|s| !s.trim().is_empty())
                    {
                        out.push(Found {
                            url: href.trim().to_owned(),
                            kind: PreloadKind::Style,
                            crossorigin: get(&a, "crossorigin"),
                            integrity: get(&a, "integrity").unwrap_or_default(),
                            nonce: get(&a, "nonce").unwrap_or_default(),
                        });
                    }
                }
                _ => {}
            }
            if let Some(end) = raw_text_end(&name, self.scripting)
                && !tag.ends_with('/')
            {
                self.raw_until = Some(end);
            }
        }
        self.found += out.len();
        out.truncate(MAX_FOUND);
        out
    }

    fn keep(&mut self, rest: &str) {
        if rest.len() <= MAX_CARRY {
            self.carry = rest.to_owned();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn urls(found: &[Found]) -> Vec<(&str, PreloadKind)> {
        found.iter().map(|f| (f.url.as_str(), f.kind)).collect()
    }

    #[test]
    fn finds_scripts_and_styles() {
        let mut s = PreloadScanner::new(true);
        let f = s.scan(
            "<!doctype html><head><link rel=stylesheet href=a.css>\
             <script src=\"b.js\"></script><script>var x='<script src=no.js>'</script>\
             <!-- <script src=c.js></script> --><link rel='alternate stylesheet' href=d.css>\
             <script type=module src=m.js></script><script src='e.js?a=1&amp;b=2'></script>             <script src=async.js async></script><script defer src=defer.js></script>\
             <noscript><link rel=stylesheet href=ns.css></noscript>\
             <link rel=stylesheet href=print.css media=print><script type=text/template src=t.js></script>",
        );
        assert_eq!(
            urls(&f),
            [
                ("a.css", PreloadKind::Style),
                ("b.js", PreloadKind::Script),
                ("e.js?a=1&b=2", PreloadKind::Script),
            ]
        );
    }

    /// Numeric character references are decoded, as by the tokenizer (the
    /// twitch.tv page escapes the `=` of a script URL's query as `&#x3D;`).
    #[test]
    fn decodes_numeric_character_references() {
        let mut s = PreloadScanner::new(true);
        let f = s.scan("<script src=\"c.js?sdk&#x3D;js&amp;v&#61;3&#X41&notref;&#;\"></script>");
        assert_eq!(
            urls(&f),
            [("c.js?sdk=js&v=3A&notref;&#;", PreloadKind::Script)]
        );
    }

    #[test]
    fn handles_chunk_boundaries() {
        let mut s = PreloadScanner::new(true);
        let mut all = Vec::new();
        let doc = "<html><scr ipt><script src=one.js></script><style>p{}</sty le></style><!-- x --><script src=two.js></script>";
        for c in doc.as_bytes().chunks(5) {
            all.extend(s.scan(std::str::from_utf8(c).expect("ascii")));
        }
        assert_eq!(
            urls(&all),
            [
                ("one.js", PreloadKind::Script),
                ("two.js", PreloadKind::Script)
            ]
        );
    }

    #[test]
    fn records_base_and_crossorigin() {
        let mut s = PreloadScanner::new(true);
        let f = s.scan("<base href=/x/><script crossorigin src=a.js></script>");
        assert_eq!(s.base.as_deref(), Some("/x/"));
        assert_eq!(f[0].crossorigin.as_deref(), Some(""));
    }
}
