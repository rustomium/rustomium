//! The HTTP client stack: hyper 1.x (HTTP/1.1 and HTTP/2, negotiated with
//! ALPN) over rustls (TLS 1.2/1.3, ring provider), with connection pooling
//! from hyper-util. NET-001 (HTTP/3 comes later) and NET-002.

use std::error::Error as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::{
    Connected, Connection, HttpConnector, capture_connection,
};
use hyper_util::rt::TokioExecutor;
use rustls::pki_types::CertificateDer;
use rustomium_base::load_timing::ConnectionTiming;

use crate::config::NetConfig;
use crate::error::NetError;

type Inner = Client<UseCounting<HttpsConnector<crate::loopback::Connector>>, Full<Bytes>>;

/// The HTTP(S) client: a connection pool, and a pool-less client for the
/// one retry of a request that a stale pooled connection lost (see
/// [`HttpClient::request`]).
#[derive(Clone)]
pub(crate) struct HttpClient {
    pooled: Inner,
    fresh: Inner,
}

impl HttpClient {
    /// Sends `req`. A request whose connection is closed or reset under it
    /// before any response arrives is sent once more on a new connection
    /// when that is safe ([`should_resend`]): servers close idle keep-alive
    /// connections whenever they like, a request can cross the close on the
    /// wire, and a connection can also be reset by something between the
    /// two ends (a filter, a stalled path whose TCP gives up). Request
    /// bodies are always buffered here, so every body can be replayed.
    /// Retries of requests that never left (an idle connection found closed
    /// at dispatch) are hyper-util's own.
    pub(crate) async fn request(
        &self,
        mut req: http::Request<Full<Bytes>>,
    ) -> Result<http::Response<Incoming>, hyper_util::client::legacy::Error> {
        let replay = replica(&req);
        let capture = capture_connection(&mut req);
        let result = self.pooled.request(req).await;
        let uses = capture.connection_metadata().as_ref().and_then(|c| {
            let mut extensions = http::Extensions::new();
            c.get_extras(&mut extensions);
            extensions.get::<ConnUses>().cloned()
        });
        let error = match result {
            Ok(response) => {
                if let Some(u) = uses {
                    u.0.fetch_add(1, Ordering::Relaxed);
                }
                return Ok(response);
            }
            Err(e) => e,
        };
        let reused = uses.is_some_and(|u| u.0.load(Ordering::Relaxed) > 0);
        if !should_resend(&error, replay.method(), reused) {
            return Err(error);
        }
        if crate::fetch::net_log() {
            eprintln!(
                "rustomium: net: resending {} {} on a new connection (lost on a {} one): {}",
                replay.method(),
                replay.uri(),
                if reused { "reused" } else { "fresh" },
                classify(&error)
            );
        }
        self.fresh.request(replay).await
    }
}

/// A copy of `req` to send again (no extensions: none are set on requests).
fn replica(req: &http::Request<Full<Bytes>>) -> http::Request<Full<Bytes>> {
    let mut r = http::Request::new(req.body().clone());
    *r.method_mut() = req.method().clone();
    *r.uri_mut() = req.uri().clone();
    *r.version_mut() = req.version();
    *r.headers_mut() = req.headers().clone();
    r
}

/// Why a request failed before its response head, as far as resending goes.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Lost {
    /// The connection was closed or reset (or ended) under the request.
    /// The server may or may not have seen the request.
    Closed,
    /// HTTP/2 GOAWAY: the server is going away. Streams above its last
    /// stream id were not processed, but a GOAWAY can also come with a
    /// connection error, so this is treated like `Closed` minus the reuse
    /// condition.
    GoAway,
    /// HTTP/2 `REFUSED_STREAM`: the server guarantees it did no processing
    /// (RFC 9113 §8.7).
    Refused,
}

