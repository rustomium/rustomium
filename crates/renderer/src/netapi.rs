//! The request policy of `fetch()` and `XMLHttpRequest` (Fetch Standard).
//!
//! The renderer only shapes the request; the **network service enforces
//! CORS** (see `rustomium_net::cors`), so a compromised renderer cannot read
//! cross-origin data the server did not allow:
//!
//! - The request carries the document's origin, the request mode (`cors`,
//!   `no-cors`, `same-origin`) and the credentials mode; forbidden headers
//!   are dropped here and rejected again by the service's validation.
//! - **Cross-origin `cors`** requests get a preflight from the service when
//!   they are not simple (non-safelisted method or headers), with a
//!   preflight cache; every response and redirect hop is CORS-checked and
//!   the headers are filtered to the safelisted and exposed ones.
//! - **`no-cors`** cross-origin responses come back opaque (status 0, no
//!   headers, no body); **`same-origin`** rejects cross-origin URLs.
//! - Mixed content (`http:` from an `https:` document) is blocked here, and
//!   `file:` URLs only load from `file:` documents.

use rustomium_net::{
    CredentialsMode, Destination, FetchRequest, RequestMode, Response, ResponseType,
};
use rustomium_script::{NetRequest, NetResponse};
use rustomium_url::Url;

/// A request that passed the policy.
#[derive(Debug, Clone)]
pub(crate) struct Prepared {
    pub(crate) request: FetchRequest,
    /// `file:` / `data:` responses are always basic.
    local: bool,
    /// See [`NetRequest::skip_service_worker`].
    pub(crate) skip_service_worker: bool,
    /// See [`NetRequest::keepalive`].
    pub(crate) keepalive: bool,
}

const FORBIDDEN_HEADERS: &[&str] = &[
    "accept-charset",
    "accept-encoding",
    "access-control-request-headers",
    "access-control-request-method",
    "connection",
    "content-length",
    "cookie",
    "cookie2",
    "date",
    "dnt",
    "expect",
    "host",
    "keep-alive",
    "origin",
    "referer",
    "set-cookie",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "via",
];

fn forbidden(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    FORBIDDEN_HEADERS.contains(&n.as_str()) || n.starts_with("proxy-") || n.starts_with("sec-")
}

fn referrer(document: &Url, target: &Url) -> Option<String> {
    if !matches!(document.scheme(), "http" | "https") {
        return None;
    }
    let doc_origin = document.origin();
    if target.origin() == doc_origin {
        let mut r = document.without_fragment();
        r.set_username("");
        r.set_password("");
        Some(r.href())
    } else if document.scheme() == "https" && target.scheme() == "http" {
        None
    } else {
        Some(format!("{}/", doc_origin.ascii_serialization()))
    }
}

