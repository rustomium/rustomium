//! Character encoding sniffing and decoding (ENG-002).
//!
//! - HTML: <https://html.spec.whatwg.org/multipage/parsing.html#determining-the-character-encoding>
//!   (BOM, transport-layer `charset`, `<meta>` prescan of the first 1024
//!   bytes, then a UTF-8 validity heuristic with windows-1252 as default).
//! - CSS: <https://drafts.csswg.org/css-syntax/#input-byte-stream>
//!   (BOM, `Content-Type` charset, `@charset`, the referring document's
//!   encoding, UTF-8).
//!
//! Decoding itself is done by `encoding_rs` (WHATWG Encoding Standard).

use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1252, X_USER_DEFINED};

/// Number of bytes the `<meta>` prescan looks at.
pub const PRESCAN_BYTES: usize = 1024;

/// How sure we are about a sniffed encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    /// From a BOM or the transport layer.
    Certain,
    /// From a `<meta>` prescan, a heuristic or the default.
    Tentative,
}

/// Where a sniffed encoding came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodingSource {
    /// A byte order mark.
    Bom,
    /// The `charset` parameter of `Content-Type`.
    TransportLayer,
    /// `<meta charset>` / `<meta http-equiv=content-type>` in the first 1024 bytes.
    MetaPrescan,
    /// The bytes are valid, non-ASCII UTF-8.
    Heuristic,
    /// Nothing else applied.
    Default,
}

/// Result of [`sniff_html`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sniffed {
    /// The encoding.
    pub encoding: &'static Encoding,
    /// Confidence.
    pub confidence: Confidence,
    /// Where it came from.
    pub source: EncodingSource,
}

/// The encoding indicated by a byte order mark at the start of `bytes`.
pub fn bom(bytes: &[u8]) -> Option<&'static Encoding> {
    Encoding::for_bom(bytes).map(|(e, _)| e)
}

/// Determines the encoding of an HTML document from its first bytes.
///
/// `head` should hold at least [`PRESCAN_BYTES`] bytes unless the whole
/// resource is shorter; more bytes make the UTF-8 heuristic more reliable.
/// `charset` is the `Content-Type` charset parameter, if any.
pub fn sniff_html(head: &[u8], charset: Option<&str>) -> Sniffed {
    if let Some(encoding) = bom(head) {
        return Sniffed {
            encoding,
            confidence: Confidence::Certain,
            source: EncodingSource::Bom,
        };
    }
    if let Some(encoding) = charset.and_then(|c| Encoding::for_label(c.trim().as_bytes())) {
        return Sniffed {
            encoding,
            confidence: Confidence::Certain,
            source: EncodingSource::TransportLayer,
        };
    }
    if let Some(encoding) = prescan(&head[..head.len().min(PRESCAN_BYTES)]) {
        return Sniffed {
            encoding,
            confidence: Confidence::Tentative,
            source: EncodingSource::MetaPrescan,
        };
    }
    if looks_like_utf8(head) {
        return Sniffed {
            encoding: UTF_8,
            confidence: Confidence::Tentative,
            source: EncodingSource::Heuristic,
        };
    }
    Sniffed {
        encoding: WINDOWS_1252,
        confidence: Confidence::Tentative,
        source: EncodingSource::Default,
    }
}

/// Whether `bytes` contain non-ASCII bytes and are valid UTF-8 (allowing a
/// sequence truncated at the end of the buffer).
fn looks_like_utf8(bytes: &[u8]) -> bool {
    if bytes.is_ascii() {
        return false;
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => true,
        // Truncated multi-byte sequence at the end of the sniffed bytes.
        Err(e) => e.error_len().is_none() && bytes.len() - e.valid_up_to() < 4,
    }
}

