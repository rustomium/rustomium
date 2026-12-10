//! WHATWG URL parsing and serialization.
//!
//! An implementation of the [URL Standard](https://url.spec.whatwg.org/):
//! the basic URL parser (with a base URL, special schemes, opaque paths and
//! Windows drive letters in `file:` URLs), host parsing (IDNA domains, all
//! IPv4 number forms, IPv6), percent-encode sets, serialization, origins,
//! sites and registrable domains (the Public Suffix List, [`psl`]),
//! `application/x-www-form-urlencoded` and the setters of the `URL` API.
//!
//! ```
//! use rustomium_url::Url;
//!
//! let base = Url::parse("https://example.com/a/b?q#f").unwrap();
//! let url = Url::parse_with_base("../c?x=1", Some(&base)).unwrap();
//! assert_eq!(url.href(), "https://example.com/c?x=1");
//! assert_eq!(url.origin().ascii_serialization(), "https://example.com");
//! ```
//!
//! Measured against WPT `url/resources/*.json` with `cargo xtask url`.

#![forbid(unsafe_code)]

pub mod form_urlencoded;
mod host;
mod origin;
mod parser;
pub mod pattern;
pub mod percent;
pub mod psl;

use std::fmt;

pub use host::Host;
pub use origin::{OpaqueOrigin, Origin};
pub use psl::Site;

/// Encodes a URL query with a document's character encoding (see
/// [`Url::parse_with_encoding`]).
pub type QueryEncoder<'a> = &'a dyn Fn(&str) -> Vec<u8>;

use parser::{Failure, State};
use percent::EncodeSet;

/// Parsing failed: the input is not a valid URL (the `URL` constructor throws a `TypeError`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseError;

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid URL")
    }
}

impl std::error::Error for ParseError {}

impl From<Failure> for ParseError {
    fn from(_: Failure) -> Self {
        ParseError
    }
}

/// A URL's path. <https://url.spec.whatwg.org/#concept-url-path>
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Path {
    /// An opaque path (formerly "cannot-be-a-base-URL"), e.g. `mailto:x`.
    Opaque(String),
    /// A list of percent-encoded segments.
    Segments(Vec<String>),
}

/// A parsed URL. <https://url.spec.whatwg.org/#concept-url>
///
/// Components are stored already percent-encoded, exactly as the spec's URL
/// record holds them; [`Url::href`] serializes them.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Url {
    scheme: String,
    username: String,
    password: String,
    host: Option<Host>,
    port: Option<u16>,
    path: Path,
    query: Option<String>,
    fragment: Option<String>,
}

/// <https://url.spec.whatwg.org/#special-scheme>
pub fn is_special_scheme(scheme: &str) -> bool {
    matches!(scheme, "ftp" | "file" | "http" | "https" | "ws" | "wss")
}

/// Domain to ASCII with `beStrict` = false: UTS #46 processing plus the
/// forbidden domain code point check. The input may contain any bytes
/// (hosts are percent-decoded before this step).
///
/// <https://url.spec.whatwg.org/#concept-domain-to-ascii>
pub fn domain_to_ascii(domain: &str) -> Result<String, ParseError> {
    host::domain_to_ascii(domain.as_bytes()).map_err(|_| ParseError)
}

/// <https://url.spec.whatwg.org/#default-port>
pub fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "ftp" => Some(21),
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        _ => None,
    }
}

impl Url {
    fn empty() -> Url {
        Url {
            scheme: String::new(),
            username: String::new(),
            password: String::new(),
            host: None,
            port: None,
            path: Path::Segments(Vec::new()),
            query: None,
            fragment: None,
        }
    }

    /// Parses an absolute URL.
    pub fn parse(input: &str) -> Result<Url, ParseError> {
        Url::parse_with_base(input, None)
    }