/// Applies the policy to a script's request.
pub(crate) fn prepare(document: &Url, req: &NetRequest) -> Result<Prepared, String> {
    let url = Url::parse(&req.url).map_err(|_| format!("invalid URL {}", req.url))?;
    let method = req.method.clone();
    if ["CONNECT", "TRACE", "TRACK"]
        .iter()
        .any(|m| m.eq_ignore_ascii_case(&method))
    {
        return Err(format!("the {method} method is forbidden"));
    }
    let headers: Vec<(String, String)> = req
        .headers
        .iter()
        .filter(|(k, _)| !forbidden(k))
        .cloned()
        .collect();
    let mut request = FetchRequest::get(url.href())
        .with_method(method.clone())
        .with_destination(Destination::Other)
        .with_integrity(&req.integrity)
        .with_csp(req.csp.clone());
    for (k, v) in &headers {
        request = request.with_header(k, v);
    }
    if let Some(body) = &req.body
        && method != "GET"
        && method != "HEAD"
    {
        request = request.with_body(body.clone());
    }
    request.referrer = referrer(document, &url);
    match url.scheme() {
        "data" => {
            return Ok(Prepared {
                request: request.with_credentials(CredentialsMode::Omit),
                local: true,
                skip_service_worker: true,
                keepalive: false,
            });
        }
        "file" => {
            if document.scheme() != "file" {
                return Err("file: URLs can only be fetched from file: documents".into());
            }
            // The network service only loads file: URLs for document
            // destinations (the browser-side policy for local pages).
            let mut request = request.with_destination(Destination::Document);
            request.method = "GET".into();
            request.body = None;
            request.mode = RequestMode::Navigate;
            return Ok(Prepared {
                request,
                local: true,
                skip_service_worker: true,
                keepalive: false,
            });
        }
        "http" | "https" => {}
        s if rustomium_net::is_custom_scheme(s) => {
            // Embedder schemes: only from documents of the same scheme;
            // the embedder's handler answers (always a basic response).
            if document.scheme() != s {
                return Err(format!("{s}: URLs can only be fetched from {s}: documents"));
            }
            return Ok(Prepared {
                request: request.with_credentials(CredentialsMode::Omit),
                local: true,
                skip_service_worker: true,
                keepalive: false,
            });
        }
        other => return Err(format!("the {other}: scheme is not supported by fetch()")),
    }
    if document.scheme() == "https" && url.scheme() == "http" {
        return Err(format!(
            "Mixed Content: the page was loaded over HTTPS, but requested an insecure resource '{}'",
            url.href()
        ));
    }
    let mode = match req.mode.as_str() {
        "same-origin" => RequestMode::SameOrigin,
        "no-cors" => RequestMode::NoCors,
        _ => RequestMode::Cors,
    };
    if mode == RequestMode::NoCors && !matches!(method.as_str(), "GET" | "HEAD" | "POST") {
        return Err(format!("'{method}' is unsupported in no-cors mode"));
    }
    let credentials = match req.credentials.as_str() {
        "omit" => CredentialsMode::Omit,
        "include" => CredentialsMode::Include,
        _ => CredentialsMode::SameOrigin,
    };
    request.mode = mode;
    request.credentials = credentials;
    // The Fetch cache mode (`fetch(url, {cache})`); the network service's
    // HTTP cache implements all six.
    request.cache = match req.cache.as_str() {
        "" => rustomium_net::CacheMode::Default,
        c => {
            rustomium_net::CacheMode::parse(c).ok_or_else(|| format!("invalid cache mode '{c}'"))?
        }
    };
    if request.cache == rustomium_net::CacheMode::OnlyIfCached && mode != RequestMode::SameOrigin {
        return Err("'only-if-cached' can be set only with 'same-origin' mode".into());
    }
    request.origin = Some(if req.origin.is_empty() {
        document.origin().ascii_serialization()
    } else {
        rustomium_bindings::frames::display_origin(&req.origin).to_owned()
    });
    Ok(Prepared {
        request,
        local: false,
        skip_service_worker: req.skip_service_worker,
        keepalive: req.keepalive,
    })
}

fn headers_of(headers: &rustomium_net::Headers) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(k, v)| {
            (
                k.to_ascii_lowercase(),
                String::from_utf8_lossy(v).into_owned(),
            )
        })
        .filter(|(k, _)| k != "set-cookie" && k != "set-cookie2")
        .collect()
}

/// Turns a network response (already filtered by the service's CORS layer)
/// into what the script may see.
/// The response to a prepared `data:` request, decoded here: `data:` URLs
/// need no network, and the network protocol caps URLs at 2 MiB, which
/// the `data:` URL of a large `Blob` (`URL.createObjectURL`) exceeds.
/// `None` for other schemes; an error for a malformed `data:` URL.
pub(crate) fn data_response(p: &Prepared) -> Option<Result<NetResponse, String>> {
    let url = Url::parse(&p.request.url).ok()?;
    if url.scheme() != "data" {
        return None;
    }
    Some(match rustomium_net::data_url::process(&url) {
        None => Err("invalid data: URL".into()),
        // (Nothing signs a `data:` URL.)
        Some(_) if !p.request.signed_by.is_empty() => {
            Err("the request's integrity metadata needs a signed response".into())
        }
        Some(d) => Ok(NetResponse {
            status: 200,
            status_text: "OK".into(),
            url: p.request.url.clone(),
            redirected: false,
            kind: "basic".into(),
            headers: vec![("content-type".into(), d.mime_type.to_string())],
            body: d.body,
            source: String::new(),
            timing: None,
        }),
    })
}