/// What, in the error chain of `e`, lost the request (`None`: something
/// else, such as a connect, TLS or protocol error).
fn lost(e: &hyper_util::client::legacy::Error) -> Option<Lost> {
    if e.is_connect() {
        return None;
    }
    let io_lost = |io: &std::io::Error| {
        use std::io::ErrorKind::*;
        matches!(
            io.kind(),
            ConnectionReset | ConnectionAborted | BrokenPipe | NotConnected | UnexpectedEof
        )
    };
    let mut source = e.source();
    while let Some(s) = source {
        if let Some(h2) = s.downcast_ref::<h2::Error>() {
            if h2.is_remote() && h2.is_reset() && h2.reason() == Some(h2::Reason::REFUSED_STREAM) {
                return Some(Lost::Refused);
            }
            if h2.is_remote() && h2.is_go_away() {
                return Some(Lost::GoAway);
            }
            if h2.get_io().is_some_and(io_lost) {
                return Some(Lost::Closed);
            }
        } else if let Some(h) = s.downcast_ref::<hyper::Error>() {
            if h.is_incomplete_message() {
                return Some(Lost::Closed);
            }
        } else if let Some(io) = s.downcast_ref::<std::io::Error>()
            && io_lost(io)
        {
            return Some(Lost::Closed);
        }
        source = s.source();
    }
    None
}

/// Whether a request that failed with `e` (before any response head) is
/// sent again, following Chromium's `HttpNetworkTransaction`
/// (`ShouldResendRequest` and the HTTP/2 cases of `HandleIOError`) and
/// Firefox's `nsHttpTransaction` (restart on `NS_ERROR_NET_RESET` with no
/// data received), but stricter for non-idempotent methods, as RFC 9110
/// §9.2.2 asks:
/// - connection closed/reset/aborted, or ended with no (complete) response
///   head (Chromium's `ERR_CONNECTION_RESET`/`CLOSED`/`ABORTED`,
///   `ERR_EMPTY_RESPONSE`, `ERR_SOCKET_NOT_CONNECTED`): on a reused
///   connection, idempotent methods (Chromium resends a POST too; we do
///   not, since the server may have processed it); on a fresh connection,
///   safe methods only (GET, HEAD, OPTIONS, TRACE), as Firefox does. A
///   fresh connection is reset by something other than an idle timeout (a
///   filter or a path that stalled until TCP gave up, as loopback on a
///   busy Windows machine does now and then), and failing the GET fails
///   the page: Perf-Dashboard in Speedometer waits forever for data that
///   one lost fetch never delivers. A server that always resets costs one
///   extra attempt;
/// - HTTP/2 GOAWAY: idempotent methods;
/// - HTTP/2 `REFUSED_STREAM`: any method (provably unprocessed).
fn should_resend(
    e: &hyper_util::client::legacy::Error,
    method: &http::Method,
    reused: bool,
) -> bool {
    resend_after(lost(e), method, reused)
}

/// [`should_resend`] for a request lost as `lost` says.
fn resend_after(lost: Option<Lost>, method: &http::Method, reused: bool) -> bool {
    match lost {
        Some(Lost::Refused) => true,
        Some(Lost::GoAway) => method.is_idempotent(),
        Some(Lost::Closed) if reused => method.is_idempotent(),
        Some(Lost::Closed) => method.is_safe(),
        None => false,
    }
}

/// How many requests got a response head on a connection: a connection
/// with none is fresh. Rides on the connection's [`Connected`] extras.
#[derive(Clone, Default)]
struct ConnUses(Arc<AtomicU32>);

/// A connector that gives every connection a [`ConnUses`] counter.
#[derive(Clone)]
pub(crate) struct UseCounting<C>(C);

impl<C> tower_service::Service<http::Uri> for UseCounting<C>
where
    C: tower_service::Service<http::Uri>,
    C::Future: Send + 'static,
{
    type Response = Counted<C::Response>;
    type Error = C::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, C::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), C::Error>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, uri: http::Uri) -> Self::Future {
        let secure = uri.scheme() == Some(&http::uri::Scheme::HTTPS);
        let connecting = self.0.call(uri);
        Box::pin(async move {
            let (io, timing) = crate::timing::connection(secure, connecting).await?;
            Ok(Counted {
                io,
                uses: ConnUses::default(),
                timing,
            })
        })
    }
}