    /// The API URL parser: parses `input` against an optional `base`.
    ///
    /// <https://url.spec.whatwg.org/#api-url-parser>
    pub fn parse_with_base(input: &str, base: Option<&Url>) -> Result<Url, ParseError> {
        let mut url = Url::empty();
        parser::basic_parse(input, base, &mut url, None, None)?;
        Ok(url)
    }

    /// Parses `input` relative to `base` with an encoding override: the
    /// query of a special URL is encoded with `encode` (which turns
    /// characters the encoding cannot represent into `&#NNNN;` references)
    /// before percent-encoding, as for URLs in documents with a legacy
    /// character encoding.
    ///
    /// <https://url.spec.whatwg.org/#concept-basic-url-parser> (encoding)
    pub fn parse_with_encoding(
        input: &str,
        base: Option<&Url>,
        encode: QueryEncoder<'_>,
    ) -> Result<Url, ParseError> {
        let mut url = Url::empty();
        parser::basic_parse(input, base, &mut url, None, Some(encode))?;
        Ok(url)
    }

    /// Parses `input` relative to `self`.
    pub fn join(&self, input: &str) -> Result<Url, ParseError> {
        Url::parse_with_base(input, Some(self))
    }

    /// Whether the scheme is special. <https://url.spec.whatwg.org/#is-special>
    pub fn is_special(&self) -> bool {
        is_special_scheme(&self.scheme)
    }

    /// <https://url.spec.whatwg.org/#include-credentials>
    pub fn includes_credentials(&self) -> bool {
        !self.username.is_empty() || !self.password.is_empty()
    }

    /// <https://url.spec.whatwg.org/#url-opaque-path>
    pub fn has_opaque_path(&self) -> bool {
        matches!(self.path, Path::Opaque(_))
    }

    /// <https://url.spec.whatwg.org/#cannot-have-a-username-password-port>
    fn cannot_have_username_password_port(&self) -> bool {
        self.host.as_ref().is_none_or(Host::is_empty) || self.scheme == "file"
    }

    /// The scheme, lowercase, without the trailing `:`.
    pub fn scheme(&self) -> &str {
        &self.scheme
    }

    /// The host, if any.
    pub fn host(&self) -> Option<&Host> {
        self.host.as_ref()
    }

    /// The port, or `None` if absent or equal to the scheme's default port.
    pub fn port(&self) -> Option<u16> {
        self.port
    }

    /// The port, falling back to the scheme's default port.
    pub fn port_or_known_default(&self) -> Option<u16> {
        self.port.or_else(|| default_port(&self.scheme))
    }

    /// The path segments, or `None` for an opaque path.
    pub fn path_segments(&self) -> Option<&[String]> {
        match &self.path {
            Path::Segments(s) => Some(s),
            Path::Opaque(_) => None,
        }
    }

    /// The query without `?`, or `None` if there is none.
    pub fn query(&self) -> Option<&str> {
        self.query.as_deref()
    }

    /// The fragment without `#`, or `None` if there is none.
    pub fn fragment(&self) -> Option<&str> {
        self.fragment.as_deref()
    }

    /// The URL serializer. <https://url.spec.whatwg.org/#concept-url-serializer>
    pub fn serialize(&self, exclude_fragment: bool) -> String {
        let mut out = String::with_capacity(64);
        out.push_str(&self.scheme);
        out.push(':');
        if let Some(host) = &self.host {
            out.push_str("//");
            if self.includes_credentials() {
                out.push_str(&self.username);
                if !self.password.is_empty() {
                    out.push(':');
                    out.push_str(&self.password);
                }
                out.push('@');
            }
            out.push_str(&host.to_string());
            if let Some(port) = self.port {
                out.push(':');
                out.push_str(&port.to_string());
            }
        }
        if self.host.is_none()
            && let Path::Segments(segs) = &self.path
            && segs.len() > 1
            && segs[0].is_empty()
        {
            out.push_str("/.");
        }
        out.push_str(&self.pathname());
        if let Some(q) = &self.query {
            out.push('?');
            out.push_str(q);
        }
        if !exclude_fragment && let Some(f) = &self.fragment {
            out.push('#');
            out.push_str(f);
        }
        out
    }

