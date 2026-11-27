//! Network errors. In Fetch terms every one of these is a "network error";
//! the variants exist for diagnostics (net-internals, devtools, error pages).

use std::fmt;

use serde::{Deserialize, Serialize};

/// Why a fetch failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NetError {
    /// The request URL (or a redirect target) is not a valid URL.
    InvalidUrl(String),
    /// The scheme cannot be fetched (e.g. `ftp:`, or `file:` when disabled).
    UnsupportedScheme(String),
    /// The request was rejected before it was sent (bad method, header, size...).
    InvalidRequest(String),
    /// DNS resolution or the TCP connection failed.
    Connect(String),
    /// The TLS handshake failed (including certificate errors).
    Tls(String),
    /// The server's HTTP response was malformed or the connection broke.
    Http(String),
    /// More than 20 redirects (<https://fetch.spec.whatwg.org/#http-redirect-fetch>).
    TooManyRedirects,
    /// A redirect happened and the request's redirect mode is "error".
    RedirectNotAllowed,
    /// The response did not arrive in time.
    Timeout,
    /// The request was cancelled.
    Cancelled,
    /// The (decoded) body exceeds the configured size limit.
    BodyTooLarge,
    /// The `Content-Encoding` could not be decoded.
    Decoding(String),
    /// A `file:` URL could not be read.
    File(String),
    /// A `data:` URL could not be processed.
    DataUrl,
    /// The network service is not running (crashed or shut down).
    ServiceUnavailable,
    /// A message from the network service failed validation.
    Protocol(String),
    /// The CORS protocol or the request mode blocked the response
    /// (<https://fetch.spec.whatwg.org/#http-cors-protocol>).
    Cors(String),
    /// The response was blocked: opaque response blocking (a cross-origin
    /// document or data fetched as a script, style sheet, font or track) or
    /// `X-Content-Type-Options: nosniff` with the wrong MIME type.
    Blocked(String),
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NetError::InvalidUrl(u) => write!(f, "invalid URL: {u}"),
            NetError::UnsupportedScheme(s) => write!(f, "unsupported URL scheme: {s}"),
            NetError::InvalidRequest(r) => write!(f, "invalid request: {r}"),
            NetError::Connect(e) => write!(f, "connection failed: {e}"),
            NetError::Tls(e) => write!(f, "TLS error: {e}"),
            NetError::Http(e) => write!(f, "HTTP error: {e}"),
            NetError::TooManyRedirects => f.write_str("too many redirects"),
            NetError::RedirectNotAllowed => f.write_str("redirect not allowed"),
            NetError::Timeout => f.write_str("timed out"),
            NetError::Cancelled => f.write_str("cancelled"),
            NetError::BodyTooLarge => f.write_str("response body too large"),
            NetError::Decoding(e) => write!(f, "content decoding failed: {e}"),
            NetError::File(e) => write!(f, "cannot read file: {e}"),
            NetError::DataUrl => f.write_str("invalid data: URL"),
            NetError::ServiceUnavailable => f.write_str("network service unavailable"),
            NetError::Protocol(e) => write!(f, "network service protocol error: {e}"),
            NetError::Cors(e) => write!(f, "blocked by CORS policy: {e}"),
            NetError::Blocked(e) => write!(f, "blocked: {e}"),
        }
    }
}

impl std::error::Error for NetError {}