pub(crate) fn finish(p: &Prepared, r: Response) -> Result<NetResponse, String> {
    let head = rustomium_net::protocol::ResponseHead {
        url_list: r.url_list,
        status: r.status,
        status_text: r.status_text,
        headers: r.headers,
        http_version: r.http_version,
        response_type: r.response_type,
        timing: Box::default(),
    };
    let mut out = finish_head(p, &head);
    out.timing = r.timing;
    if out.kind != "opaque" && out.kind != "opaqueredirect" {
        out.body = r.body;
    }
    Ok(out)
}

/// What the script may see of a response head (the body is left empty; a
/// streamed response's body follows only when it is not opaque, see
/// [`is_opaque`]).
pub(crate) fn finish_head(
    p: &Prepared,
    head: &rustomium_net::protocol::ResponseHead,
) -> NetResponse {
    let kind = match head.response_type {
        _ if p.local => "basic",
        ResponseType::Basic => "basic",
        ResponseType::Cors => "cors",
        ResponseType::Opaque => "opaque",
        // (Only navigations ask for that one.)
        ResponseType::OpaqueRedirect | ResponseType::Elsewhere => "opaqueredirect",
    };
    if matches!(kind, "opaque" | "opaqueredirect") {
        // The service already withheld everything; never expose more.
        return NetResponse {
            status: 0,
            kind: kind.into(),
            source: p.request.url.clone(),
            ..NetResponse::default()
        };
    }
    NetResponse {
        status: head.status,
        status_text: head.status_text.clone(),
        redirected: head.url_list.len() > 1,
        headers: headers_of(&head.headers),
        url: head.url_list.last().cloned().unwrap_or_default(),
        kind: kind.into(),
        body: Vec::new(),
        source: String::new(),
        timing: None,
    }
}

