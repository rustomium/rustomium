//! What the answer to a navigation becomes, in a tab as in a frame: a
//! document of some kind, a download, or nothing.

use encoding_rs::{Encoding, UTF_8};
use rustomium_bindings::policies::Policies;
use rustomium_net::{Headers, MimeType, NetError};
use rustomium_script::{FrameContent, FrameDocument};
use rustomium_url::Url;

use crate::{encoding, pages};

/// See the [module](self).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    /// The document that is there stays (`204`, `205`).
    Nothing,
    /// An attachment, or a type nothing here shows.
    Download,
    /// HTML.
    Html,
    /// XML of any kind, XHTML and SVG included.
    Xml,
    /// Text, shown as it is.
    Text,
    /// An image, shown by a document made for it.
    Image,
    /// A PDF, shown by the viewer.
    Pdf,
}

/// An answer by its status and headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    /// What it becomes.
    pub shown: Shown,
    /// Its MIME type (`text/html` if it names none, but `text/plain` if it
    /// says that this must not be guessed).
    pub essence: String,
    /// The `charset` of its type.
    pub charset: Option<String>,
}

impl Answer {
    /// The answer with this status and these headers.
    pub fn of(status: u16, headers: &Headers) -> Answer {
        let mime = headers
            .get("content-type")
            .and_then(|c| MimeType::parse(&c));
        let charset = mime
            .as_ref()
            .and_then(|m| m.parameter("charset").map(str::to_owned));
        let essence = match mime {
            Some(m) => m.essence(),
            None if headers.nosniff() => "text/plain".to_owned(),
            None => "text/html".to_owned(),
        };
        let attachment = headers
            .get("content-disposition")
            .is_some_and(|d| is_attachment(&d));
        let shown = if matches!(status, 204 | 205) {
            Shown::Nothing
        } else if attachment {
            Shown::Download
        } else {
            shown(&essence)
        };
        Answer {
            shown,
            essence,
            charset,
        }
    }
}

fn shown(essence: &str) -> Shown {
    if essence == "text/html" {
        Shown::Html
    } else if crate::pdf::is_pdf_mime(essence) {
        Shown::Pdf
    } else if matches!(essence, "text/xml" | "application/xml") || essence.ends_with("+xml") {
        Shown::Xml
    } else if essence.starts_with("text/")
        || matches!(essence, "application/json" | "application/javascript")
        || essence.ends_with("+json")
    {
        Shown::Text
    } else if essence.starts_with("image/") {
        Shown::Image
    } else {
        Shown::Download
    }
}

/// Whether a `Content-Disposition` value asks for a download.
fn is_attachment(value: &str) -> bool {
    value
        .split(';')
        .next()
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("attachment"))
}

/// Whether `X-Frame-Options` keeps the document at `url` out of a frame
/// below documents of the origins `ancestors` (`frame-ancestors` replaces
/// it).
///
/// <https://html.spec.whatwg.org/#the-x-frame-options-header>
pub fn frame_options_refuse(
    headers: &Headers,
    policies: &Policies,
    url: &str,
    ancestors: &[String],
) -> bool {
    if policies.csp.overrides_frame_options() {
        return false;
    }
    let Some(value) = headers.get_combined("x-frame-options") else {
        return false;
    };
    let mut values: Vec<String> = value
        .split(',')
        .map(|v| v.trim().to_ascii_lowercase())
        .collect();
    values.sort();
    values.dedup();
    match &values[..] {
        [one] if one == "deny" => true,
        [one] if one == "sameorigin" => {
            let own = Url::parse(url).map(|u| u.origin().ascii_serialization());
            own.is_err() || ancestors.iter().any(|a| Ok(a) != own.as_ref())
        }
        [_] => false,
        // (Contradictions refuse, nonsense does not.)
        several => several
            .iter()
            .any(|v| matches!(&**v, "deny" | "allowall" | "sameorigin")),
    }
}

/// What a [`FrameDocument`] shows that is not in its markup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameBody {
    /// Nothing.
    None,
    /// A PDF: the markup is still to be made of it.
    Pdf(Vec<u8>),
    /// The image at the document's URL.
    Image(Vec<u8>),
}

