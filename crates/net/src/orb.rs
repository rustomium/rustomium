//! Opaque response blocking for no-CORS subresources, and blocking due to
//! `X-Content-Type-Options: nosniff`.
//!
//! - ORB (<https://github.com/annevk/orb>, as Chrome ships it, "ORB v0.1":
//!   sniffing without a JavaScript parse) applies to cross-origin `no-cors`
//!   responses for scripts, style sheets, fonts and text tracks: documents
//!   and data (HTML, XML, JSON, plain text) are a network error instead of
//!   reaching the renderer. Pages see what Chrome shows: an `error` event,
//!   not an HTML error page run as a script (`SyntaxError: unexpected '<'`).
//!   Images and media keep the simpler header-only check of
//!   [`crate::cors::withhold_opaque_body`].
//! - <https://fetch.spec.whatwg.org/#should-response-to-request-be-blocked-due-to-nosniff?>
//!   applies to every script and style sheet response, same-origin too.

use crate::headers::Headers;
use crate::mime::MimeType;
use crate::protocol::Destination;

/// Bytes of the (decoded) body sniffed before deciding (Chrome's
/// `net::kMaxBytesToSniff`).
pub(crate) const SNIFF_LEN: usize = 1024;

/// What the headers alone say about an opaque response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Allow,
    Block,
    /// Decide from the first [`SNIFF_LEN`] bytes ([`sniff_blocks`]).
    Sniff,
}

/// Whether ORB applies to an opaque response for `destination`.
pub(crate) fn applies(destination: Destination) -> bool {
    matches!(
        destination,
        Destination::Script | Destination::Style | Destination::Font | Destination::Track
    )
}

fn essence(headers: &Headers) -> Option<String> {
    let ct = headers.get_combined("content-type")?;
    MimeType::parse(&ct).map(|m| m.essence())
}

/// <https://fetch.spec.whatwg.org/#determine-nosniff>
pub(crate) fn nosniff(headers: &Headers) -> bool {
    headers
        .get_combined("x-content-type-options")
        .and_then(|v| v.split(',').next().map(|s| s.trim().to_owned()))
        .is_some_and(|v| v.eq_ignore_ascii_case("nosniff"))
}

/// <https://mimesniff.spec.whatwg.org/#javascript-mime-type>
pub(crate) fn is_javascript_mime(essence: &str) -> bool {
    matches!(
        essence,
        "application/ecmascript"
            | "application/javascript"
            | "application/x-ecmascript"
            | "application/x-javascript"
            | "text/ecmascript"
            | "text/javascript"
            | "text/javascript1.0"
            | "text/javascript1.1"
            | "text/javascript1.2"
            | "text/javascript1.3"
            | "text/javascript1.4"
            | "text/javascript1.5"
            | "text/jscript"
            | "text/livescript"
            | "text/x-ecmascript"
            | "text/x-javascript"
    )
}

/// <https://fetch.spec.whatwg.org/#should-response-to-request-be-blocked-due-to-nosniff?>
pub(crate) fn blocked_by_nosniff(destination: Destination, headers: &Headers) -> bool {
    if !nosniff(headers) {
        return false;
    }
    let mime = essence(headers);
    match destination {
        Destination::Script => !mime.as_deref().is_some_and(is_javascript_mime),
        Destination::Style => mime.as_deref() != Some("text/css"),
        _ => false,
    }
}

/// HTML, JSON or XML (not SVG): ORB's "opaque-blocklisted" types.
fn is_blocklisted(essence: &str) -> bool {
    essence == "text/html"
        || essence == "application/json"
        || essence == "text/json"
        || essence.ends_with("+json")
        || essence == "application/xml"
        || essence == "text/xml"
        || (essence.ends_with("+xml") && essence != "image/svg+xml")
}

