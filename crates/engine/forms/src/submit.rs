//! Form submission (HTML §4.10.21): constructing the entry list, the
//! `application/x-www-form-urlencoded`, `multipart/form-data` and
//! `text/plain` encodings, and planning the navigation (action URL,
//! method, target, body).
//!
//! File inputs contribute one entry per selected file (the browser process
//! read the files the user picked; see `rustomium_dom::forms::SelectedFile`),
//! or one empty file entry when none is selected.

use std::sync::Arc;

use encoding_rs::{Encoding, UTF_8};
use rustomium_dom::{Dom, FormDatum, FormValue, NodeId};
use rustomium_url::Url;

use crate::owner;
use crate::types::{ControlKind, InputType, control_kind, is_submit_button};
use crate::value;

/// The file of a file entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryFile {
    /// The MIME type (`application/octet-stream` when unknown).
    pub mime: String,
    /// The contents.
    pub data: Arc<[u8]>,
}

/// One entry of an entry list (`FormData` / submission).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The name.
    pub name: String,
    /// The (string) value; for a file entry, the file name.
    pub value: String,
    /// The file of a file entry (`None`: a string entry).
    pub file: Option<EntryFile>,
}

impl Entry {
    /// A string entry.
    pub fn new(name: &str, value: impl Into<String>) -> Entry {
        Entry {
            name: name.to_owned(),
            value: value.into(),
            file: None,
        }
    }

    /// A file entry.
    pub fn file(name: &str, filename: &str, mime: &str, data: Arc<[u8]>) -> Entry {
        let mime = if mime.is_empty() {
            "application/octet-stream"
        } else {
            mime
        };
        Entry {
            name: name.to_owned(),
            value: filename.to_owned(),
            file: Some(EntryFile {
                mime: mime.to_owned(),
                data,
            }),
        }
    }
}

/// Constructs the entry list of `form` with an optional `submitter`
/// (UTF-8: the `_charset_` control's value, as for `new FormData(form)`).
///
/// <https://html.spec.whatwg.org/multipage/form-control-infrastructure.html#constructing-the-form-data-set>
pub fn entry_list(dom: &Dom, form: NodeId, submitter: Option<NodeId>) -> Vec<Entry> {
    entry_list_with_charset(dom, form, submitter, "UTF-8")
}

/// [`entry_list`] for a submission in the encoding named `charset` (the
/// value of a hidden `_charset_` control).
pub fn entry_list_with_charset(
    dom: &Dom,
    form: NodeId,
    submitter: Option<NodeId>,
    charset: &str,
) -> Vec<Entry> {
    let mut out = Vec::new();
    for el in owner::listed_elements(dom, form) {
        if !crate::types::is_submittable(dom, el)
            || dom
                .ancestors(el)
                .any(|a| crate::types::is_html(dom, a, "datalist"))
            || owner::is_disabled(dom, el)
        {
            continue;
        }
        let kind = control_kind(dom, el);
        // https://html.spec.whatwg.org/multipage/custom-elements.html#face-entry-construction
        if let Some(form) = dom.form_associated(el) {
            let mut push = |name: &str, v: &FormDatum| {
                out.push(match v {
                    FormDatum::Text(s) => Entry::new(name, s.as_str()),
                    FormDatum::File(f) => Entry::file(name, &f.name, &f.mime, f.data.clone()),
                });
            };
            match &form.value {
                FormValue::None => {}
                FormValue::One(v) => {
                    if let Some(name) = dom.get_attribute(el, "name").filter(|n| !n.is_empty()) {
                        push(name, v);
                    }
                }
                FormValue::Entries(list) => list.iter().for_each(|(n, v)| push(n, v)),
            }
            continue;
        }
        let is_button = matches!(
            kind,
            Some(ControlKind::Button(_))
                | Some(ControlKind::Input(
                    InputType::Submit | InputType::Reset | InputType::Button | InputType::Image
                ))
        );
        if is_button && Some(el) != submitter {
            continue;
        }
        if let Some(ControlKind::Input(InputType::Checkbox | InputType::Radio)) = kind
            && !value::checked(dom, el)
        {
            continue;
        }
        if let Some(ControlKind::Input(InputType::Image)) = kind {
            let name = dom.get_attribute(el, "name").unwrap_or("");
            let (x, y) = if name.is_empty() {
                ("x".to_owned(), "y".to_owned())
            } else {
                (format!("{name}.x"), format!("{name}.y"))
            };
            out.push(Entry::new(&x, "0"));
            out.push(Entry::new(&y, "0"));
            continue;
        }
        let Some(name) = dom.get_attribute(el, "name").filter(|n| !n.is_empty()) else {
            continue;
        };
        match kind {
            Some(ControlKind::Select) => {
                for o in value::selected_options(dom, el) {
                    if !value::option_disabled(dom, o) {
                        out.push(Entry::new(name, value::option_value(dom, o)));
                    }
                }
            }
            Some(ControlKind::Input(InputType::Checkbox | InputType::Radio)) => {
                out.push(Entry::new(
                    name,
                    dom.get_attribute(el, "value").unwrap_or("on"),
                ));
            }
            Some(ControlKind::Input(InputType::File)) => {
                // https://html.spec.whatwg.org/multipage/form-control-infrastructure.html#constructing-the-form-data-set
                // step 5.8: one entry per selected file, or an empty one.
                let files = dom.control_state(el).map(|s| s.files.as_slice());
                match files {
                    Some(files) if !files.is_empty() => {
                        for f in files {
                            out.push(Entry::file(name, &f.name, &f.mime, f.data.clone()));
                        }
                    }
                    _ => out.push(Entry::file(
                        name,
                        "",
                        "application/octet-stream",
                        Arc::from([]),
                    )),
                }
            }
            Some(ControlKind::Input(InputType::Hidden))
                if name.eq_ignore_ascii_case("_charset_") =>
            {
                out.push(Entry::new(name, charset));
            }
            _ => out.push(Entry::new(name, value::value(dom, el))),
        }
        let dirname_applies = matches!(
            kind,
            Some(ControlKind::TextArea)
                | Some(ControlKind::Input(
                    InputType::Text
                        | InputType::Search
                        | InputType::Hidden
                        | InputType::Tel
                        | InputType::Url
                        | InputType::Email
                        | InputType::Password
                        | InputType::Submit
                        | InputType::Reset
                        | InputType::Button
                ))
        );
        if dirname_applies
            && let Some(d) = dom.get_attribute(el, "dirname").filter(|d| !d.is_empty())
        {
            out.push(Entry::new(d, "ltr"));
        }
    }
    out
}

