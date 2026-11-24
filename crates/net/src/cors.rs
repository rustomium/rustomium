//! The CORS protocol and request modes, enforced by the network service
//! (Fetch Standard §3.2–3.3, §4.8; requirement NET-007).
//!
//! # Trust model
//!
//! Renderers are treated as hostile (SEC-004), so the checks that decide
//! whether a renderer may *read* a cross-origin response run here, on the
//! privileged side of the IPC boundary, not in the renderer:
//!
//! - [`RequestMode::Cors`]: cross-origin requests that are not "simple"
//!   get a preflight (`OPTIONS` with `Access-Control-Request-Method` /
//!   `-Headers`, answered from a [`PreflightCache`] when possible); every
//!   response, including each redirect hop, must pass the CORS check
//!   (`Access-Control-Allow-Origin`, `-Allow-Credentials`); response headers
//!   are filtered to the CORS-safelisted ones plus
//!   `Access-Control-Expose-Headers`. Failures are network errors
//!   ([`NetError::Cors`](crate::NetError::Cors)), so the renderer never receives the body.
//! - [`RequestMode::SameOrigin`]: any cross-origin URL (also after a
//!   redirect) is a network error.
//! - [`RequestMode::NoCors`]: only safelisted methods; cross-origin
//!   responses are typed opaque. For destination "other" (`fetch()` with
//!   `mode: 'no-cors'`) status, headers and body are removed here; for
//!   images a `text/html`, JSON or XML body is removed (a simplified
//!   opaque-response blocking), and other subresource bodies are delivered
//!   because the renderer must decode them.
//!
//! The request's `origin` is not taken on trust either: every renderer
//! has its own connection bound to its site lock (P3, see
//! [`crate::site_lock`]). A claimed origin outside the lock is a violation
//! (the request fails, the connection closes and the browser terminates
//! the renderer); a missing one becomes the opaque origin for everything
//! but navigations. Cookies are only attached per [`CredentialsMode`] and
//! only for the locked site, and the cookie jar never leaves the service.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use rustomium_url::Url;

use crate::headers::Headers;
use crate::protocol::{CredentialsMode, Destination, FetchRequest, RequestMode, ResponseType};

/// Longest `Access-Control-Max-Age` honoured (Chromium's cap).
pub const MAX_PREFLIGHT_AGE: Duration = Duration::from_secs(7200);
/// `Access-Control-Max-Age` when absent.
pub const DEFAULT_PREFLIGHT_AGE: Duration = Duration::from_secs(5);
/// Entries kept in the preflight cache.
const MAX_CACHE_ENTRIES: usize = 512;

/// <https://fetch.spec.whatwg.org/#cors-safelisted-method>
pub fn is_cors_safelisted_method(method: &str) -> bool {
    matches!(method, "GET" | "HEAD" | "POST")
}

fn has_cors_unsafe_byte(value: &[u8]) -> bool {
    value.iter().any(|&b| {
        (b < 0x20 && b != 0x09)
            || matches!(
                b,
                b'"' | b'('
                    | b')'
                    | b':'
                    | b'<'
                    | b'>'
                    | b'?'
                    | b'@'
                    | b'['
                    | b'\\'
                    | b']'
                    | b'{'
                    | b'}'
                    | 0x7f
            )
    })
}

/// <https://fetch.spec.whatwg.org/#cors-safelisted-request-header>
pub fn is_cors_safelisted_request_header(name: &str, value: &[u8]) -> bool {
    if value.len() > 128 {
        return false;
    }
    match name.to_ascii_lowercase().as_str() {
        "accept" => !has_cors_unsafe_byte(value),
        "accept-language" | "content-language" => value.iter().all(|&b| {
            b.is_ascii_alphanumeric() || matches!(b, b' ' | b'*' | b',' | b'-' | b'.' | b';' | b'=')
        }),
        "content-type" => {
            if has_cors_unsafe_byte(value) {
                return false;
            }
            let v = String::from_utf8_lossy(value);
            let essence = v
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            matches!(
                essence.as_str(),
                "application/x-www-form-urlencoded" | "multipart/form-data" | "text/plain"
            )
        }
        "range" => {
            // `bytes=N-` or `bytes=N-M` (a simple range).
            let v = String::from_utf8_lossy(value);
            let Some(r) = v.strip_prefix("bytes=") else {
                return false;
            };
            let Some((a, b)) = r.split_once('-') else {
                return false;
            };
            let num = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
            num(a) && (b.is_empty() || (num(b) && a.parse::<u64>().ok() <= b.parse::<u64>().ok()))
        }
        _ => false,
    }
}