/// A connection made by [`UseCounting`].
pub(crate) struct Counted<T> {
    io: T,
    uses: ConnUses,
    /// When it was made (an extension of its responses).
    timing: ConnectionTiming,
}

impl<T: Connection> Connection for Counted<T> {
    fn connected(&self) -> Connected {
        self.io
            .connected()
            .extra(self.uses.clone())
            .extra(self.timing)
    }
}

impl<T: hyper::rt::Read + Unpin> hyper::rt::Read for Counted<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: hyper::rt::ReadBufCursor<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl<T: hyper::rt::Write + Unpin> hyper::rt::Write for Counted<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.io).poll_write_vectored(cx, bufs)
    }
}

fn tls_error(e: impl std::fmt::Display) -> NetError {
    NetError::Tls(e.to_string())
}

/// Builds the rustls client configuration: the ring provider, safe default
/// protocol versions (TLS 1.2 and 1.3), and either the OS verifier or only
/// the configured extra roots.
pub(crate) fn tls_config(config: &NetConfig) -> Result<rustls::ClientConfig, NetError> {
    // rustls 0.23.48 deprecated the ring provider because it has no
    // post-quantum key exchange; moving to another provider is a separate
    // decision (aws-lc-rs would add a C/CMake build).
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(tls_error)?;
    let extra: Vec<CertificateDer<'static>> = config
        .extra_root_certificates
        .iter()
        .map(|der| CertificateDer::from(der.clone()))
        .collect();
    let tls = if config.use_platform_verifier {
        let verifier = if extra.is_empty() {
            rustls_platform_verifier::Verifier::new(provider)
        } else {
            rustls_platform_verifier::Verifier::new_with_extra_roots(extra, provider)
        }
        .map_err(tls_error)?;
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth()
    } else {
        let mut roots = rustls::RootCertStore::empty();
        for cert in extra {
            roots.add(cert).map_err(tls_error)?;
        }
        builder.with_root_certificates(roots).with_no_client_auth()
    };
    Ok(tls)
}

/// Builds the pooled client. Must be called within a Tokio runtime context.
pub(crate) fn build_client(config: &NetConfig) -> Result<HttpClient, NetError> {
    let tls = tls_config(config)?;
    let mut http = HttpConnector::new_with_resolver(crate::timing::Resolver::new());
    // The HTTPS connector wraps this one, so it must accept https: URIs.
    http.enforce_http(false);
    http.set_connect_timeout(Some(Duration::from_millis(config.connect_timeout_ms)));
    http.set_nodelay(true);
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(tls)
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .wrap_connector(crate::loopback::Connector(http));
    let connector = UseCounting(https);
    Ok(HttpClient {
        pooled: Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(6)
            .build(connector.clone()),
        fresh: Client::builder(TokioExecutor::new())
            .pool_max_idle_per_host(0)
            .build(connector),
    })
}

/// Builds the client for WebSocket handshakes: HTTP/1.1 only (ALPN
/// `http/1.1`, since the upgrade needs HTTP/1.1) and no pooling (an
/// upgraded connection belongs to its socket). Must be called within a
/// Tokio runtime context.
pub(crate) fn build_ws_client(config: &NetConfig) -> Result<HttpClient, NetError> {
    let tls = tls_config(config)?;
    let mut http = HttpConnector::new_with_resolver(crate::timing::Resolver::new());
    http.enforce_http(false);
    http.set_connect_timeout(Some(Duration::from_millis(config.connect_timeout_ms)));
    http.set_nodelay(true);
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(tls)
        .https_or_http()
        .enable_http1()
        .wrap_connector(crate::loopback::Connector(http));
    // Without pooling no connection is reused, so nothing is resent.
    let client = Client::builder(TokioExecutor::new())
        .pool_max_idle_per_host(0)
        .build(UseCounting(https));
    Ok(HttpClient {
        pooled: client.clone(),
        fresh: client,
    })
}

