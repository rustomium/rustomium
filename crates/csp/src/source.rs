//! Source lists: the values of the fetch directives, `base-uri`,
//! `form-action` and `frame-ancestors`
//! ([CSP3 §2.3](https://w3c.github.io/webappsec-csp/#framework-directive-source-list)),
//! and how URLs match them (§6.7.2).

use rustomium_integrity::{Algorithm, base64};
use rustomium_url::{Url, default_port, percent};
use serde::{Deserialize, Serialize};

/// The origin `'self'` and the expressions without a scheme refer to: the
/// one the policy came from, also in documents that inherited it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfOrigin {
    scheme: String,
    host: String,
    port: Option<u16>,
}

impl SelfOrigin {
    /// The origin of a response's URL.
    pub fn of(url: &Url) -> SelfOrigin {
        SelfOrigin {
            scheme: url.scheme().to_owned(),
            host: url.hostname(),
            port: url.port(),
        }
    }
}

/// The hash algorithms of `'sha…-…'` expressions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Sha {
    /// SHA-256.
    Sha256,
    /// SHA-384.
    Sha384,
    /// SHA-512.
    Sha512,
}

impl Sha {
    fn parse(token: &str) -> Option<Sha> {
        [
            ("sha256", Sha::Sha256),
            ("sha384", Sha::Sha384),
            ("sha512", Sha::Sha512),
        ]
        .into_iter()
        .find(|(name, _)| token.eq_ignore_ascii_case(name))
        .map(|(_, a)| a)
    }

    /// The digest of `bytes`, in base64.
    fn digest(self, bytes: &[u8]) -> String {
        let algorithm = match self {
            Sha::Sha256 => Algorithm::Sha256,
            Sha::Sha384 => Algorithm::Sha384,
            Sha::Sha512 => Algorithm::Sha512,
        };
        base64::encode(&algorithm.digest(bytes))
    }
}

/// The port of a host source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Port {
    /// `:*`.
    Any,
    /// A number.
    Number(u16),
}

/// `[scheme://]host[:port][/path]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostSource {
    /// Lower case, without the colon.
    pub scheme: Option<String>,
    /// Lower case; `*`, or `*.` and a suffix, or a host.
    pub host: String,
    /// `None`: the default port of the URL's scheme.
    pub port: Option<Port>,
    /// With the leading slash, or empty.
    pub path: String,
}

/// One source expression.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Source {
    /// `*`.
    Star,
    /// `https:`, lower case, without the colon.
    Scheme(String),
    /// A host source.
    Host(HostSource),
    /// `'self'`.
    SelfOrigin,
    /// `'none'`: nothing matches it, and other expressions make it void.
    None,
    /// `'unsafe-inline'`.
    UnsafeInline,
    /// `'unsafe-eval'`.
    UnsafeEval,
    /// `'wasm-unsafe-eval'`.
    WasmUnsafeEval,
    /// `'trusted-types-eval'`.
    TrustedTypesEval,
    /// `'strict-dynamic'`.
    StrictDynamic,
    /// `'unsafe-hashes'`.
    UnsafeHashes,
    /// `'report-sample'`.
    ReportSample,
    /// `'nonce-…'`.
    Nonce(String),
    /// `'sha256-…'` and so on; the digest in the standard base64 alphabet.
    Hash(Sha, String),
    /// `'ed25519-…'`: the key of signed responses, likewise.
    Key(String),
}

/// `value` as the standard base64 alphabet writes it, if it is base64 or
/// base64url.
fn normal_base64(value: &str) -> Option<String> {
    let digits = value.trim_end_matches('=');
    let valid = !digits.is_empty()
        && value.len() - digits.len() <= 2
        && digits
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+/-_".contains(&b));
    valid.then(|| value.replace('-', "+").replace('_', "/"))
}

fn is_scheme(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphabetic())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
}