/// Fixes up an encoding found in a `<meta>`, per the prescan algorithm:
/// UTF-16 becomes UTF-8 and x-user-defined becomes windows-1252.
fn meta_encoding(encoding: &'static Encoding) -> &'static Encoding {
    if encoding == UTF_16BE || encoding == UTF_16LE {
        UTF_8
    } else if encoding == X_USER_DEFINED {
        WINDOWS_1252
    } else {
        encoding
    }
}

/// <https://html.spec.whatwg.org/multipage/parsing.html#prescan-a-byte-stream-to-determine-its-encoding>
pub fn prescan(bytes: &[u8]) -> Option<&'static Encoding> {
    let mut pos = 0;
    while pos < bytes.len() {
        let rest = &bytes[pos..];
        if rest.starts_with(b"<!--") {
            // Skip to the end of the comment ("-->" may overlap the opener).
            pos += 2 + find(&bytes[pos + 2..], b"-->")? + 3;
            continue;
        }
        if starts_with_ignore_case(rest, b"<meta")
            && rest.get(5).is_some_and(|&b| is_space_or_slash(b))
        {
            pos += 5;
            if let Some(e) = prescan_meta(bytes, &mut pos) {
                return Some(meta_encoding(e));
            }
            continue;
        }
        if rest.len() >= 2
            && rest[0] == b'<'
            && (rest[1].is_ascii_alphabetic()
                || (rest[1] == b'/' && rest.get(2).is_some_and(u8::is_ascii_alphabetic)))
        {
            // A start or end tag: skip its name and attributes.
            pos += if rest[1] == b'/' { 2 } else { 1 };
            while pos < bytes.len() && !is_space_or_slash(bytes[pos]) && bytes[pos] != b'>' {
                pos += 1;
            }
            while get_attribute(bytes, &mut pos).is_some() {}
            continue;
        }
        if rest.starts_with(b"<!") || rest.starts_with(b"</") || rest.starts_with(b"<?") {
            pos += bytes[pos..].iter().position(|&b| b == b'>')? + 1;
            continue;
        }
        pos += 1;
    }
    None
}

/// Processes the attributes of a `<meta` tag (positioned after "<meta").
fn prescan_meta(bytes: &[u8], pos: &mut usize) -> Option<&'static Encoding> {
    let mut seen: Vec<Vec<u8>> = Vec::new();
    let mut got_pragma = false;
    // None: unset; Some(true): need pragma; Some(false): don't.
    let mut need_pragma: Option<bool> = None;
    let mut charset: Option<&'static Encoding> = None;
    while let Some((name, value)) = get_attribute(bytes, pos) {
        if seen.contains(&name) {
            continue;
        }
        seen.push(name.clone());
        match name.as_slice() {
            b"http-equiv" => {
                if value.eq_ignore_ascii_case(b"content-type") {
                    got_pragma = true;
                }
            }
            b"content" => {
                if charset.is_none()
                    && let Some(e) = encoding_from_meta_content(&value)
                {
                    charset = Some(e);
                    need_pragma = Some(true);
                }
            }
            b"charset" => {
                charset = Encoding::for_label(trim_ascii_ws(&value));
                need_pragma = Some(false);
            }
            _ => {}
        }
    }
    match need_pragma {
        None => None,
        Some(true) if !got_pragma => None,
        _ => charset,
    }
}

/// <https://html.spec.whatwg.org/multipage/urls-and-fetching.html#algorithm-for-extracting-a-character-encoding-from-a-meta-element>
pub fn encoding_from_meta_content(s: &[u8]) -> Option<&'static Encoding> {
    let mut pos = 0;
    loop {
        let i = find_ignore_case(&s[pos..], b"charset")?;
        pos += i + 7;
        while pos < s.len() && is_ascii_ws(s[pos]) {
            pos += 1;
        }
        if s.get(pos) != Some(&b'=') {
            continue;
        }
        pos += 1;
        while pos < s.len() && is_ascii_ws(s[pos]) {
            pos += 1;
        }
        let rest = &s[pos..];
        return match rest.first() {
            Some(&q @ (b'"' | b'\'')) => {
                let end = rest[1..].iter().position(|&b| b == q)?;
                Encoding::for_label(&rest[1..1 + end])
            }
            Some(_) => {
                let end = rest
                    .iter()
                    .position(|&b| is_ascii_ws(b) || b == b';')
                    .unwrap_or(rest.len());
                Encoding::for_label(&rest[..end])
            }
            None => None,
        };
    }
}