    /// The URL without its fragment.
    pub fn without_fragment(&self) -> Url {
        Url {
            fragment: None,
            ..self.clone()
        }
    }

    /// The origin. <https://url.spec.whatwg.org/#concept-url-origin>
    pub fn origin(&self) -> Origin {
        match self.scheme.as_str() {
            "blob" => {
                // The blob URL store is not consulted yet; fall back to the
                // path's origin as the spec does when there is no entry.
                let Path::Opaque(path) = &self.path else {
                    return Origin::new_opaque();
                };
                match Url::parse(path) {
                    Ok(inner) if matches!(inner.scheme.as_str(), "http" | "https") => {
                        inner.origin()
                    }
                    _ => Origin::new_opaque(),
                }
            }
            "ftp" | "http" | "https" | "ws" | "wss" => Origin::Tuple {
                scheme: self.scheme.clone(),
                host: self.host.clone().unwrap_or(Host::Empty),
                port: self.port,
            },
            // "file" is implementation-defined; like other browsers we use an opaque origin.
            _ => Origin::new_opaque(),
        }
    }

    // --- URL API getters (https://url.spec.whatwg.org/#api) -----------------

    /// <https://url.spec.whatwg.org/#dom-url-href>
    pub fn href(&self) -> String {
        self.serialize(false)
    }

    /// <https://url.spec.whatwg.org/#dom-url-protocol>
    pub fn protocol(&self) -> String {
        format!("{}:", self.scheme)
    }

    /// <https://url.spec.whatwg.org/#dom-url-username>
    pub fn username(&self) -> &str {
        &self.username
    }

    /// <https://url.spec.whatwg.org/#dom-url-password>
    pub fn password(&self) -> &str {
        &self.password
    }

    /// The `host` getter: serialized host plus `:port` if there is a port.
    /// <https://url.spec.whatwg.org/#dom-url-host>
    pub fn host_with_port(&self) -> String {
        match (&self.host, self.port) {
            (None, _) => String::new(),
            (Some(h), None) => h.to_string(),
            (Some(h), Some(p)) => format!("{h}:{p}"),
        }
    }

    /// <https://url.spec.whatwg.org/#dom-url-hostname>
    pub fn hostname(&self) -> String {
        self.host.as_ref().map(Host::to_string).unwrap_or_default()
    }

    /// The `port` getter (empty string if there is no port).
    /// <https://url.spec.whatwg.org/#dom-url-port>
    pub fn port_string(&self) -> String {
        self.port.map(|p| p.to_string()).unwrap_or_default()
    }

    /// The URL path serializer. <https://url.spec.whatwg.org/#url-path-serializer>
    pub fn pathname(&self) -> String {
        match &self.path {
            Path::Opaque(p) => p.clone(),
            Path::Segments(segs) => {
                let mut out = String::new();
                for s in segs {
                    out.push('/');
                    out.push_str(s);
                }
                out
            }
        }
    }

    /// <https://url.spec.whatwg.org/#dom-url-search>
    pub fn search(&self) -> String {
        match self.query.as_deref() {
            None | Some("") => String::new(),
            Some(q) => format!("?{q}"),
        }
    }

    /// <https://url.spec.whatwg.org/#dom-url-hash>
    pub fn hash(&self) -> String {
        match self.fragment.as_deref() {
            None | Some("") => String::new(),
            Some(f) => format!("#{f}"),
        }
    }

    // --- URL API setters -----------------------------------------------------

    /// Runs the basic URL parser with a state override. As in the spec, the
    /// URL is modified in place: changes made before a failure are kept
    /// (e.g. setting `host` to `example.com:65536` changes the host only).
    fn parse_override(&mut self, input: &str, state: State) {
        let _ = parser::basic_parse(input, None, self, Some(state), None);
    }