/// What an answer to the navigation of a frame below documents of the
/// origins `ancestors` becomes, and the bytes if it is a download
/// (`frame-ancestors` is the page's to check).
pub fn frame_document(
    status: u16,
    headers: &Headers,
    url: String,
    mut body: Vec<u8>,
    ancestors: &[String],
) -> (FrameDocument, FrameBody, Option<Vec<u8>>) {
    let answer = Answer::of(status, headers);
    if answer.shown == Shown::Download {
        let document = FrameDocument::none(url, FrameContent::Download);
        return (document, FrameBody::None, Some(body));
    }
    let policies = Policies::from_headers(&url, &|name| headers.get_combined(name));
    if frame_options_refuse(headers, &policies, &url, ancestors) {
        let page = pages::error_page(&url, &NetError::Blocked("X-Frame-Options".into()));
        return (FrameDocument::error(url, page), FrameBody::None, None);
    }
    let mut document = FrameDocument {
        policies,
        error_status: status >= 400,
        content_type: Some(answer.essence),
        ..FrameDocument::none(url, FrameContent::Made)
    };
    let charset = answer.charset.as_deref();
    let mut used = UTF_8;
    let mut rest = FrameBody::None;
    match answer.shown {
        Shown::Nothing | Shown::Download => document.content = FrameContent::Nothing,
        _ if document.error_status && body.is_empty() => {
            document.source = pages::http_error_page(&document.url, status);
            document.content_type = Some("text/html".into());
        }
        Shown::Html => {
            let start = &body[..body.len().min(encoding::PRESCAN_BYTES)];
            used = encoding::sniff_html(start, charset).encoding;
            document.content = FrameContent::Page;
            document.source = used.decode(&body).0.into_owned();
        }
        Shown::Xml => {
            document.content = FrameContent::Page;
            (document.source, document.decode_error, used) = encoding::decode_xml(&body, charset);
        }
        Shown::Text => {
            body.truncate(crate::document::MAX_TEXT_BODY);
            let text;
            (text, used) = decode_text(&body, charset);
            document.source = pages::text_document(&text);
        }
        Shown::Image => {
            document.source = pages::image_document(&document.url);
            rest = FrameBody::Image(body);
        }
        Shown::Pdf => rest = FrameBody::Pdf(body),
    }
    document.encoding = (used != UTF_8).then(|| used.name());
    (document, rest, None)
}

/// The text of a text document, and the encoding it is in: what its first
/// bytes or `charset` say, else UTF-8.
pub fn decode_text(bytes: &[u8], charset: Option<&str>) -> (String, &'static Encoding) {
    let encoding = encoding::bom(bytes)
        .or_else(|| charset.and_then(|c| Encoding::for_label(c.trim().as_bytes())))
        .unwrap_or(UTF_8);
    let (text, _, _) = encoding.decode(bytes);
    (text.into_owned(), encoding)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(status: u16, headers: &[(&str, &str)]) -> Answer {
        let mut h = Headers::default();
        for (n, v) in headers {
            h.append(n, *v);
        }
        Answer::of(status, &h)
    }

    #[test]
    fn types_and_statuses() {
        for (ct, shown) in [
            ("text/html; charset=utf-8", Shown::Html),
            ("application/xhtml+xml", Shown::Xml),
            ("image/svg+xml", Shown::Xml),
            ("text/plain", Shown::Text),
            ("text/css", Shown::Text),
            ("text/javascript", Shown::Text),
            ("application/ld+json", Shown::Text),
            ("image/png", Shown::Image),
            ("application/pdf", Shown::Pdf),
            ("application/octet-stream", Shown::Download),
            ("video/mp4", Shown::Download),
        ] {
            for status in [200, 403, 404, 500] {
                let a = answer(status, &[("content-type", ct)]);
                assert_eq!(a.shown, shown, "{status} {ct}");
            }
            for status in [204, 205] {
                let a = answer(status, &[("content-type", ct)]);
                assert_eq!(a.shown, Shown::Nothing, "{status} {ct}");
            }
            let disposition = ("content-disposition", "Attachment; filename=x");
            let a = answer(200, &[("content-type", ct), disposition]);
            assert_eq!(a.shown, Shown::Download, "{ct}");
        }
    }

    #[test]
    fn frame_options() {
        let refused = |value: &str, ancestors: &[&str]| {
            let mut h = Headers::default();
            h.append("x-frame-options", value);
            let ancestors: Vec<String> = ancestors.iter().map(|a| a.to_string()).collect();
            let url = "https://a.test/x";
            frame_options_refuse(&h, &Policies::default(), url, &ancestors)
        };
        let (own, other) = ("https://a.test", "https://b.test");
        assert!(refused("DENY", &[own]));
        assert!(refused("deny, DENY", &[own]));
        assert!(!refused("SameOrigin", &[own, own]));
        assert!(refused("SAMEORIGIN", &[other]));
        assert!(refused("SAMEORIGIN", &[other, own]));
        assert!(refused("SAMEORIGIN", &["null"]));
        assert!(refused("SAMEORIGIN, DENY", &[own]));
        assert!(!refused("nonsense", &[other]));
        assert!(!refused("nonsense, more", &[other]));
    }

    #[test]
    fn a_missing_type_is_html_unless_it_must_not_be_guessed() {
        let nosniff = ("x-content-type-options", "nosniff");
        assert_eq!(answer(200, &[]).shown, Shown::Html);
        assert_eq!(answer(200, &[("content-type", "html")]).shown, Shown::Html);
        for headers in [&[nosniff][..], &[("content-type", "html"), nosniff]] {
            let a = answer(200, headers);
            assert_eq!((a.shown, &*a.essence), (Shown::Text, "text/plain"));
        }
    }
}