fn crlf(s: &str) -> String {
    s.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\r\n")
}

/// The encoding of a form submission ("picking an encoding for the form"):
/// the first label of `accept-charset` that names an encoding (UTF-8 when
/// none does), else the document's encoding; UTF-16 and `replacement`
/// submit as UTF-8 (their output encoding).
///
/// <https://html.spec.whatwg.org/multipage/form-control-infrastructure.html#picking-an-encoding-for-the-form>
pub fn form_encoding(dom: &Dom, form: NodeId) -> &'static Encoding {
    let encoding = match dom.get_attribute(form, "accept-charset") {
        Some(labels) => labels
            .split(|c: char| c.is_ascii_whitespace() || c == ',')
            .filter(|l| !l.is_empty())
            .find_map(|l| Encoding::for_label(l.as_bytes()))
            .unwrap_or(UTF_8),
        None => document_encoding(dom, dom.node_document(form)),
    };
    encoding.output_encoding()
}

/// The character encoding of `doc` (UTF-8 when unknown).
pub fn document_encoding(dom: &Dom, doc: NodeId) -> &'static Encoding {
    dom.document_data(doc)
        .and_then(|d| d.encoding)
        .and_then(|name| Encoding::for_label(name.as_bytes()))
        .unwrap_or(UTF_8)
}

/// `s` in `encoding`; characters it cannot represent become `&#NNNN;`
/// references (the HTML form submission convention).
pub fn encode(s: &str, encoding: &'static Encoding) -> Vec<u8> {
    if encoding == UTF_8 {
        return s.as_bytes().to_vec();
    }
    let (bytes, _, _) = encoding.encode(s);
    bytes.into_owned()
}

/// `application/x-www-form-urlencoded` serialization (line breaks
/// normalized to CRLF first).
pub fn urlencode(entries: &[Entry]) -> String {
    urlencode_in(entries, UTF_8)
}

/// [`urlencode`] in `encoding`.
pub fn urlencode_in(entries: &[Entry], encoding: &'static Encoding) -> String {
    use rustomium_url::percent::{EncodeSet, percent_encode_bytes};
    let mut out = String::new();
    for e in entries {
        if !out.is_empty() {
            out.push('&');
        }
        let name = encode(&crlf(&e.name), encoding);
        let value = encode(&crlf(&e.value), encoding);
        out.push_str(&percent_encode_bytes(
            &name,
            EncodeSet::FormUrlencoded,
            true,
        ));
        out.push('=');
        out.push_str(&percent_encode_bytes(
            &value,
            EncodeSet::FormUrlencoded,
            true,
        ));
    }
    out
}