fn is_host(s: &str) -> bool {
    if s == "*" {
        return true;
    }
    if let Some(v6) = s.strip_prefix('[') {
        return v6.strip_suffix(']').is_some_and(|v| {
            !v.is_empty()
                && v.bytes()
                    .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
        });
    }
    let name = s.strip_prefix("*.").unwrap_or(s);
    // (Underscores are not in the grammar, but in the names of real hosts
    // and accepted by the other browsers.)
    !name.is_empty()
        && name.trim_end_matches('.').split('.').all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

impl Source {
    /// Parses one token; `None` if it is no source expression (it is
    /// ignored: it matches nothing).
    pub fn parse(token: &str) -> Option<Source> {
        if token == "*" {
            return Some(Source::Star);
        }
        if let Some(inner) = token.strip_prefix('\'').and_then(|t| t.strip_suffix('\'')) {
            return Source::keyword(inner);
        }
        if let Some(scheme) = token.strip_suffix(':')
            && is_scheme(scheme)
        {
            return Some(Source::Scheme(scheme.to_ascii_lowercase()));
        }
        let (scheme, rest) = match token.split_once("://") {
            Some((s, r)) if is_scheme(s) => (Some(s.to_ascii_lowercase()), r),
            Some(_) => return None,
            None => (None, token),
        };
        let (authority, path) = match rest.find('/') {
            Some(i) => rest.split_at(i),
            None => (rest, ""),
        };
        let colon = if authority.starts_with('[') {
            authority
                .find(']')
                .and_then(|end| authority[end..].find(':').map(|i| i + end))
        } else {
            authority.find(':')
        };
        let (host, port) = match colon {
            Some(i) => {
                let port = &authority[i + 1..];
                let port = if port == "*" {
                    Port::Any
                } else if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
                    Port::Number(port.parse().ok()?)
                } else {
                    return None;
                };
                (&authority[..i], Some(port))
            }
            None => (authority, None),
        };
        if !is_host(host) {
            return None;
        }
        // The query and fragment are no part of the grammar; like the other
        // browsers, ignore them instead of the whole expression.
        let path = path.split(['?', '#']).next().unwrap_or_default();
        Some(Source::Host(HostSource {
            scheme,
            host: host.to_ascii_lowercase(),
            port,
            path: path.to_owned(),
        }))
    }

    fn keyword(inner: &str) -> Option<Source> {
        let keywords = [
            ("self", Source::SelfOrigin),
            ("none", Source::None),
            ("unsafe-inline", Source::UnsafeInline),
            ("unsafe-eval", Source::UnsafeEval),
            ("wasm-unsafe-eval", Source::WasmUnsafeEval),
            ("trusted-types-eval", Source::TrustedTypesEval),
            ("strict-dynamic", Source::StrictDynamic),
            ("unsafe-hashes", Source::UnsafeHashes),
            ("report-sample", Source::ReportSample),
        ];
        if let Some((_, s)) = keywords
            .into_iter()
            .find(|(name, _)| inner.eq_ignore_ascii_case(name))
        {
            return Some(s);
        }
        let (kind, value) = inner.split_once('-')?;
        let normal = normal_base64(value)?;
        if kind.eq_ignore_ascii_case("nonce") {
            // Compared as written.
            Some(Source::Nonce(value.to_owned()))
        } else if kind.eq_ignore_ascii_case("ed25519") {
            Some(Source::Key(normal))
        } else {
            Some(Source::Hash(Sha::parse(kind)?, normal))
        }
    }
}

/// "scheme-part matches": `a` of the policy, `b` of the URL. A policy for an
/// insecure scheme covers the secure one.
fn scheme_matches(a: &str, b: &str) -> bool {
    a == b
        || (a == "http" && b == "https")
        || (a == "ws" && matches!(b, "wss" | "http" | "https"))
        || (a == "wss" && b == "https")
}

/// "host-part matches". The specification leaves addresses out; the other
/// browsers compare them as text, and so do we.
fn host_matches(pattern: &str, host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    match pattern.strip_prefix('*') {
        Some("") => true,
        Some(suffix) => host.len() > suffix.len() && host.ends_with(suffix),
        None => pattern == host,
    }
}

/// "port-part matches", and as in the other browsers port 80 of the policy
/// covers the port of an upgrade to HTTPS.
fn port_matches(port: Option<Port>, url: &Url) -> bool {
    let actual = url.port_or_known_default();
    match port {
        Some(Port::Any) => true,
        None => url.port().is_none(),
        Some(Port::Number(n)) => {
            actual == Some(n)
                || (n == 80 && actual == Some(443) && matches!(url.scheme(), "https" | "wss"))
        }
    }
}

/// "path-part matches": a path ending in a slash covers what is below it.
fn path_matches(pattern: &str, path: &str) -> bool {
    if pattern.is_empty() || (pattern == "/" && path.is_empty()) {
        return true;
    }
    let exact = !pattern.ends_with('/');
    let mut wanted: Vec<&str> = pattern.split('/').collect();
    let actual: Vec<&str> = path.split('/').collect();
    if wanted.len() > actual.len() || (exact && wanted.len() != actual.len()) {
        return false;
    }
    if !exact {
        wanted.pop();
    }
    let decode = |s: &str| percent::percent_decode(s.as_bytes());
    wanted
        .iter()
        .zip(&actual)
        .all(|(a, b)| decode(a) == decode(b))
}