/// <https://html.spec.whatwg.org/multipage/parsing.html#concept-get-attributes-when-sniffing>
fn get_attribute(bytes: &[u8], pos: &mut usize) -> Option<(Vec<u8>, Vec<u8>)> {
    while *pos < bytes.len() && (is_ascii_ws(bytes[*pos]) || bytes[*pos] == b'/') {
        *pos += 1;
    }
    let &first = bytes.get(*pos)?;
    if first == b'>' {
        *pos += 1;
        return None;
    }
    let mut name = Vec::new();
    let mut value = Vec::new();
    // Attribute name.
    loop {
        let &b = bytes.get(*pos)?;
        if b == b'=' && !name.is_empty() {
            *pos += 1;
            break;
        }
        if is_ascii_ws(b) {
            while bytes.get(*pos).is_some_and(|&b| is_ascii_ws(b)) {
                *pos += 1;
            }
            if bytes.get(*pos) != Some(&b'=') {
                return Some((name, value));
            }
            *pos += 1;
            break;
        }
        if b == b'/' || b == b'>' {
            return Some((name, value));
        }
        name.push(b.to_ascii_lowercase());
        *pos += 1;
    }
    // Attribute value.
    while bytes.get(*pos).is_some_and(|&b| is_ascii_ws(b)) {
        *pos += 1;
    }
    let &b = bytes.get(*pos)?;
    if b == b'"' || b == b'\'' {
        *pos += 1;
        loop {
            let &c = bytes.get(*pos)?;
            *pos += 1;
            if c == b {
                return Some((name, value));
            }
            value.push(c.to_ascii_lowercase());
        }
    }
    if b == b'>' {
        return Some((name, value));
    }
    loop {
        let &c = bytes.get(*pos)?;
        if is_ascii_ws(c) || c == b'>' {
            return Some((name, value));
        }
        value.push(c.to_ascii_lowercase());
        *pos += 1;
    }
}

fn is_ascii_ws(b: u8) -> bool {
    matches!(b, b'\t' | b'\n' | b'\x0C' | b'\r' | b' ')
}

fn is_space_or_slash(b: u8) -> bool {
    is_ascii_ws(b) || b == b'/'
}

fn trim_ascii_ws(s: &[u8]) -> &[u8] {
    let start = s.iter().position(|&b| !is_ascii_ws(b)).unwrap_or(s.len());
    let end = s
        .iter()
        .rposition(|&b| !is_ascii_ws(b))
        .map_or(start, |e| e + 1);
    &s[start..end]
}

fn starts_with_ignore_case(s: &[u8], prefix: &[u8]) -> bool {
    s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn find_ignore_case(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
}

/// Streaming decoder for a resource whose encoding was sniffed.
pub struct StreamDecoder {
    decoder: encoding_rs::Decoder,
}

impl std::fmt::Debug for StreamDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamDecoder")
            .field("encoding", &self.decoder.encoding().name())
            .finish()
    }
}

impl StreamDecoder {
    /// A decoder for `encoding` that skips a matching BOM.
    pub fn new(encoding: &'static Encoding) -> Self {
        Self {
            decoder: encoding.new_decoder_with_bom_removal(),
        }
    }

    /// The encoding (may change if a BOM was found).
    pub fn encoding(&self) -> &'static Encoding {
        self.decoder.encoding()
    }

    /// Decodes a chunk; malformed sequences become U+FFFD.
    pub fn decode(&mut self, bytes: &[u8], last: bool) -> String {
        let mut out = String::new();
        let cap = self
            .decoder
            .max_utf8_buffer_length(bytes.len())
            .unwrap_or(bytes.len().saturating_mul(3).saturating_add(16));
        out.reserve(cap);
        let (_, _, _) = self.decoder.decode_to_string(bytes, &mut out, last);
        out
    }
}