/// `text/plain` encoding.
pub fn text_plain(entries: &[Entry]) -> String {
    let mut out = String::new();
    for e in entries {
        out.push_str(&crlf(&e.name));
        out.push('=');
        out.push_str(&crlf(&e.value));
        out.push_str("\r\n");
    }
    out
}

fn escape_multipart_name(s: &str) -> String {
    crlf(s)
        .replace('\n', "%0A")
        .replace('\r', "%0D")
        .replace('"', "%22")
}

/// `multipart/form-data` encoding with `boundary`.
pub fn multipart(entries: &[Entry], boundary: &str) -> Vec<u8> {
    multipart_in(entries, boundary, UTF_8)
}

/// [`multipart`] with names, values and file names in `encoding`.
pub fn multipart_in(entries: &[Entry], boundary: &str, encoding: &'static Encoding) -> Vec<u8> {
    let mut out = Vec::new();
    for e in entries {
        out.extend_from_slice(b"--");
        out.extend_from_slice(boundary.as_bytes());
        out.extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"");
        out.extend_from_slice(&encode(&escape_multipart_name(&e.name), encoding));
        out.push(b'"');
        match &e.file {
            Some(f) => {
                // File names are escaped like names, without normalizing
                // line breaks first.
                let filename = e
                    .value
                    .replace('\n', "%0A")
                    .replace('\r', "%0D")
                    .replace('"', "%22");
                out.extend_from_slice(b"; filename=\"");
                out.extend_from_slice(&encode(&filename, encoding));
                out.extend_from_slice(b"\"\r\nContent-Type: ");
                out.extend_from_slice(f.mime.as_bytes());
                out.extend_from_slice(b"\r\n\r\n");
                out.extend_from_slice(&f.data);
            }
            None => {
                out.extend_from_slice(b"\r\n\r\n");
                out.extend_from_slice(&encode(&crlf(&e.value), encoding));
            }
        }
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"--");
    out.extend_from_slice(boundary.as_bytes());
    out.extend_from_slice(b"--\r\n");
    out
}

/// A fresh multipart boundary.
pub fn new_boundary() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("----rustOmiumFormBoundary{:016x}", (t as u64) ^ 0x5DEECE66D)
}

/// The submission method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// `get`
    Get,
    /// `post`
    Post,
    /// `dialog`
    Dialog,
}

/// The form encoding type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enctype {
    /// `application/x-www-form-urlencoded`
    UrlEncoded,
    /// `multipart/form-data`
    Multipart,
    /// `text/plain`
    TextPlain,
}

impl Enctype {
    fn parse(v: Option<&str>) -> Enctype {
        match v.map(str::to_ascii_lowercase).as_deref() {
            Some("multipart/form-data") => Enctype::Multipart,
            Some("text/plain") => Enctype::TextPlain,
            _ => Enctype::UrlEncoded,
        }
    }

    /// The keyword (`form.enctype`).
    pub fn as_str(self) -> &'static str {
        match self {
            Enctype::UrlEncoded => "application/x-www-form-urlencoded",
            Enctype::Multipart => "multipart/form-data",
            Enctype::TextPlain => "text/plain",
        }
    }
}

fn parse_method(v: Option<&str>) -> Method {
    match v.map(str::to_ascii_lowercase).as_deref() {
        Some("post") => Method::Post,
        Some("dialog") => Method::Dialog,
        _ => Method::Get,
    }
}

/// An attribute of the submitter (`formaction`, …) if it is a submit
/// button with that attribute, else the form's (`action`, …).
fn overridden<'a>(
    dom: &'a Dom,
    form: NodeId,
    submitter: Option<NodeId>,
    submitter_attr: &str,
    form_attr: &str,
) -> Option<&'a str> {
    submitter
        .filter(|&s| is_submit_button(dom, s))
        .and_then(|s| dom.get_attribute(s, submitter_attr))
        .or_else(|| dom.get_attribute(form, form_attr))
}

/// The name of the window a submission of `form` navigates: what the form
/// or the button says, else what the document's `<base>` does.
///
/// <https://html.spec.whatwg.org/multipage/semantics.html#get-an-element's-target>
fn target_of(dom: &Dom, form: NodeId, submitter: Option<NodeId>) -> String {
    let own = overridden(dom, form, submitter, "formtarget", "target");
    let target = own.or_else(|| {
        let document = dom.node_document(form);
        dom.descendants(document)
            .filter(|&n| crate::types::is_html(dom, n, "base"))
            .find_map(|n| dom.get_attribute(n, "target"))
    });
    match target {
        // (Markup left open by an injection: its name tells nobody.)
        Some(t) if t.contains(['\n', '\t']) && t.contains('<') => "_blank".to_owned(),
        t => t.unwrap_or("").to_owned(),
    }
}