/// "Does url match expression in origin with redirect count".
fn matches_one(source: &Source, url: &Url, origin: &SelfOrigin, redirected: bool) -> bool {
    match source {
        Source::Star => {
            matches!(url.scheme(), "http" | "https" | "ws" | "wss") || url.scheme() == origin.scheme
        }
        Source::Scheme(s) => scheme_matches(s, url.scheme()),
        Source::Host(h) => {
            let scheme = h.scheme.as_deref().unwrap_or(&origin.scheme);
            scheme_matches(scheme, url.scheme())
                && host_matches(&h.host, &url.hostname())
                && port_matches(h.port, url)
                // A page must not learn from its reports where a redirect
                // led, so the path does not count after one.
                && (redirected || path_matches(&h.path, &url.pathname()))
        }
        Source::SelfOrigin => {
            // (A document with an opaque origin has no `'self'`.)
            if url.scheme() == "blob"
                || matches!(origin.scheme.as_str(), "" | "about" | "blob" | "data")
            {
                return false;
            }
            let same_host = url.hostname() == origin.host;
            let default =
                |scheme: &str, port: Option<u16>| port.is_none() || port == default_port(scheme);
            let same_port = url.port() == origin.port
                || (default(url.scheme(), url.port()) && default(&origin.scheme, origin.port));
            same_host
                && ((url.scheme() == origin.scheme && url.port() == origin.port)
                    || (same_port
                        && (matches!(url.scheme(), "https" | "wss")
                            || (origin.scheme == "http" && url.scheme() == "ws"))))
        }
        _ => false,
    }
}

/// "Does url match source list".
pub fn matches_list(list: &[Source], url: &Url, origin: &SelfOrigin, redirected: bool) -> bool {
    // A WebSocket connection is a request with an HTTP scheme.
    let http = match url.scheme() {
        "ws" => Some("http"),
        "wss" => Some("https"),
        _ => None,
    }
    .and_then(|scheme| {
        let href = url.href();
        Url::parse(&format!("{scheme}{}", &href[href.find(':')?..])).ok()
    });
    let url = http.as_ref().unwrap_or(url);
    list.iter().any(|s| matches_one(s, url, origin, redirected))
}

/// "Does nonce match source list".
pub fn nonce_matches(list: &[Source], nonce: &str) -> bool {
    // (As browsers do.)
    let nonce = nonce.trim_matches(|c: char| c.is_ascii_whitespace());
    !nonce.is_empty()
        && list
            .iter()
            .any(|s| matches!(s, Source::Nonce(n) if n == nonce))
}

/// "Does integrity metadata match source list": every digest and key of the
/// metadata is in the list.
pub fn integrity_matches(list: &[Source], metadata: &str) -> bool {
    let listed = list
        .iter()
        .any(|s| matches!(s, Source::Hash(..) | Source::Key(_)));
    if !listed || metadata.is_empty() {
        return false;
    }
    let mut any = false;
    for item in metadata.split_ascii_whitespace() {
        let item = item.split('?').next().unwrap_or(item);
        let Some((kind, value)) = item.split_once('-') else {
            continue;
        };
        let Some(value) = normal_base64(value) else {
            continue;
        };
        let wanted = if let Some(a) = Sha::parse(kind) {
            Source::Hash(a, value)
        } else if kind.eq_ignore_ascii_case("ed25519") {
            Source::Key(value)
        } else {
            continue;
        };
        any = true;
        if !list.contains(&wanted) {
            return false;
        }
    }
    any
}

/// Whether the text `source` has one of the digests of the list.
pub fn digest_matches(list: &[Source], source: &str) -> bool {
    let mut digests: Vec<(Sha, String)> = Vec::new();
    list.iter().any(|s| {
        let Source::Hash(a, wanted) = s else {
            return false;
        };
        let actual = match digests.iter().find(|(b, _)| a == b) {
            Some((_, d)) => d,
            None => {
                digests.push((*a, a.digest(source.as_bytes())));
                &digests[digests.len() - 1].1
            }
        };
        // (With or without the padding.)
        actual.trim_end_matches('=') == wanted.trim_end_matches('=')
    })
}