/// <https://github.com/annevk/orb#opaque-blocklisted-never-sniffed-mime-type>
fn is_never_sniffed(essence: &str) -> bool {
    matches!(
        essence,
        "application/gzip"
            | "application/msexcel"
            | "application/mspowerpoint"
            | "application/msword"
            | "application/msword-template"
            | "application/pdf"
            | "application/vnd.ces-quickpoint"
            | "application/vnd.ces-quicksheet"
            | "application/vnd.ces-quickword"
            | "application/vnd.ms-excel"
            | "application/vnd.ms-excel.sheet.macroenabled.12"
            | "application/vnd.ms-powerpoint"
            | "application/vnd.ms-powerpoint.presentation.macroenabled.12"
            | "application/vnd.ms-word"
            | "application/vnd.ms-word.document.12"
            | "application/vnd.ms-word.document.macroenabled.12"
            | "application/vnd.msword"
            | "application/vnd.presentation-openxml"
            | "application/vnd.presentation-openxmlm"
            | "application/vnd.spreadsheet-openxml"
            | "application/vnd.wordprocessing-openxml"
            | "application/x-gzip"
            | "application/x-protobuf"
            | "application/x-protobuffer"
            | "application/zip"
            | "multipart/byteranges"
            | "multipart/signed"
            | "text/event-stream"
            | "text/csv"
    ) || essence.starts_with("application/vnd.openxmlformats-officedocument.")
}

/// The header part of ORB for an opaque response (status and headers).
pub(crate) fn check(status: u16, headers: &Headers) -> Verdict {
    let Some(mime) = essence(headers) else {
        return Verdict::Allow;
    };
    if is_never_sniffed(&mime) {
        return Verdict::Block;
    }
    let protected = is_blocklisted(&mime) || mime == "text/plain";
    if !protected {
        return Verdict::Allow;
    }
    if nosniff(headers) || status == 206 {
        return Verdict::Block;
    }
    Verdict::Sniff
}

/// Whether the start of a body labelled HTML, XML, JSON or plain text is
/// such a document (Chrome's CORB sniffers: HTML tags, `<?xml`, a JSON
/// object, or a JSON parser breaker such as `)]}'`). A body that only
/// might be one (too short to tell) is allowed.
pub(crate) fn sniff_blocks(data: &[u8]) -> bool {
    let data = data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(data);
    sniff_html(data) || sniff_xml(data) || sniff_json(data) || sniff_parser_breaker(data)
}