/// Decodes a whole stylesheet.
///
/// `charset` is the `Content-Type` charset; `environment` the encoding of
/// the referring document.
/// Decodes an XML document (XML 1.0 section 4.3.3 and appendix F): the
/// encoding of the byte order mark, else the `charset` parameter, else the
/// XML declaration's, else UTF-8. In UTF-8 a byte sequence that cannot be
/// decoded is a fatal error: what precedes it is returned with the error.
/// Also returns the encoding used.
pub fn decode_xml(
    bytes: &[u8],
    charset: Option<&str>,
) -> (String, Option<String>, &'static Encoding) {
    let declared = || {
        // `<?xml version="1.0" encoding="..."?>` (ASCII-compatible).
        let head = &bytes[..bytes.len().min(1024)];
        let head = String::from_utf8_lossy(head);
        let decl = head.strip_prefix("<?xml")?;
        let decl = &decl[..decl.find("?>")?];
        let at = decl.find("encoding")?;
        let rest = decl[at + "encoding".len()..]
            .trim_start()
            .strip_prefix('=')?;
        let rest = rest.trim_start();
        let quote = rest.chars().next().filter(|c| *c == '"' || *c == '\'')?;
        let value = &rest[1..];
        let label = &value[..value.find(quote)?];
        Encoding::for_label(label.as_bytes())
    };
    let encoding = bom(bytes)
        .or_else(|| charset.and_then(|c| Encoding::for_label(c.as_bytes())))
        .or_else(declared)
        .unwrap_or(encoding_rs::UTF_8);
    if encoding == encoding_rs::UTF_8 {
        let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
        return match std::str::from_utf8(body) {
            Ok(s) => (s.to_owned(), None, encoding),
            Err(e) => {
                let valid = e.valid_up_to();
                (
                    String::from_utf8_lossy(&body[..valid]).into_owned(),
                    Some(format!("invalid UTF-8 at byte {valid}")),
                    encoding,
                )
            }
        };
    }
    let (text, _, _) = encoding.decode(bytes);
    (text.into_owned(), None, encoding)
}

pub fn decode_stylesheet(
    bytes: &[u8],
    charset: Option<&str>,
    environment: Option<&'static Encoding>,
) -> String {
    let encoding = bom(bytes)
        .or_else(|| charset.and_then(|c| Encoding::for_label(c.trim().as_bytes())))
        .or_else(|| css_charset_rule(bytes))
        .or(environment)
        .unwrap_or(UTF_8);
    let (text, _, _) = encoding.decode(bytes);
    text.into_owned()
}

/// Decodes a classic script: BOM, then the `charset` parameter, then the
/// document's encoding.
pub fn decode_script(bytes: &[u8], charset: Option<&str>, fallback: &'static Encoding) -> String {
    let encoding = bom(bytes)
        .or_else(|| charset.and_then(|c| Encoding::for_label(c.trim().as_bytes())))
        .unwrap_or(fallback);
    let (text, _, _) = encoding.decode(bytes);
    text.into_owned()
}