    /// <https://url.spec.whatwg.org/#dom-url-href> (setter). On error the URL is unchanged.
    pub fn set_href(&mut self, value: &str) -> Result<(), ParseError> {
        *self = Url::parse(value)?;
        Ok(())
    }

    /// <https://url.spec.whatwg.org/#dom-url-protocol> (setter).
    pub fn set_protocol(&mut self, value: &str) {
        self.parse_override(&format!("{value}:"), State::SchemeStart);
    }

    /// <https://url.spec.whatwg.org/#dom-url-username> (setter).
    pub fn set_username(&mut self, value: &str) {
        if self.cannot_have_username_password_port() {
            return;
        }
        self.username = percent::utf8_percent_encode(value, EncodeSet::Userinfo);
    }

    /// <https://url.spec.whatwg.org/#dom-url-password> (setter).
    pub fn set_password(&mut self, value: &str) {
        if self.cannot_have_username_password_port() {
            return;
        }
        self.password = percent::utf8_percent_encode(value, EncodeSet::Userinfo);
    }

    /// <https://url.spec.whatwg.org/#dom-url-host> (setter).
    pub fn set_host(&mut self, value: &str) {
        if self.has_opaque_path() {
            return;
        }
        self.parse_override(value, State::Host);
    }

    /// <https://url.spec.whatwg.org/#dom-url-hostname> (setter).
    pub fn set_hostname(&mut self, value: &str) {
        if self.has_opaque_path() {
            return;
        }
        self.parse_override(value, State::Hostname);
    }

    /// <https://url.spec.whatwg.org/#dom-url-port> (setter).
    pub fn set_port(&mut self, value: &str) {
        if self.cannot_have_username_password_port() {
            return;
        }
        if value.is_empty() {
            self.port = None;
        } else {
            self.parse_override(value, State::Port);
        }
    }

    /// <https://url.spec.whatwg.org/#dom-url-pathname> (setter).
    pub fn set_pathname(&mut self, value: &str) {
        if self.has_opaque_path() {
            return;
        }
        self.path = Path::Segments(Vec::new());
        self.parse_override(value, State::PathStart);
    }

    /// <https://url.spec.whatwg.org/#dom-url-search> (setter).
    pub fn set_search(&mut self, value: &str) {
        if value.is_empty() {
            self.query = None;
            return;
        }
        let input = value.strip_prefix('?').unwrap_or(value);
        self.query = Some(String::new());
        self.parse_override(input, State::Query);
    }

    /// <https://url.spec.whatwg.org/#dom-url-hash> (setter).
    pub fn set_hash(&mut self, value: &str) {
        if value.is_empty() {
            self.fragment = None;
            return;
        }
        let input = value.strip_prefix('#').unwrap_or(value);
        self.fragment = Some(String::new());
        self.parse_override(input, State::Fragment);
    }
}

impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.href())
    }
}

impl fmt::Debug for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Url({:?})", self.href())
    }
}