/// Whether `e` or anything it wraps is a rustls error. I/O errors are
/// unwrapped explicitly: hyper-rustls wraps the TLS error in two layers of
/// `io::Error`, and `io::Error::source` skips the wrapped error itself.
fn is_tls_error(e: &(dyn std::error::Error + 'static)) -> bool {
    if e.is::<rustls::Error>() {
        return true;
    }
    if let Some(io) = e.downcast_ref::<std::io::Error>()
        && let Some(inner) = io.get_ref()
        && is_tls_error(inner)
    {
        return true;
    }
    e.source().is_some_and(is_tls_error)
}

/// Maps a hyper-util client error to a [`NetError`].
pub(crate) fn classify(e: &hyper_util::client::legacy::Error) -> NetError {
    let mut chain = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        chain.push_str(": ");
        chain.push_str(&s.to_string());
        source = s.source();
    }
    if is_tls_error(e) {
        NetError::Tls(chain)
    } else if e.is_connect() {
        NetError::Connect(chain)
    } else {
        NetError::Http(chain)
    }
}

/// Characters sent as-is in the request target; everything else is
/// percent-encoded so that `http::Uri` accepts any WHATWG-serialized URL.
fn is_uri_safe(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'-' | b'.'
                | b'_'
                | b'~'
                | b'!'
                | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
                | b':'
                | b'@'
                | b'/'
                | b'?'
                | b'%'
        )
}

/// The request URI for `url`: no credentials, no fragment.
pub(crate) fn request_uri(url: &rustomium_url::Url) -> Result<http::Uri, NetError> {
    let mut target = url.pathname();
    if let Some(q) = url.query() {
        target.push('?');
        target.push_str(q);
    }
    let mut escaped = String::with_capacity(target.len());
    for &b in target.as_bytes() {
        if is_uri_safe(b) {
            escaped.push(b as char);
        } else {
            escaped.push_str(&format!("%{b:02X}"));
        }
    }
    let uri = format!("{}://{}{}", url.scheme(), url.host_with_port(), escaped);
    uri.parse()
        .map_err(|e: http::uri::InvalidUri| NetError::InvalidUrl(format!("{url}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_uris() {
        let u =
            rustomium_url::Url::parse("https://user:pw@[::1]:8443/a|b{c}?q=\"x\"#frag").unwrap();
        assert_eq!(
            request_uri(&u).unwrap().to_string(),
            "https://[::1]:8443/a%7Cb%7Bc%7D?q=%22x%22"
        );
    }

    #[test]
    fn resend_rules() {
        use http::Method;
        let closed = Some(Lost::Closed);
        // Reused connection: idempotent methods.
        for m in [Method::GET, Method::HEAD, Method::PUT, Method::DELETE] {
            assert!(resend_after(closed, &m, true), "{m}");
        }
        assert!(!resend_after(closed, &Method::POST, true));
        // Fresh connection: safe methods only.
        for m in [Method::GET, Method::HEAD, Method::OPTIONS] {
            assert!(resend_after(closed, &m, false), "{m}");
        }
        for m in [Method::PUT, Method::DELETE, Method::POST] {
            assert!(!resend_after(closed, &m, false), "{m}");
        }
        assert!(resend_after(Some(Lost::Refused), &Method::POST, false));
        assert!(resend_after(Some(Lost::GoAway), &Method::GET, false));
        assert!(!resend_after(Some(Lost::GoAway), &Method::POST, true));
        assert!(!resend_after(None, &Method::GET, true));
    }

    #[test]
    fn tls_config_without_platform_verifier() {
        let config = NetConfig {
            use_platform_verifier: false,
            ..NetConfig::default()
        };
        assert!(tls_config(&config).is_ok());
        let bad = NetConfig {
            use_platform_verifier: false,
            extra_root_certificates: vec![b"not a certificate".to_vec()],
            ..NetConfig::default()
        };
        assert!(matches!(tls_config(&bad), Err(NetError::Tls(_))));
    }
}