fn skip_ws(data: &[u8]) -> &[u8] {
    let n = data
        .iter()
        .take_while(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c'))
        .count();
    &data[n..]
}

fn starts_with_ignore_case(data: &[u8], prefix: &[u8]) -> bool {
    data.len() >= prefix.len() && data[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// The tag signatures of the HTML sniffer (each followed by a space or `>`).
const HTML_TAGS: &[&[u8]] = &[
    b"<!doctype html",
    b"<script",
    b"<html",
    b"<head",
    b"<iframe",
    b"<h1",
    b"<div",
    b"<font",
    b"<table",
    b"<a",
    b"<style",
    b"<title",
    b"<b",
    b"<body",
    b"<br",
    b"<p",
];

fn sniff_html(mut data: &[u8]) -> bool {
    loop {
        data = skip_ws(data);
        if let Some(rest) = data.strip_prefix(b"<!--") {
            // Skip a comment; one that does not end within the sniffed
            // bytes is inconclusive.
            match rest.windows(3).position(|w| w == b"-->") {
                Some(i) => data = &rest[i + 3..],
                None => return false,
            }
            continue;
        }
        return HTML_TAGS.iter().any(|tag| {
            starts_with_ignore_case(data, tag)
                && matches!(
                    data.get(tag.len()),
                    Some(b' ' | b'>' | b'\t' | b'\n' | b'\r')
                )
        });
    }
}

fn sniff_xml(data: &[u8]) -> bool {
    starts_with_ignore_case(skip_ws(data), b"<?xml")
}

/// `{`, then a string, then `:` (CORB's JSON object sniffer).
fn sniff_json(data: &[u8]) -> bool {
    let Some(rest) = skip_ws(data).strip_prefix(b"{") else {
        return false;
    };
    let Some(rest) = skip_ws(rest).strip_prefix(b"\"") else {
        return false;
    };
    let mut i = 0;
    while i < rest.len() {
        match rest[i] {
            b'\\' => i += 2,
            b'"' => return skip_ws(&rest[i + 1..]).first() == Some(&b':'),
            b'\n' | b'\r' => return false,
            _ => i += 1,
        }
    }
    false
}

fn sniff_parser_breaker(data: &[u8]) -> bool {
    let data = skip_ws(data);
    [
        &b")]}'"[..],
        b"{}&&",
        b"{} &&",
        b"for(;;);",
        b"while(1);",
        b"while (1);",
    ]
    .iter()
    .any(|p| data.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(list: &[(&str, &str)]) -> Headers {
        let mut h = Headers::new();
        for (k, v) in list {
            h.append(k, v.as_bytes());
        }
        h
    }

    #[test]
    fn header_verdicts() {
        let ct = |v: &str| headers(&[("content-type", v)]);
        assert_eq!(check(200, &ct("text/javascript")), Verdict::Allow);
        assert_eq!(check(200, &ct("application/octet-stream")), Verdict::Allow);
        assert_eq!(check(200, &headers(&[])), Verdict::Allow);
        assert_eq!(check(200, &ct("image/svg+xml")), Verdict::Allow);
        assert_eq!(check(200, &ct("text/html; charset=utf-8")), Verdict::Sniff);
        assert_eq!(check(200, &ct("application/ld+json")), Verdict::Sniff);
        assert_eq!(check(200, &ct("text/plain")), Verdict::Sniff);
        assert_eq!(check(206, &ct("text/html")), Verdict::Block);
        assert_eq!(check(200, &ct("application/pdf")), Verdict::Block);
        assert_eq!(check(200, &ct("application/zip")), Verdict::Block);
        let h = headers(&[
            ("content-type", "text/html"),
            ("X-Content-Type-Options", "NoSniff"),
        ]);
        assert_eq!(check(200, &h), Verdict::Block);
    }

    #[test]
    fn sniffers() {
        // The error page scripts.kataweb.it serves for a script URL.
        assert!(sniff_blocks(
            b"\n\n<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<!DOCTYPE html PUBLIC"
        ));
        assert!(sniff_blocks(b"<!DOCTYPE html><html>"));
        assert!(sniff_blocks(b"  <!-- x --> <html lang=en>"));
        assert!(sniff_blocks(b"\xEF\xBB\xBF<p>hi"));
        assert!(sniff_blocks(b"{\"a\": 1}"));
        assert!(sniff_blocks(b"{ \"a\\\"b\" :"));
        assert!(sniff_blocks(b")]}'\n[1]"));
        assert!(sniff_blocks(b"for(;;);{}"));
        // JavaScript (also mislabelled) is not blocked.
        assert!(!sniff_blocks(b"var a = 1; document.write('<p>x</p>');"));
        assert!(!sniff_blocks(b"<!-- unterminated comment"));
        assert!(!sniff_blocks(b"(function(){})()"));
        assert!(!sniff_blocks(b"{a: 1}"));
        assert!(!sniff_blocks(b"<pre"));
        assert!(!sniff_blocks(b"<bogus>"));
    }

    #[test]
    fn nosniff_blocks_wrong_types() {
        let h = |ct: &str| {
            headers(&[
                ("content-type", ct),
                ("x-content-type-options", "nosniff, x"),
            ])
        };
        assert!(blocked_by_nosniff(Destination::Script, &h("text/html")));
        assert!(blocked_by_nosniff(Destination::Script, &h("text/plain")));
        assert!(!blocked_by_nosniff(
            Destination::Script,
            &h("application/javascript; charset=utf-8")
        ));
        assert!(blocked_by_nosniff(Destination::Style, &h("text/plain")));
        assert!(!blocked_by_nosniff(Destination::Style, &h("text/css")));
        assert!(!blocked_by_nosniff(Destination::Image, &h("text/html")));
        let plain = headers(&[("content-type", "text/html")]);
        assert!(!blocked_by_nosniff(Destination::Script, &plain));
    }
}