/// Whether a response the script sees as `r` has a body it may read.
pub(crate) fn is_opaque(r: &NetResponse) -> bool {
    matches!(r.kind.as_str(), "opaque" | "opaqueredirect")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(url: &str, method: &str, headers: &[(&str, &str)], mode: &str) -> NetRequest {
        NetRequest {
            method: method.into(),
            url: url.into(),
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect(),
            body: None,
            mode: mode.into(),
            credentials: "same-origin".into(),
            ..NetRequest::default()
        }
    }

    fn response(url: &str, ty: ResponseType, headers: &[(&str, &str)]) -> Response {
        let mut h = rustomium_net::Headers::new();
        for (k, v) in headers {
            h.append(k, v.as_bytes());
        }
        Response {
            status: 200,
            status_text: "OK".into(),
            url: url.into(),
            url_list: vec![url.into()],
            headers: h,
            http_version: "HTTP/1.1".into(),
            response_type: ty,
            body: b"hi".to_vec(),
            timing: None,
        }
    }

    #[test]
    fn data_urls_are_answered_locally_whatever_their_length() {
        let doc = Url::parse("https://a.test/").expect("url");
        let body = "x".repeat(3 << 20);
        let r = req(&format!("data:text/plain,{body}"), "GET", &[], "cors");
        let p = prepare(&doc, &r).expect("prepared");
        let resp = data_response(&p).expect("data:").expect("decoded");
        assert_eq!((resp.status, resp.body.len()), (200, 3 << 20));
        assert_eq!(
            resp.headers,
            [("content-type".to_owned(), "text/plain".to_owned())]
        );
        let p = prepare(&doc, &req("https://a.test/x", "GET", &[], "cors")).expect("prepared");
        assert!(data_response(&p).is_none());
    }

    #[test]
    fn requests_carry_mode_origin_and_credentials() {
        let doc = Url::parse("https://a.example/page").expect("url");
        let p = prepare(
            &doc,
            &req(
                "https://b.example/x",
                "PUT",
                &[("X-Custom", "1"), ("Cookie", "x")],
                "cors",
            ),
        )
        .expect("left to the network service");
        assert_eq!(p.request.mode, RequestMode::Cors);
        assert_eq!(p.request.origin.as_deref(), Some("https://a.example"));
        assert_eq!(p.request.credentials, CredentialsMode::SameOrigin);
        assert!(p.request.headers.contains("x-custom"));
        assert!(!p.request.headers.contains("cookie"));
        let p = prepare(&doc, &req("https://b.example/x", "GET", &[], "no-cors")).expect("ok");
        assert_eq!(p.request.mode, RequestMode::NoCors);
        assert!(prepare(&doc, &req("https://b.example/x", "PUT", &[], "no-cors")).is_err());
        let p = prepare(&doc, &req("https://b.example/x", "GET", &[], "same-origin")).expect("ok");
        assert_eq!(p.request.mode, RequestMode::SameOrigin);

        // Mixed content and file: from the web are blocked.
        assert!(prepare(&doc, &req("http://a.example/x", "GET", &[], "cors")).is_err());
        assert!(prepare(&doc, &req("file:///etc/passwd", "GET", &[], "cors")).is_err());
    }

    #[test]
    fn responses_follow_the_service_tainting() {
        let doc = Url::parse("https://a.example/page").expect("url");
        let p = prepare(&doc, &req("https://a.example/x", "GET", &[], "cors")).expect("ok");
        let r = finish(
            &p,
            response(
                "https://a.example/x",
                ResponseType::Basic,
                &[("set-cookie", "a=b"), ("x-a", "1")],
            ),
        )
        .expect("ok");
        assert_eq!(r.kind, "basic");
        assert_eq!(r.headers, vec![("x-a".to_owned(), "1".to_owned())]);
        let r = finish(&p, response("https://b.example/x", ResponseType::Cors, &[])).expect("ok");
        assert_eq!((r.kind.as_str(), r.body.as_slice()), ("cors", &b"hi"[..]));
        let r = finish(
            &p,
            response("https://b.example/x", ResponseType::Opaque, &[("x", "1")]),
        )
        .expect("ok");
        assert_eq!(
            (r.status, r.body.len(), r.headers.len(), r.kind.as_str()),
            (0, 0, 0, "opaque")
        );
    }

    #[test]
    fn requests_carry_the_cache_mode() {
        let doc = Url::parse("https://a.example/page").expect("url");
        let mut r = req("https://a.example/x", "GET", &[], "cors");
        assert_eq!(
            prepare(&doc, &r).expect("ok").request.cache,
            rustomium_net::CacheMode::Default
        );
        for (name, mode) in [
            ("no-store", rustomium_net::CacheMode::NoStore),
            ("reload", rustomium_net::CacheMode::Reload),
            ("no-cache", rustomium_net::CacheMode::NoCache),
            ("force-cache", rustomium_net::CacheMode::ForceCache),
        ] {
            r.cache = name.into();
            assert_eq!(prepare(&doc, &r).expect("ok").request.cache, mode);
        }
        r.cache = "only-if-cached".into();
        assert!(prepare(&doc, &r).is_err());
        r.mode = "same-origin".into();
        assert_eq!(
            prepare(&doc, &r).expect("ok").request.cache,
            rustomium_net::CacheMode::OnlyIfCached
        );
        r.cache = "bogus".into();
        assert!(prepare(&doc, &r).is_err());
    }
}