impl std::str::FromStr for Url {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Url, ParseError> {
        Url::parse(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn href(input: &str, base: Option<&str>) -> Option<String> {
        let base = base.map(|b| Url::parse(b).unwrap());
        Url::parse_with_base(input, base.as_ref())
            .ok()
            .map(|u| u.href())
    }

    #[test]
    fn query_encoding_override() {
        // A Latin-1 encoder: other characters become numeric references.
        let latin1 = |s: &str| -> Vec<u8> {
            s.chars()
                .flat_map(|c| match u8::try_from(u32::from(c)) {
                    Ok(b) => vec![b],
                    Err(_) => format!("&#{};", u32::from(c)).into_bytes(),
                })
                .collect()
        };
        let base = Url::parse("http://example.com/a").unwrap();
        let u =
            Url::parse_with_encoding("?end=\u{DF}\u{20AC}#\u{DF}", Some(&base), &latin1).unwrap();
        assert_eq!(u.href(), "http://example.com/a?end=%DF&%238364;#%C3%9F");
        // Not for non-special URLs, nor for ASCII.
        let u = Url::parse_with_encoding("foo:x?\u{DF}", None, &latin1).unwrap();
        assert_eq!(u.href(), "foo:x?%C3%9F");
        let u = Url::parse_with_encoding("?a b", Some(&base), &latin1).unwrap();
        assert_eq!(u.href(), "http://example.com/a?a%20b");
    }

    #[test]
    fn absolute_urls() {
        assert_eq!(
            href(
                "  HTTP://User:Pa ss@EXAMPLE.com:80/a/./b/../c?q r#f g",
                None
            )
            .as_deref(),
            Some("http://User:Pa%20ss@example.com/a/c?q%20r#f%20g")
        );
        assert_eq!(href("mailto:a@b", None).as_deref(), Some("mailto:a@b"));
        assert_eq!(
            href("http://[::1]:8080", None).as_deref(),
            Some("http://[::1]:8080/")
        );
        assert_eq!(href("sc://h/p", None).as_deref(), Some("sc://h/p"));
        assert_eq!(href("http://", None), None);
        assert_eq!(href("http://a:99999", None), None);
        assert_eq!(href("noscheme", None), None);
    }

    #[test]
    fn relative_urls() {
        let base = Some("http://example.org/foo/bar?x#y");
        assert_eq!(
            href("baz", base).as_deref(),
            Some("http://example.org/foo/baz")
        );
        assert_eq!(
            href("?q", base).as_deref(),
            Some("http://example.org/foo/bar?q")
        );
        assert_eq!(
            href("#z", base).as_deref(),
            Some("http://example.org/foo/bar?x#z")
        );
        assert_eq!(href("//other/x", base).as_deref(), Some("http://other/x"));
        assert_eq!(
            href("\\\\other\\x", base).as_deref(),
            Some("http://other/x")
        );
        assert_eq!(
            href("../../../..", base).as_deref(),
            Some("http://example.org/")
        );
        assert_eq!(
            href("", base).as_deref(),
            Some("http://example.org/foo/bar?x")
        );
    }

    #[test]
    fn file_urls() {
        assert_eq!(
            href("file:c:\\foo\\bar.html", None).as_deref(),
            Some("file:///c:/foo/bar.html")
        );
        assert_eq!(
            href("file://localhost/x", None).as_deref(),
            Some("file:///x")
        );
        assert_eq!(
            href("C|/x", Some("file:///D:/y")).as_deref(),
            Some("file:///C:/x")
        );
        assert_eq!(
            href("/z", Some("file:///D:/y")).as_deref(),
            Some("file:///D:/z")
        );
        assert_eq!(
            href("..", Some("file:///C:/")).as_deref(),
            Some("file:///C:/")
        );
    }

    #[test]
    fn setters() {
        let mut u = Url::parse("http://example.net/path?q#h").unwrap();
        u.set_protocol("https");
        u.set_host("example.com:8080");
        u.set_pathname("/a b");
        u.set_search("x=1");
        u.set_hash("frag");
        u.set_username("me");
        assert_eq!(u.href(), "https://me@example.com:8080/a%20b?x=1#frag");
        u.set_port("443");
        assert_eq!(u.port(), None);
        u.set_hostname("bad host");
        assert_eq!(u.hostname(), "example.com");
        u.set_protocol("foo");
        assert_eq!(u.scheme(), "https");
        u.set_search("");
        u.set_hash("");
        assert_eq!(u.href(), "https://me@example.com/a%20b");
    }

    #[test]
    fn opaque_paths_keep_spaces() {
        assert_eq!(href("sc:a b ?q", None).as_deref(), Some("sc:a b%20?q"));
        assert_eq!(href("data:x ", None).as_deref(), Some("data:x"));
    }
}