/// The form's method (`form.method`).
pub fn form_method(dom: &Dom, form: NodeId, submitter: Option<NodeId>) -> Method {
    parse_method(overridden(dom, form, submitter, "formmethod", "method"))
}

/// The form's encoding (`form.enctype`).
pub fn form_enctype(dom: &Dom, form: NodeId, submitter: Option<NodeId>) -> Enctype {
    Enctype::parse(overridden(dom, form, submitter, "formenctype", "enctype"))
}

/// Whether submission skips validation (`novalidate` / `formnovalidate`).
pub fn no_validate(dom: &Dom, form: NodeId, submitter: Option<NodeId>) -> bool {
    submitter
        .filter(|&s| is_submit_button(dom, s))
        .is_some_and(|s| dom.has_attribute(s, "formnovalidate"))
        || dom.has_attribute(form, "novalidate")
}

/// The form's action URL (`form.action`): the `action` / `formaction`
/// attribute resolved against `base`, or the document URL when missing or
/// empty.
pub fn action_url(
    dom: &Dom,
    form: NodeId,
    submitter: Option<NodeId>,
    base: &Url,
    document_url: &Url,
) -> Option<Url> {
    match overridden(dom, form, submitter, "formaction", "action") {
        // Parsed with the document's encoding (the query of a legacy
        // encoded document's action is in that encoding).
        Some(a) if !a.trim().is_empty() => {
            let encoding = document_encoding(dom, dom.node_document(form));
            if encoding == UTF_8 {
                base.join(a.trim()).ok()
            } else {
                Url::parse_with_encoding(a.trim(), Some(base), &|q| encode(q, encoding)).ok()
            }
        }
        _ => Some(document_url.clone()),
    }
}

/// A planned form submission navigation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submission {
    /// The URL to navigate to (with the query for GET).
    pub url: String,
    /// The method.
    pub method: Method,
    /// The request body (POST).
    pub body: Option<Vec<u8>>,
    /// The `Content-Type` of the body.
    pub content_type: Option<String>,
    /// The target browsing context name (`_blank`, …; empty for self).
    pub target: String,
}

/// Plans the submission of `form` (HTML §4.10.21.3 steps after the
/// `submit` event and validation): which URL to navigate to, with which
/// method and body. `None` if nothing is to be navigated (`dialog`
/// method, unsupported schemes).
pub fn plan(
    dom: &Dom,
    form: NodeId,
    submitter: Option<NodeId>,
    base: &Url,
    document_url: &Url,
) -> Option<Submission> {
    let charset = form_encoding(dom, form).name();
    let entries = entry_list_with_charset(dom, form, submitter, charset);
    plan_with(dom, form, submitter, base, document_url, &entries)
}