/// <https://fetch.spec.whatwg.org/#cors-unsafe-request-header-names>:
/// sorted, lowercased, deduplicated.
pub fn cors_unsafe_request_header_names(headers: &Headers) -> Vec<String> {
    let mut unsafe_names = Vec::new();
    let mut safelisted_bytes = 0usize;
    for (name, value) in headers.iter() {
        if is_cors_safelisted_request_header(name, value) {
            safelisted_bytes += value.len();
        } else {
            unsafe_names.push(name.to_ascii_lowercase());
        }
    }
    if safelisted_bytes > 1024 {
        unsafe_names = headers
            .iter()
            .map(|(n, _)| n.to_ascii_lowercase())
            .collect();
    }
    unsafe_names.sort();
    unsafe_names.dedup();
    unsafe_names
}

/// Whether a CORS-mode request to `url` needs a preflight (the cache aside).
pub fn needs_preflight(request: &FetchRequest) -> bool {
    !is_cors_safelisted_method(&request.method)
        || !cors_unsafe_request_header_names(&request.headers).is_empty()
}

fn header_list(headers: &Headers, name: &str) -> Vec<String> {
    headers
        .get_combined(name)
        .map(|v| {
            v.split(',')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// <https://fetch.spec.whatwg.org/#concept-cors-check>
pub fn cors_check(headers: &Headers, origin: &str, credentials: bool) -> Result<(), String> {
    let allow = headers.get_combined("access-control-allow-origin");
    let Some(allow) = allow.map(|a| a.trim().to_owned()) else {
        return Err("no 'Access-Control-Allow-Origin' header is present".into());
    };
    if allow == "*" && !credentials {
        return Ok(());
    }
    if allow != origin {
        return Err(if allow == "*" {
            "'Access-Control-Allow-Origin: *' cannot be used with credentials".into()
        } else {
            format!("'Access-Control-Allow-Origin: {allow}' does not allow origin '{origin}'")
        });
    }
    if credentials
        && headers
            .get_combined("access-control-allow-credentials")
            .as_deref()
            .map(str::trim)
            != Some("true")
    {
        return Err(
            "credentials are not allowed ('Access-Control-Allow-Credentials' is not 'true')".into(),
        );
    }
    Ok(())
}

/// The CORS-safelisted response header names
/// (<https://fetch.spec.whatwg.org/#cors-safelisted-response-header-name>).
pub const SAFELISTED_RESPONSE_HEADERS: &[&str] = &[
    "cache-control",
    "content-language",
    "content-length",
    "content-type",
    "expires",
    "last-modified",
    "pragma",
];

/// The headers of a CORS-filtered response
/// (<https://fetch.spec.whatwg.org/#concept-filtered-response-cors>).
pub fn cors_filter_headers(headers: &Headers, credentials: bool) -> Headers {
    let exposed: Vec<String> = header_list(headers, "access-control-expose-headers")
        .into_iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let star = !credentials && exposed.iter().any(|e| e == "*");
    let mut out = Headers::new();
    for (name, value) in headers.iter() {
        let n = name.to_ascii_lowercase();
        if n == "set-cookie" || n == "set-cookie2" {
            continue;
        }
        if SAFELISTED_RESPONSE_HEADERS.contains(&n.as_str()) || star || exposed.contains(&n) {
            out.append(name, value.to_vec());
        }
    }
    out
}

/// A cached preflight result.
#[derive(Debug, Clone)]
struct CacheEntry {
    methods: Vec<String>,
    any_method: bool,
    headers: Vec<String>,
    any_header: bool,
    expires: Instant,
}

/// <https://fetch.spec.whatwg.org/#concept-cache>: keyed by (origin, URL,
/// credentials).
#[derive(Debug, Default)]
pub struct PreflightCache {
    entries: HashMap<(String, String, bool), CacheEntry>,
}

impl PreflightCache {
    /// Whether a fresh entry allows `method` with the unsafe `headers`.
    pub fn allows(
        &mut self,
        origin: &str,
        url: &str,
        credentials: bool,
        method: &str,
        headers: &[String],
        now: Instant,
    ) -> bool {
        let key = (origin.to_owned(), url.to_owned(), credentials);
        let Some(e) = self.entries.get(&key) else {
            return false;
        };
        if e.expires <= now {
            self.entries.remove(&key);
            return false;
        }
        let method_ok = is_cors_safelisted_method(method)
            || e.methods.iter().any(|m| m == method)
            || (e.any_method && !credentials);
        let headers_ok = headers.iter().all(|h| {
            e.headers.iter().any(|a| a.eq_ignore_ascii_case(h))
                || (e.any_header && !credentials && h != "authorization")
        });
        method_ok && headers_ok
    }

    fn insert(&mut self, key: (String, String, bool), entry: CacheEntry) {
        if self.entries.len() >= MAX_CACHE_ENTRIES {
            let now = Instant::now();
            self.entries.retain(|_, e| e.expires > now);
            if self.entries.len() >= MAX_CACHE_ENTRIES {
                self.entries.clear();
            }
        }
        self.entries.insert(key, entry);
    }

    /// Number of entries (for tests).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// The preflight request for `request` to `url`
/// (<https://fetch.spec.whatwg.org/#cors-preflight-fetch>): no credentials,
/// no author headers, no body.
pub fn preflight_request(request: &FetchRequest, url: &Url, origin: &str) -> FetchRequest {
    let mut r = FetchRequest::get(url.href())
        .with_method("OPTIONS")
        .with_credentials(CredentialsMode::Omit)
        .with_destination(request.destination)
        .with_header("Accept", "*/*")
        .with_header("Access-Control-Request-Method", &request.method);
    let names = cors_unsafe_request_header_names(&request.headers);
    if !names.is_empty() {
        r = r.with_header("Access-Control-Request-Headers", &names.join(","));
    }
    r.origin = Some(origin.to_owned());
    r.referrer.clone_from(&request.referrer);
    r.timeout_ms = request.timeout_ms;
    r
}

/// Checks a preflight response and records it in `cache`
/// (<https://fetch.spec.whatwg.org/#cors-preflight-fetch> steps 7–8).
#[allow(clippy::too_many_arguments)]
pub fn check_preflight(
    status: u16,
    headers: &Headers,
    request: &FetchRequest,
    url: &str,
    origin: &str,
    credentials: bool,
    cache: &mut PreflightCache,
    now: Instant,
) -> Result<(), String> {
    cors_check(headers, origin, credentials).map_err(|e| format!("preflight: {e}"))?;
    if !(200..300).contains(&status) {
        return Err(format!("the preflight response has status {status}"));
    }
    let methods = header_list(headers, "access-control-allow-methods");
    let allow_headers = header_list(headers, "access-control-allow-headers");
    let valid_token = |s: &String| crate::headers::is_valid_header_name(s);
    if !methods.iter().all(valid_token) || !allow_headers.iter().all(valid_token) {
        return Err("the preflight response has malformed Access-Control-Allow-* headers".into());
    }
    let any_method = methods.iter().any(|m| m == "*");
    let any_header = allow_headers.iter().any(|h| h == "*");
    let method = &request.method;
    if !is_cors_safelisted_method(method)
        && !methods.iter().any(|m| m == method)
        && !(any_method && !credentials)
    {
        return Err(format!(
            "method {method} is not allowed by Access-Control-Allow-Methods"
        ));
    }
    for name in cors_unsafe_request_header_names(&request.headers) {
        let listed = allow_headers.iter().any(|h| h.eq_ignore_ascii_case(&name));
        if !listed && !(any_header && !credentials && name != "authorization") {
            return Err(format!(
                "request header '{name}' is not allowed by Access-Control-Allow-Headers"
            ));
        }
    }
    let age = headers
        .get("access-control-max-age")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(DEFAULT_PREFLIGHT_AGE, Duration::from_secs)
        .min(MAX_PREFLIGHT_AGE);
    if !age.is_zero() {
        cache.insert(
            (origin.to_owned(), url.to_owned(), credentials),
            CacheEntry {
                methods,
                any_method,
                headers: allow_headers,
                any_header,
                expires: now + age,
            },
        );
    }
    Ok(())
}

/// What the CORS layer decided for one hop of a fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tainting {
    Basic,
    Cors,
    Opaque,
}

/// The response tainting of a request at `url`: basic when same-origin
/// with the request's (untainted) origin or browser-initiated.
pub(crate) fn tainting(request: &FetchRequest, url: &Url, origin_tainted: bool) -> Tainting {
    let Some(origin) = &request.origin else {
        return Tainting::Basic;
    };
    if url.scheme() == "data" {
        return Tainting::Basic;
    }
    if !origin_tainted && url.origin().ascii_serialization() == *origin {
        return Tainting::Basic;
    }
    match request.mode {
        RequestMode::NoCors | RequestMode::Navigate => Tainting::Opaque,
        RequestMode::Cors | RequestMode::SameOrigin => Tainting::Cors,
    }
}

/// Whether the credentials flag of a CORS request is set (credentials mode
/// "include").
pub(crate) fn include_credentials(request: &FetchRequest) -> bool {
    request.credentials == CredentialsMode::Include
}

/// The response type for a tainting.
pub(crate) fn response_type(t: Tainting) -> ResponseType {
    match t {
        Tainting::Basic => ResponseType::Basic,
        Tainting::Cors => ResponseType::Cors,
        Tainting::Opaque => ResponseType::Opaque,
    }
}

/// Whether an opaque response's body must be withheld from the renderer.
pub(crate) fn withhold_opaque_body(destination: Destination, headers: &Headers) -> bool {
    match destination {
        Destination::Other => true,
        // No-CORS media plays (opaque to scripts), but documents and data
        // dressed up as media are withheld, as for images.
        Destination::Image | Destination::Audio | Destination::Video => {
            let ct = headers
                .get("content-type")
                .unwrap_or_default()
                .to_ascii_lowercase();
            let essence = ct.split(';').next().unwrap_or("").trim().to_owned();
            essence == "text/html"
                || essence == "application/json"
                || essence.ends_with("+json")
                || essence == "text/xml"
                || essence == "application/xml"
        }
        _ => false,
    }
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
    fn safelisted_methods_and_headers() {
        assert!(is_cors_safelisted_method("GET"));
        assert!(is_cors_safelisted_method("POST"));
        assert!(!is_cors_safelisted_method("PUT"));
        assert!(!is_cors_safelisted_method("get"));
        assert!(is_cors_safelisted_request_header("Accept", b"text/html"));
        assert!(!is_cors_safelisted_request_header("Accept", b"a\"b"));
        assert!(is_cors_safelisted_request_header(
            "content-type",
            b"text/plain; charset=utf-8"
        ));
        assert!(!is_cors_safelisted_request_header(
            "content-type",
            b"application/json"
        ));
        assert!(!is_cors_safelisted_request_header(
            "Accept-Language",
            b"en(us)"
        ));
        assert!(is_cors_safelisted_request_header("range", b"bytes=0-"));
        assert!(is_cors_safelisted_request_header("range", b"bytes=5-10"));
        assert!(!is_cors_safelisted_request_header("range", b"bytes=10-5"));
        assert!(!is_cors_safelisted_request_header(
            "range",
            b"bytes=0-1,3-4"
        ));
        assert!(!is_cors_safelisted_request_header("x-custom", b"1"));
        assert!(!is_cors_safelisted_request_header("accept", &[b'a'; 129]));
        let h = headers(&[("X-B", "1"), ("x-a", "2"), ("Accept", "*/*"), ("X-B", "3")]);
        assert_eq!(cors_unsafe_request_header_names(&h), ["x-a", "x-b"]);
        // Over 1024 bytes of safelisted values: everything is unsafe.
        let long = "a".repeat(128);
        let mut h = Headers::new();
        for _ in 0..9 {
            h.append("accept", long.as_bytes());
        }
        assert_eq!(cors_unsafe_request_header_names(&h), ["accept"]);
    }

    #[test]
    fn cors_check_cases() {
        let o = "https://a.example";
        assert!(cors_check(&headers(&[]), o, false).is_err());
        assert!(cors_check(&headers(&[("access-control-allow-origin", "*")]), o, false).is_ok());
        assert!(cors_check(&headers(&[("access-control-allow-origin", "*")]), o, true).is_err());
        assert!(cors_check(&headers(&[("access-control-allow-origin", o)]), o, false).is_ok());
        assert!(
            cors_check(
                &headers(&[("access-control-allow-origin", "https://b.example")]),
                o,
                false
            )
            .is_err()
        );
        assert!(cors_check(&headers(&[("access-control-allow-origin", o)]), o, true).is_err());
        assert!(
            cors_check(
                &headers(&[
                    ("access-control-allow-origin", o),
                    ("access-control-allow-credentials", "true")
                ]),
                o,
                true
            )
            .is_ok()
        );
        // Two values are a list, which never matches.
        assert!(
            cors_check(
                &headers(&[
                    ("access-control-allow-origin", o),
                    ("access-control-allow-origin", o)
                ]),
                o,
                false
            )
            .is_err()
        );
        assert!(
            cors_check(
                &headers(&[("access-control-allow-origin", "\u{0}garbage\u{7f}")]),
                o,
                false
            )
            .is_err()
        );
    }

    #[test]
    fn response_header_filtering() {
        let h = headers(&[
            ("Content-Type", "text/plain"),
            ("X-Secret", "1"),
            ("X-Exposed", "2"),
            ("Set-Cookie", "a=b"),
            ("Access-Control-Expose-Headers", "x-exposed, set-cookie"),
        ]);
        let f = cors_filter_headers(&h, false);
        let names: Vec<&str> = f.iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["content-type", "x-exposed"]);
        let h = headers(&[("X-Secret", "1"), ("Access-Control-Expose-Headers", "*")]);
        assert_eq!(cors_filter_headers(&h, false).len(), 2);
        assert_eq!(cors_filter_headers(&h, true).len(), 0);
    }

    #[test]
    fn preflights_and_the_cache() {
        let origin = "https://a.example";
        let url = Url::parse("https://b.example/api").expect("url");
        let request = FetchRequest::get(url.href())
            .with_method("PUT")
            .with_header("X-Token", "1")
            .with_header("Content-Type", "application/json")
            .with_mode(RequestMode::Cors)
            .with_origin(origin);
        assert!(needs_preflight(&request));
        assert!(!needs_preflight(
            &FetchRequest::get("https://b/").with_mode(RequestMode::Cors)
        ));
        let pre = preflight_request(&request, &url, origin);
        assert_eq!(pre.method, "OPTIONS");
        assert_eq!(pre.credentials, CredentialsMode::Omit);
        assert_eq!(
            pre.headers.get("access-control-request-method").as_deref(),
            Some("PUT")
        );
        assert_eq!(
            pre.headers.get("access-control-request-headers").as_deref(),
            Some("content-type,x-token")
        );

        let mut cache = PreflightCache::default();
        let now = Instant::now();
        let ok = headers(&[
            ("access-control-allow-origin", origin),
            ("access-control-allow-methods", "PUT, DELETE"),
            ("access-control-allow-headers", "X-Token, content-type"),
            ("access-control-max-age", "600"),
        ]);
        check_preflight(
            204,
            &ok,
            &request,
            &url.href(),
            origin,
            false,
            &mut cache,
            now,
        )
        .expect("allowed");
        let names = cors_unsafe_request_header_names(&request.headers);
        assert!(cache.allows(origin, &url.href(), false, "PUT", &names, now));
        assert!(cache.allows(origin, &url.href(), false, "DELETE", &[], now));
        assert!(!cache.allows(origin, &url.href(), false, "PATCH", &[], now));
        assert!(!cache.allows(origin, &url.href(), true, "PUT", &[], now));
        assert!(!cache.allows(
            origin,
            &url.href(),
            false,
            "PUT",
            &names,
            now + Duration::from_secs(601)
        ));

        // Missing method / header / bad status / no ACAO.
        let no_method = headers(&[
            ("access-control-allow-origin", "*"),
            ("access-control-allow-headers", "*"),
        ]);
        assert!(
            check_preflight(
                200, &no_method, &request, "u", origin, false, &mut cache, now
            )
            .is_err()
        );
        let no_header = headers(&[
            ("access-control-allow-origin", "*"),
            ("access-control-allow-methods", "PUT"),
        ]);
        let e = check_preflight(
            200, &no_header, &request, "u", origin, false, &mut cache, now,
        )
        .unwrap_err();
        assert!(e.contains("content-type"), "{e}");
        let star = headers(&[
            ("access-control-allow-origin", "*"),
            ("access-control-allow-methods", "*"),
            ("access-control-allow-headers", "*"),
        ]);
        assert!(check_preflight(200, &star, &request, "u", origin, false, &mut cache, now).is_ok());
        assert!(
            check_preflight(500, &star, &request, "u", origin, false, &mut cache, now).is_err()
        );
        assert!(
            check_preflight(
                200,
                &headers(&[]),
                &request,
                "u",
                origin,
                false,
                &mut cache,
                now
            )
            .is_err()
        );
        // Wildcards do not apply with credentials.
        let cred = headers(&[
            ("access-control-allow-origin", origin),
            ("access-control-allow-credentials", "true"),
            ("access-control-allow-methods", "*"),
            ("access-control-allow-headers", "*"),
        ]);
        assert!(check_preflight(200, &cred, &request, "u", origin, true, &mut cache, now).is_err());
        let garbage = headers(&[
            ("access-control-allow-origin", "*"),
            ("access-control-allow-methods", "P U T,\u{1}"),
        ]);
        assert!(
            check_preflight(200, &garbage, &request, "u", origin, false, &mut cache, now).is_err()
        );
    }

    #[test]
    fn tainting_and_opaque_bodies() {
        let url = Url::parse("https://b.example/x").expect("url");
        let r = |mode| {
            FetchRequest::get(url.href())
                .with_mode(mode)
                .with_origin("https://a.example")
        };
        assert_eq!(
            tainting(&r(RequestMode::NoCors), &url, false),
            Tainting::Opaque
        );
        assert_eq!(tainting(&r(RequestMode::Cors), &url, false), Tainting::Cors);
        let same = Url::parse("https://a.example/y").expect("url");
        assert_eq!(
            tainting(&r(RequestMode::Cors), &same, false),
            Tainting::Basic
        );
        assert_eq!(tainting(&r(RequestMode::Cors), &same, true), Tainting::Cors);
        assert_eq!(
            tainting(&FetchRequest::navigate(url.href()), &url, false),
            Tainting::Basic
        );
        assert!(withhold_opaque_body(Destination::Other, &headers(&[])));
        assert!(withhold_opaque_body(
            Destination::Image,
            &headers(&[("content-type", "text/html; charset=utf-8")])
        ));
        assert!(!withhold_opaque_body(
            Destination::Image,
            &headers(&[("content-type", "image/png")])
        ));
        assert!(!withhold_opaque_body(Destination::Script, &headers(&[])));
    }
}