/// The encoding named by a leading `@charset "…";` rule.
fn css_charset_rule(bytes: &[u8]) -> Option<&'static Encoding> {
    let rest = bytes.strip_prefix(b"@charset \"")?;
    let end = rest.iter().take(64).position(|&b| b == b'"')?;
    if rest.get(end + 1) != Some(&b';') {
        return None;
    }
    let e = Encoding::for_label(&rest[..end])?;
    Some(if e == UTF_16BE || e == UTF_16LE {
        UTF_8
    } else {
        e
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use encoding_rs::{EUC_JP, ISO_8859_2, SHIFT_JIS, WINDOWS_1251};

    #[test]
    fn bom_wins_over_everything() {
        let s = sniff_html(
            b"\xEF\xBB\xBF<meta charset=shift_jis>",
            Some("windows-1251"),
        );
        assert_eq!((s.encoding, s.source), (UTF_8, EncodingSource::Bom));
        assert_eq!(s.confidence, Confidence::Certain);
        assert_eq!(sniff_html(b"\xFF\xFEa\0", None).encoding, UTF_16LE);
        assert_eq!(sniff_html(b"\xFE\xFF\0a", None).encoding, UTF_16BE);
    }

    #[test]
    fn transport_charset() {
        let s = sniff_html(b"<meta charset=shift_jis>", Some("Windows-1251"));
        assert_eq!(s.encoding, WINDOWS_1251);
        assert_eq!(s.source, EncodingSource::TransportLayer);
        // An unknown label is ignored.
        let s = sniff_html(b"<meta charset=shift_jis>", Some("bogus"));
        assert_eq!(s.encoding, SHIFT_JIS);
        // latin1 is windows-1252 per the Encoding Standard.
        assert_eq!(sniff_html(b"", Some("iso-8859-1")).encoding, WINDOWS_1252);
    }

    #[test]
    fn meta_charset_prescan() {
        assert_eq!(prescan(b"<meta charset=\"euc-jp\">"), Some(EUC_JP));
        assert_eq!(
            prescan(b"<!doctype html><html><head><META CHARSET='ISO-8859-2'>"),
            Some(ISO_8859_2)
        );
        assert_eq!(
            prescan(
                b"<meta http-equiv=\"Content-Type\" content=\"text/html; charset=windows-1251\">"
            ),
            Some(WINDOWS_1251)
        );
        // `content` without the pragma is ignored.
        assert_eq!(
            prescan(b"<meta content=\"text/html; charset=windows-1251\">"),
            None
        );
        // Inside a comment: ignored.
        assert_eq!(prescan(b"<!-- <meta charset=euc-jp> --><p>"), None);
        // Inside an attribute value of another tag: ignored.
        assert_eq!(prescan(b"<div title='<meta charset=euc-jp>'>"), None);
        // UTF-16 in a meta means UTF-8.
        assert_eq!(prescan(b"<meta charset=utf-16le>"), Some(UTF_8));
        assert_eq!(
            prescan(b"<meta charset=x-user-defined>"),
            Some(WINDOWS_1252)
        );
        // Beyond 1024 bytes: not found by sniff_html.
        let mut late = vec![b' '; 1100];
        late.extend_from_slice(b"<meta charset=euc-jp>");
        assert_ne!(sniff_html(&late, None).source, EncodingSource::MetaPrescan);
        // Other tags before it are skipped.
        assert_eq!(
            prescan(b"<html lang=en><head><title>x</title><meta name=x><meta charset=utf-8>"),
            Some(UTF_8)
        );
    }

    #[test]
    fn meta_content_extraction() {
        assert_eq!(
            encoding_from_meta_content(b"text/html; charset=UTF-8"),
            Some(UTF_8)
        );
        assert_eq!(
            encoding_from_meta_content(b"text/html;charset = 'koi8-r'"),
            Some(encoding_rs::KOI8_R)
        );
        assert_eq!(encoding_from_meta_content(b"text/html"), None);
        assert_eq!(encoding_from_meta_content(b"charset=\"unterminated"), None);
    }

    #[test]
    fn heuristic_and_default() {
        let s = sniff_html("<p>caf\u{e9} \u{2014}</p>".as_bytes(), None);
        assert_eq!((s.encoding, s.source), (UTF_8, EncodingSource::Heuristic));
        let s = sniff_html(b"<p>caf\xE9</p>", None);
        assert_eq!(
            (s.encoding, s.source),
            (WINDOWS_1252, EncodingSource::Default)
        );
        let s = sniff_html(b"<p>plain</p>", None);
        assert_eq!(s.encoding, WINDOWS_1252);
        // A UTF-8 sequence cut at the end of the sniffed bytes still counts.
        let s = sniff_html(b"<p>caf\xC3", None);
        assert_eq!(s.encoding, UTF_8);
    }

    #[test]
    fn streaming_decoder_handles_split_sequences() {
        let mut d = StreamDecoder::new(UTF_8);
        let bytes = "\u{feff}h\u{e9}llo".as_bytes();
        let mut out = d.decode(&bytes[..5], false);
        out.push_str(&d.decode(&bytes[5..], true));
        assert_eq!(out, "h\u{e9}llo");
        let mut d = StreamDecoder::new(WINDOWS_1252);
        assert_eq!(d.decode(b"\x80\xE9", true), "\u{20ac}\u{e9}");
        // Malformed input never panics.
        let mut d = StreamDecoder::new(SHIFT_JIS);
        assert!(d.decode(b"\x81\xFF\xFF\x00", true).contains('\u{fffd}'));
    }

    #[test]
    fn stylesheet_decoding() {
        assert_eq!(
            decode_stylesheet(b"@charset \"windows-1251\"; a{}\xC0", None, None),
            "@charset \"windows-1251\"; a{}\u{410}"
        );
        assert_eq!(
            decode_stylesheet(b"a{}\xE9", Some("windows-1252"), None),
            "a{}\u{e9}"
        );
        assert_eq!(
            decode_stylesheet(b"a{}\xE9", None, Some(WINDOWS_1252)),
            "a{}\u{e9}"
        );
        assert_eq!(
            decode_stylesheet("a{}\u{e9}".as_bytes(), None, None),
            "a{}\u{e9}"
        );
    }
}