/// [`plan`] with the entry list already constructed (scripts saw it in
/// the `formdata` event and may have changed it).
pub fn plan_with(
    dom: &Dom,
    form: NodeId,
    submitter: Option<NodeId>,
    base: &Url,
    document_url: &Url,
    entries: &[Entry],
) -> Option<Submission> {
    let mut url = action_url(dom, form, submitter, base, document_url)?;
    let method = form_method(dom, form, submitter);
    if method == Method::Dialog {
        return None;
    }
    let enctype = form_enctype(dom, form, submitter);
    let target = target_of(dom, form, submitter);
    let encoding = form_encoding(dom, form);
    let scheme = url.scheme().to_ascii_lowercase();
    // Schemes the table in the spec does not list behave "in a manner
    // analogous" to similar ones: GET mutates the action URL as for http
    // (as Chrome does, e.g. `rustomium:` internal pages' forms). Whether
    // the navigation is allowed is decided by the browser, not here.
    let other_get = method == Method::Get
        && !matches!(scheme.as_str(), "http" | "https" | "javascript" | "mailto");
    match (scheme.as_str(), method) {
        _ if other_get => {
            url.set_search(&urlencode_in(entries, encoding));
            Some(Submission {
                url: url.href(),
                method: Method::Get,
                body: None,
                content_type: None,
                target,
            })
        }
        // ("Get action URL")
        ("javascript", _) => Some(Submission {
            url: url.href(),
            method: Method::Get,
            body: None,
            content_type: None,
            target,
        }),
        ("http" | "https", Method::Get) | ("data" | "file", Method::Post) => {
            // "Mutate action URL" (POST to file:/data: just gets the action).
            if method == Method::Get {
                // (Without entries the query is empty, but there.)
                url.set_search(&format!("?{}", urlencode_in(entries, encoding)));
            }
            Some(Submission {
                url: url.href(),
                method: Method::Get,
                body: None,
                content_type: None,
                target,
            })
        }
        ("http" | "https", Method::Post) => {
            let (body, ct) = match enctype {
                Enctype::UrlEncoded => (
                    urlencode_in(entries, encoding).into_bytes(),
                    Enctype::UrlEncoded.as_str().to_owned(),
                ),
                Enctype::TextPlain => (
                    encode(&text_plain(entries), encoding),
                    Enctype::TextPlain.as_str().to_owned(),
                ),
                Enctype::Multipart => {
                    let b = new_boundary();
                    (
                        multipart_in(entries, &b, encoding),
                        format!("multipart/form-data; boundary={b}"),
                    )
                }
            };
            Some(Submission {
                url: url.href(),
                method: Method::Post,
                body: Some(body),
                content_type: Some(ct),
                target,
            })
        }
        ("mailto", _) => {
            let body = match enctype {
                Enctype::TextPlain => text_plain(entries),
                _ => urlencode_in(entries, encoding),
            };
            if method == Method::Get {
                url.set_search(&urlencode_in(entries, encoding));
            } else {
                url.set_search(&urlencode(&[Entry::new("body", body)]));
            }
            Some(Submission {
                url: url.href(),
                method: Method::Get,
                body: None,
                content_type: None,
                target,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(n: &str, v: &str) -> Entry {
        Entry::new(n, v)
    }

    #[test]
    fn urlencoded() {
        let list = [e("q", "a b&c"), e("x", "line1\nline2"), e("é", "ü")];
        assert_eq!(
            urlencode(&list),
            "q=a+b%26c&x=line1%0D%0Aline2&%C3%A9=%C3%BC"
        );
    }

    #[test]
    fn plain_and_multipart() {
        let list = [e("a", "1"), e("b\"n", "x\ny")];
        assert_eq!(text_plain(&list), "a=1\r\nb\"n=x\r\ny\r\n");
        let body = String::from_utf8(multipart(&list, "XX")).expect("utf8");
        assert_eq!(
            body,
            "--XX\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n1\r\n\
             --XX\r\nContent-Disposition: form-data; name=\"b%22n\"\r\n\r\nx\r\ny\r\n--XX--\r\n"
        );
    }

    #[test]
    fn multipart_files() {
        let list = [
            Entry::file("f", "a\"b.bin", "", Arc::from(&[0u8, 0xff, b'\n'][..])),
            Entry::file("g", "", "application/octet-stream", Arc::from([])),
        ];
        let body = multipart(&list, "B");
        let mut want =
            b"--B\r\nContent-Disposition: form-data; name=\"f\"; filename=\"a%22b.bin\"\r\n\
              Content-Type: application/octet-stream\r\n\r\n"
                .to_vec();
        want.extend_from_slice(&[0, 0xff, b'\n']);
        want.extend_from_slice(
            b"\r\n--B\r\nContent-Disposition: form-data; name=\"g\"; filename=\"\"\r\n\
              Content-Type: application/octet-stream\r\n\r\n\r\n--B--\r\n",
        );
        assert_eq!(body, want);
        // The other encodings use the file name.
        assert_eq!(urlencode(&list), "f=a%22b.bin&g=");
        assert_eq!(text_plain(&list[..1]), "f=a\"b.bin\r\n");
    }

    #[test]
    fn targets() {
        let (dom, document) = Dom::parse_html(
            "<base target=kid><form id=a></form><form id=b target=_self><button formtarget=other></button></form>\
             <form id=c target='x\n<'></form>",
            rustomium_dom::ParseOptions::default(),
        );
        let named = |tag: &str| -> Vec<NodeId> {
            let all = dom.descendants(document);
            all.filter(|&n| crate::types::is_html(&dom, n, tag))
                .collect()
        };
        let (forms, button) = (named("form"), named("button")[0]);
        assert_eq!(target_of(&dom, forms[0], None), "kid");
        assert_eq!(target_of(&dom, forms[1], None), "_self");
        assert_eq!(target_of(&dom, forms[1], Some(button)), "other");
        assert_eq!(target_of(&dom, forms[2], None), "_blank");
    }
}
