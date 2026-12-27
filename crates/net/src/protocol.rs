//! The network service's IPC protocol.
//!
//! The service runs as its own process kind ([`ProcessKind::Network`],
//! today on a thread via `ThreadLauncher`). Clients send [`ToNetwork`] and
//! receive [`FromNetwork`]; every fetch is identified by a client-chosen
//! [`RequestId`]. A fetch produces exactly one terminal event ([`FromNetwork::Done`]
//! or [`FromNetwork::Failed`]), preceded on success by one
//! [`FromNetwork::Head`] and any number of [`FromNetwork::Body`] chunks.
//!
//! Messages to the service may come from less-privileged processes
//! (renderers), so [`ToNetwork`] implements [`Validate`] (SEC-004) and the
//! service checks every message before acting on it.
//!
//! [`ProcessKind::Network`]: rustomium_ipc::ProcessKind::Network

use rustomium_base::load_timing::LoadTiming;
use rustomium_integrity::{Metadata, PublicKey};
use rustomium_ipc::{Validate, ValidationError};
use serde::{Deserialize, Serialize};

use crate::config::NetConfig;
use crate::error::NetError;
use crate::headers::{Headers, is_valid_header_name, is_valid_header_value};
pub use crate::http_cache::{CacheMode, CachedResponse};
use crate::metadata::{Initiator, Purpose};
use crate::site_lock::SiteLock;

/// Longest URL accepted (the same 2 MiB limit Chromium uses).
pub const MAX_URL_LENGTH: usize = 2 * 1024 * 1024;
/// Largest request body accepted over IPC.
pub const MAX_REQUEST_BODY: usize = 32 * 1024 * 1024;
/// Largest response body chunk sent in one [`FromNetwork::Body`].
pub const MAX_CHUNK: usize = 256 * 1024;
/// Most keys in [`FetchRequest::signed_by`].
const MAX_KEYS: usize = 64;
const MAX_HEADERS: usize = 256;
const MAX_HEADER_BYTES: usize = 256 * 1024;
const MAX_TIMEOUT_MS: u64 = 10 * 60 * 1000;
/// Largest credit granted at once ([`ToNetwork::Credit`],
/// [`FetchRequest::credit`]).
pub const MAX_CREDIT: u64 = 1 << 30;

/// Identifies a renderer connection to the network service (chosen by the
/// browser, see [`ToNetwork::Connect`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ConnectionId(pub u64);

/// Identifies one fetch on one client connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RequestId(pub u64);

/// <https://fetch.spec.whatwg.org/#concept-request-redirect-mode>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum RedirectMode {
    /// Follow redirects (up to 20).
    #[default]
    Follow,
    /// A redirect is a network error.
    Error,
    /// Return the redirect response itself.
    Manual,
    /// Follow redirects, but not out of the connection's site: such a one
    /// ends the request with a [`ResponseType::Elsewhere`] response. For
    /// form submissions, which must not be sent twice when another process
    /// is to show their result.
    WithinSite,
}

/// <https://fetch.spec.whatwg.org/#concept-request-credentials-mode>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CredentialsMode {
    /// Never send or store cookies.
    Omit,
    /// Only for requests to the request's origin.
    SameOrigin,
    /// Always send and store cookies.
    #[default]
    Include,
}

/// <https://fetch.spec.whatwg.org/#concept-request-mode>
///
/// The network service enforces the mode (see [`crate::cors`]): a renderer
/// cannot read a cross-origin response unless the server allows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum RequestMode {
    /// A navigation (the browser decides; only for documents).
    Navigate,
    /// Cross-origin URLs (also after redirects) are a network error.
    SameOrigin,
    /// Cross-origin responses are opaque: with destination "other"
    /// (`fetch(…, {mode: 'no-cors'})`) the service removes their status,
    /// headers and body; subresources (images, scripts, styles, fonts) keep
    /// their body for the renderer, minus HTML/JSON/XML bodies for images
    /// (opaque-response blocking, simplified). Only CORS-safelisted methods
    /// and headers are allowed.
    #[default]
    NoCors,
    /// Cross-origin requests use the CORS protocol: preflights, the
    /// `Origin` header and the CORS check of every response (including
    /// redirects). Failures are network errors.
    Cors,
}

/// How a response may be exposed to the requester
/// (<https://fetch.spec.whatwg.org/#concept-response-type>).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ResponseType {
    /// Same-origin (or browser-initiated): everything but `Set-Cookie`.
    #[default]
    Basic,
    /// Cross-origin, passed the CORS check; headers are already filtered to
    /// the safelisted and exposed ones.
    Cors,
    /// Cross-origin `no-cors` response.
    Opaque,
    /// A redirect returned for redirect mode "manual".
    OpaqueRedirect,
    /// A redirect to another site that was not followed
    /// ([`RedirectMode::WithinSite`]), after all checks: the last URL is
    /// where it leads. Only 307 and 308 take the request's body there.
    Elsewhere,
}

/// <https://fetch.spec.whatwg.org/#concept-request-destination> (subset).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Destination {
    /// A top-level or frame navigation. Only navigations may load `file:` URLs.
    Document,
    /// A style sheet.
    Style,
    /// A classic or module script.
    Script,
    /// An image.
    Image,
    /// A font.
    Font,
    /// `<audio>` media.
    Audio,
    /// `<video>` media.
    Video,
    /// A `<track>` (WebVTT) file.
    Track,
    /// `fetch()`/XHR and anything else (the empty destination).
    #[default]
    Other,
    /// A JSON module.
    Json,
    /// A text module.
    Text,
}

/// A request. <https://fetch.spec.whatwg.org/#concept-request>
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchRequest {
    /// Absolute URL.
    pub url: String,
    /// Method (e.g. `GET`), case-sensitive as given except for the standard methods.
    pub method: String,
    /// Author or browser request headers. Forbidden request-headers are rejected.
    pub headers: Headers,
    /// Request body (not allowed for `GET`/`HEAD`).
    pub body: Option<Vec<u8>>,
    /// Destination.
    pub destination: Destination,
    /// Redirect mode.
    pub redirect: RedirectMode,
    /// Credentials mode.
    pub credentials: CredentialsMode,
    /// Request mode (CORS is enforced by the service).
    #[serde(default)]
    pub mode: RequestMode,
    /// The request's origin (ASCII serialization), or `None` for
    /// browser-initiated navigations.
    pub origin: Option<String>,
    /// The `Referer` to send, if any (already reduced by the referrer policy).
    pub referrer: Option<String>,
    /// Time allowed until the response head arrives, overriding the service default.
    pub timeout_ms: Option<u64>,
    /// The cache mode (<https://fetch.spec.whatwg.org/#concept-request-cache-mode>).
    #[serde(default)]
    pub cache: CacheMode,
    /// A download for the browser: no body size limit. Only honoured on the
    /// browser's own connection (site-locked connections clear it).
    #[serde(default)]
    pub download: bool,
    /// Consumer-driven flow control (media streams): with `Some(bytes)`
    /// the service delivers about `bytes` of body (at most one chunk more)
    /// and then stops reading the response from the socket until the client
    /// grants more with [`ToNetwork::Credit`]. `None` (the default): the
    /// body streams as fast as the network allows.
    #[serde(default)]
    pub credit: Option<u64>,
    /// A stream that may stay open, and idle, indefinitely (`EventSource`):
    /// the body has no idle timeout, and with flow control
    /// ([`FetchRequest::credit`]) no total size limit (the consumer bounds
    /// what is buffered by granting credit as it reads).
    #[serde(default)]
    pub long_lived: bool,
    /// The Ed25519 public keys of the request's integrity metadata: the
    /// response must be signed with one of them (none: with any or not at
    /// all), and the request asks for such a signature.
    #[serde(default)]
    pub signed_by: Vec<PublicKey>,
    /// What the URLs of its redirects are checked against (the requester's
    /// Content Security Policy).
    #[serde(default)]
    pub csp: Option<Box<rustomium_csp::Guard>>,
    /// The same for the form that is submitted (`form-action`), where the
    /// frame's `frame-src` is [`FetchRequest::csp`].
    #[serde(default)]
    pub form_csp: Option<Box<rustomium_csp::Guard>>,
    /// Who started it, for navigations (others have [`FetchRequest::origin`]).
    #[serde(default)]
    pub initiator: Initiator,
    /// What it is for, where the destination does not say.
    #[serde(default)]
    pub purpose: Option<Purpose>,
}

impl FetchRequest {
    /// A `GET` request with defaults (destination "other", follow redirects, include credentials).
    pub fn get(url: impl Into<String>) -> FetchRequest {
        FetchRequest {
            url: url.into(),
            method: "GET".into(),
            headers: Headers::new(),
            body: None,
            destination: Destination::Other,
            redirect: RedirectMode::Follow,
            credentials: CredentialsMode::Include,
            mode: RequestMode::NoCors,
            origin: None,
            referrer: None,
            timeout_ms: None,
            cache: CacheMode::Default,
            download: false,
            credit: None,
            long_lived: false,
            signed_by: Vec::new(),
            csp: None,
            form_csp: None,
            initiator: Initiator::default(),
            purpose: None,
        }
    }

    /// A navigation request for `url`, started by the user.
    pub fn navigate(url: impl Into<String>) -> FetchRequest {
        FetchRequest {
            destination: Destination::Document,
            mode: RequestMode::Navigate,
            ..FetchRequest::get(url)
        }
    }

    /// Sets the method.
    pub fn with_method(mut self, method: impl Into<String>) -> FetchRequest {
        self.method = method.into();
        self
    }

    /// Sets what its redirects are checked against.
    pub fn with_csp(mut self, guard: Option<Box<rustomium_csp::Guard>>) -> FetchRequest {
        self.csp = guard;
        self
    }

    /// Appends a header.
    pub fn with_header(mut self, name: &str, value: &str) -> FetchRequest {
        self.headers.append(name, value.as_bytes());
        self
    }

    /// Sets the body.
    pub fn with_body(mut self, body: impl Into<Vec<u8>>) -> FetchRequest {
        self.body = Some(body.into());
        self
    }

    /// Sets the destination.
    pub fn with_destination(mut self, destination: Destination) -> FetchRequest {
        self.destination = destination;
        self
    }

    /// Sets the redirect mode.
    pub fn with_redirect(mut self, redirect: RedirectMode) -> FetchRequest {
        self.redirect = redirect;
        self
    }

    /// Sets the request mode.
    pub fn with_mode(mut self, mode: RequestMode) -> FetchRequest {
        self.mode = mode;
        self
    }

    /// Sets the request's origin.
    pub fn with_origin(mut self, origin: impl Into<String>) -> FetchRequest {
        self.origin = Some(origin.into());
        self
    }

    /// Sets the credentials mode.
    pub fn with_credentials(mut self, credentials: CredentialsMode) -> FetchRequest {
        self.credentials = credentials;
        self
    }

    /// Sets the head timeout.
    pub fn with_timeout_ms(mut self, ms: u64) -> FetchRequest {
        self.timeout_ms = Some(ms);
        self
    }

    /// Sets the cache mode.
    pub fn with_cache(mut self, cache: CacheMode) -> FetchRequest {
        self.cache = cache;
        self
    }

    /// Turns on flow control with an initial credit of `bytes` (see
    /// [`FetchRequest::credit`]).
    pub fn with_credit(mut self, bytes: u64) -> FetchRequest {
        self.credit = Some(bytes);
        self
    }

    /// Marks the request as a long-lived stream (see
    /// [`FetchRequest::long_lived`]).
    pub fn with_long_lived(mut self) -> FetchRequest {
        self.long_lived = true;
        self
    }

    /// Takes the public keys (`ed25519-…`) from the request's integrity
    /// metadata ([`FetchRequest::signed_by`]). Its digests are not checked
    /// here but by whoever uses the response.
    pub fn with_integrity(mut self, metadata: &str) -> FetchRequest {
        if metadata.contains('-') {
            self.signed_by = Metadata::parse(metadata).keys().to_vec();
            self.signed_by.truncate(MAX_KEYS);
        }
        self
    }
}

/// A response's metadata. <https://fetch.spec.whatwg.org/#concept-response>
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseHead {
    /// Every URL fetched, the last being the final URL (after redirects).
    pub url_list: Vec<String>,
    /// HTTP status (200 for `data:`, `file:` and `about:blank`).
    pub status: u16,
    /// Reason phrase (HTTP/1.x) or the canonical one.
    pub status_text: String,
    /// Response headers.
    pub headers: Headers,
    /// `HTTP/1.1`, `HTTP/2`, or empty for non-HTTP schemes.
    pub http_version: String,
    /// How the response may be exposed (set by the CORS layer).
    #[serde(default)]
    pub response_type: ResponseType,
    /// When it came to be (the end and the sizes follow the body, see
    /// [`FromNetwork::Timing`]).
    #[serde(default)]
    pub timing: Box<LoadTiming>,
}

impl ResponseHead {
    /// The final URL.
    pub fn url(&self) -> &str {
        self.url_list.last().map_or("", String::as_str)
    }

    /// Whether a redirect was followed.
    pub fn redirected(&self) -> bool {
        self.url_list.len() > 1
    }
}

/// A WebSocket to open (<https://websockets.spec.whatwg.org/#dom-websocket-websocket>).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSocketRequest {
    /// The `ws:` or `wss:` URL (no fragment).
    pub url: String,
    /// Subprotocols offered (`Sec-WebSocket-Protocol`), distinct tokens.
    pub protocols: Vec<String>,
    /// The client's origin (`Origin`); on a renderer connection it must be
    /// within the site lock (else the renderer is terminated) and defaults
    /// to `null`.
    pub origin: Option<String>,
}

/// A WebSocket data message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WebSocketMessage {
    /// A text message.
    Text(String),
    /// A binary message.
    Binary(Vec<u8>),
}

impl WebSocketMessage {
    /// The payload length in bytes.
    pub fn len(&self) -> usize {
        match self {
            WebSocketMessage::Text(t) => t.len(),
            WebSocketMessage::Binary(b) => b.len(),
        }
    }

    /// Whether the payload is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Messages to the network service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToNetwork {
    /// Configuration. Only accepted as the very first message on a
    /// connection (sent by the browser right after launching the service);
    /// later ones are rejected, so a renderer cannot change TLS roots.
    Configure(Box<NetConfig>),
    /// Starts a fetch. `id` must not be in use.
    Fetch {
        /// Request id.
        id: RequestId,
        /// The request.
        request: Box<FetchRequest>,
    },
    /// Cancels a fetch; the service answers with [`NetError::Cancelled`] if it was running.
    Cancel {
        /// Request id.
        id: RequestId,
    },
    /// Lets a flow-controlled fetch ([`FetchRequest::credit`]) deliver
    /// `bytes` more of its body. Ignored for other or finished fetches.
    Credit {
        /// Request id.
        id: RequestId,
        /// Additional bytes (at most [`MAX_CREDIT`]).
        bytes: u64,
    },
    /// Opens a connection for a renderer, bound to `lock` (see
    /// [`crate::site_lock`]). The service adopts the transferred link end
    /// and serves it on its own thread. Only honoured on the browser's
    /// control connection (the one the service was started with); on any
    /// other connection it is a violation.
    Connect {
        /// Id reported back in [`FromNetwork::ConnectionClosed`].
        connection: ConnectionId,
        /// The renderer's site lock.
        lock: SiteLock,
        /// The tab's top-level site, when the renderer runs an
        /// out-of-process iframe of another site (D-26): its cookies are
        /// blocked and its cache entries partitioned by this site.
        top_level: Option<SiteLock>,
        /// The service's end of the new link.
        link: rustomium_ipc::os::TransferToken,
    },
    /// Stops the service (on the control connection) or closes this
    /// connection (on a renderer connection).
    Shutdown,
    /// Performance tracing (control connection only): start, or send
    /// what was recorded as [`FromNetwork::Trace`] chunks.
    Trace(rustomium_base::trace::Control),
    /// The answer to [`FromNetwork::SchemeRequest`] (`None`: the scheme
    /// handler failed or has no resource; the fetch fails). Only honoured
    /// on the control connection; on a renderer connection it is a
    /// violation.
    SchemeResponse {
        /// The id of the request.
        id: SchemeRequestId,
        /// The response.
        response: Option<Box<SchemeResponse>>,
    },
    /// Persistent cookies stored in the profile. Also turns on cookie
    /// snapshots ([`FromNetwork::Cookies`]). Control connection only.
    LoadCookies(Vec<crate::cookies::PersistentCookie>),
    /// Deletes cookies created at or after `since_ms` (ms since the epoch;
    /// `None`: all). Control connection only.
    ClearCookies {
        /// Lower bound of the time range.
        since_ms: Option<i64>,
    },
    /// Sends a cookie snapshot now if the jar changed (before shutdown).
    /// Control connection only.
    FlushCookies,
    /// Turns the HTTP cache on (see [`crate::http_cache`]): a memory tier of
    /// `memory_bytes`, and with `persistent` the browser's store behind it
    /// ([`FromNetwork::HttpCacheLookup`] and friends). Private sessions use
    /// the memory tier only. Control connection only.
    EnableHttpCache {
        /// Use the browser's persistent store.
        persistent: bool,
        /// Size of the memory tier.
        memory_bytes: u64,
    },
    /// Removes cached responses stored at or after `since_ms` from the
    /// memory tier (`None`: all). Control connection only.
    ClearHttpCache {
        /// Lower bound of the time range.
        since_ms: Option<i64>,
    },
    /// The answer to [`FromNetwork::HttpCacheLookup`]. Control connection only.
    HttpCacheEntry {
        /// The lookup.
        id: CacheLookupId,
        /// The stored response, if any.
        entry: Option<Box<CachedResponse>>,
    },
    /// The cookies a script of a document at `url` may see
    /// (`document.cookie`, `cookieStore`); answered with
    /// [`FromNetwork::ScriptCookies`]. On a renderer connection the service
    /// answers with an empty list unless `url` is of the connection's site
    /// (third-party documents get no cookies, as their requests do not).
    GetScriptCookies {
        /// Echoed in the answer.
        id: RequestId,
        /// The document's URL (`http`/`https`).
        url: String,
    },
    /// Stores a cookie written by a script (`document.cookie = …`,
    /// `cookieStore.set()`): `cookie` is parsed like a `Set-Cookie` value
    /// with `HttpOnly` cookies refused. Ignored on a renderer connection
    /// unless `url` is of the connection's site. Messages on a connection
    /// are handled in order, so a later [`ToNetwork::GetScriptCookies`] or
    /// fetch sees the cookie.
    SetScriptCookie {
        /// The document's URL (`http`/`https`).
        url: String,
        /// The cookie string.
        cookie: String,
    },
    /// HTTP authentication credentials for `origin` and `realm`, for the
    /// session (the user signed in at the browser's prompt; see
    /// [`crate::auth`]). Control connection only.
    SetHttpAuth {
        /// The origin (ASCII serialization).
        origin: String,
        /// The realm of the challenge.
        realm: String,
        /// The username.
        username: String,
        /// The password.
        password: String,
    },
    /// Forgets every HTTP authentication credential (clearing browsing
    /// data). Control connection only.
    ClearHttpAuth,
    /// The origins with camera or microphone permission (WebRTC v3,
    /// docs/design-webrtc.md §13.6): their peer connections gather host
    /// candidates with real addresses on every interface, as Chrome does.
    /// The whole list each time. Control connection only.
    SetMediaAccess {
        /// Origins (ASCII serializations).
        origins: Vec<String>,
    },
    /// Asks for the bytes each connection moved so far (the task manager,
    /// UI-051); answered with [`FromNetwork::Traffic`]. Control connection
    /// only.
    GetTraffic,
    /// Reports the requests of these connections with
    /// [`FromNetwork::Observed`] (the DevTools Network domain), replacing
    /// the previous list (empty: none). Control connection only.
    Observe(Vec<ObservedConnection>),
    /// Opens a WebSocket (see [`crate::websocket`]). `id` shares the
    /// request id space: a socket is aborted (no closing handshake) with
    /// [`ToNetwork::Cancel`] and may deliver more messages after
    /// [`ToNetwork::Credit`]. Answered with [`FromNetwork::WebSocketOpened`],
    /// messages, and exactly one [`FromNetwork::WebSocketClosed`].
    WebSocketOpen {
        /// Socket id (a request id not in use).
        id: RequestId,
        /// What to connect to.
        request: Box<WebSocketRequest>,
    },
    /// Sends a message on an open WebSocket (dropped while connecting or
    /// once closing).
    WebSocketSend {
        /// Socket id.
        id: RequestId,
        /// The message (at most [`crate::websocket::MAX_MESSAGE`] bytes).
        message: WebSocketMessage,
    },
    /// Starts the closing handshake (while connecting: fails the
    /// connection).
    WebSocketClose {
        /// Socket id.
        id: RequestId,
        /// 1000 or 3000–4999; `None` sends a close frame without a code.
        code: Option<u16>,
        /// At most 123 bytes (empty without a code).
        reason: String,
    },
    /// A command for a peer connection (see [`crate::rtc_protocol`]).
    Rtc {
        /// The peer connection (or certificate).
        id: crate::rtc_protocol::RtcId,
        /// What to do.
        command: Box<crate::rtc_protocol::RtcCommand>,
    },
}

/// A connection whose requests are reported (see [`ToNetwork::Observe`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedConnection {
    /// The connection.
    pub connection: ConnectionId,
    /// Bypass the HTTP cache (DevTools "Disable cache").
    pub bypass_cache: bool,
    /// Headers added to every request (`Network.setExtraHTTPHeaders`).
    pub extra_headers: Headers,
}

/// Most body bytes reported per response in [`Observation::Body`] data
/// (later chunks are only counted).
pub const MAX_OBSERVED_BODY: usize = 1024 * 1024;

/// Most request body bytes reported in [`Observation::Request`].
pub const MAX_OBSERVED_REQUEST_BODY: usize = 64 * 1024;

/// What happened to an observed request (see [`FromNetwork::Observed`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Observation {
    /// The request was sent: once, and again for each redirect hop.
    Request {
        /// The URL.
        url: String,
        /// The method.
        method: String,
        /// The headers as sent (with cookies and the service's defaults
        /// for HTTP; as given otherwise).
        headers: Headers,
        /// The request body (at most [`MAX_OBSERVED_REQUEST_BODY`] of it).
        body: Option<Vec<u8>>,
        /// The destination.
        destination: Destination,
    },
    /// The response head (headers before CORS filtering).
    Response {
        /// The head.
        head: Box<ResponseHead>,
        /// The server's address (`ip:port`).
        remote: Option<String>,
        /// Served from the HTTP cache.
        from_cache: bool,
    },
    /// Body bytes: `len` decoded bytes, with the data while the response
    /// is within [`MAX_OBSERVED_BODY`].
    Body {
        /// Decoded bytes.
        len: u64,
        /// The bytes.
        data: Option<Vec<u8>>,
    },
    /// The response completed.
    Done,
    /// The request failed.
    Failed {
        /// Why.
        error: NetError,
    },
    /// A WebSocket frame was sent or received (a WebSocket is reported as
    /// a request to its `ws:`/`wss:` URL, the `101` response, its frames,
    /// and `Done` or `Failed` when it closes).
    WebSocketFrame {
        /// Sent by the client.
        sent: bool,
        /// The RFC 6455 opcode.
        opcode: u8,
        /// The payload (at most [`MAX_OBSERVED_REQUEST_BODY`] of it).
        data: Vec<u8>,
    },
}

/// Bytes moved by one connection (see [`TrafficReport`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionTraffic {
    /// The connection ([`ConnectionId`]`(0)` is the control connection).
    pub connection: ConnectionId,
    /// Response body bytes delivered (after content decoding).
    pub received: u64,
    /// Request body bytes sent.
    pub sent: u64,
}

/// The answer to [`ToNetwork::GetTraffic`]: totals since the service
/// started (closed connections included) and the open connections.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrafficReport {
    /// Response body bytes delivered on every connection.
    pub received: u64,
    /// Request body bytes sent on every connection.
    pub sent: u64,
    /// Open connections.
    pub connections: Vec<ConnectionTraffic>,
}

/// Most connections a [`TrafficReport`] may list.
pub const MAX_TRAFFIC_CONNECTIONS: usize = 100_000;

/// Longest cookie string a script may write (name, value and attributes;
/// RFC 6265bis limits name + value to 4096 bytes and each attribute value
/// to 1024).
pub const MAX_SCRIPT_COOKIE: usize = 8192;

/// Identifies a [`FromNetwork::HttpCacheLookup`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CacheLookupId(pub u64);

/// Identifies a [`FromNetwork::SchemeRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SchemeRequestId(pub u64);

/// A request for a URL with an embedder-defined scheme (see
/// [`NetConfig::scheme_handlers`](crate::NetConfig::scheme_handlers)).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemeRequest {
    /// The absolute URL (its scheme is the custom scheme).
    pub url: String,
    /// The method.
    pub method: String,
    /// Request headers.
    pub headers: Headers,
    /// The request body, if any.
    pub body: Option<Vec<u8>>,
    /// What the response will be used for.
    pub destination: Destination,
}

/// The response of an embedder's scheme handler.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemeResponse {
    /// HTTP-style status (200 for success).
    pub status: u16,
    /// Response headers (at least `content-type`).
    pub headers: Headers,
    /// The body (at most [`MAX_SCHEME_BODY`] bytes).
    pub body: Vec<u8>,
}

/// Largest body a scheme handler may return (it travels in one message).
pub const MAX_SCHEME_BODY: usize = 48 * 1024 * 1024;

/// Whether `scheme` (lower case) may be served by an embedder's scheme
/// handler: a syntactically valid scheme that the platform does not define
/// itself.
pub fn is_custom_scheme(scheme: &str) -> bool {
    const RESERVED: &[&str] = &[
        "http",
        "https",
        "data",
        "file",
        "about",
        "blob",
        "javascript",
        "ws",
        "wss",
        "ftp",
        "filesystem",
        "view-source",
        "rustomium",
    ];
    let mut chars = scheme.chars();
    scheme.len() <= 32
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "+-.".contains(c))
        && !RESERVED.contains(&scheme)
}

/// Messages from the network service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FromNetwork {
    /// The response head (after redirects).
    Head {
        /// Request id.
        id: RequestId,
        /// Status, headers and URL list.
        head: Box<ResponseHead>,
    },
    /// A chunk of the decoded body (at most [`MAX_CHUNK`] bytes).
    Body {
        /// Request id.
        id: RequestId,
        /// Body bytes.
        chunk: Vec<u8>,
    },
    /// A redirect violates the policies ([`FetchRequest::csp`]) with these
    /// indices. The request goes on or fails, as they say.
    CspViolation {
        /// Request id.
        id: RequestId,
        /// The policies.
        policies: Vec<u32>,
        /// They are those of [`FetchRequest::form_csp`].
        form: bool,
    },
    /// When the steps of the fetch happened, right before its end
    /// ([`FromNetwork::Done`] or [`FromNetwork::Failed`]).
    Timing {
        /// Request id.
        id: RequestId,
        /// The steps.
        timing: Box<LoadTiming>,
    },
    /// The body is complete.
    Done {
        /// Request id.
        id: RequestId,
    },
    /// The fetch failed (a network error); no more events follow.
    Failed {
        /// Request id.
        id: RequestId,
        /// Why.
        error: NetError,
    },
    /// A renderer connection ended (sent on the control connection). With
    /// a violation the renderer broke its site lock: the browser must
    /// terminate it.
    ConnectionClosed {
        /// The connection.
        connection: ConnectionId,
        /// Why the service closed it, if it did.
        violation: Option<String>,
    },
    /// A fetch needs a URL with a custom scheme (sent on the control
    /// connection when [`NetConfig::scheme_handlers`](crate::NetConfig::scheme_handlers)
    /// is on): the client answers with [`ToNetwork::SchemeResponse`].
    SchemeRequest {
        /// Id echoed in the answer.
        id: SchemeRequestId,
        /// The request.
        request: Box<SchemeRequest>,
    },
    /// The persistent cookies after a change (control connection, only
    /// after [`ToNetwork::LoadCookies`]): the browser stores them.
    Cookies(Vec<crate::cookies::PersistentCookie>),
    /// Asks the browser's HTTP cache store for `key` (control connection,
    /// persistent cache only); answered with [`ToNetwork::HttpCacheEntry`].
    HttpCacheLookup {
        /// Echoed in the answer.
        id: CacheLookupId,
        /// The cache key ([`crate::http_cache::cache_key`]).
        key: String,
    },
    /// Stores (or replaces) an entry in the browser's HTTP cache store.
    HttpCacheStore {
        /// The cache key.
        key: String,
        /// The response.
        entry: Box<CachedResponse>,
    },
    /// Removes an entry from the browser's HTTP cache store.
    HttpCacheRemove {
        /// The cache key.
        key: String,
    },
    /// A chunk of what the service recorded (a postcard-encoded
    /// `rustomium_base::trace::ProcessTrace`), answering
    /// [`ToNetwork::Trace`].
    Trace(Vec<u8>),
    /// The answer to [`ToNetwork::GetScriptCookies`].
    ScriptCookies {
        /// The id of the request.
        id: RequestId,
        /// The cookies, in `Cookie` header order.
        cookies: Vec<crate::cookies::ScriptCookie>,
    },
    /// The answer to [`ToNetwork::GetTraffic`] (control connection).
    Traffic(TrafficReport),
    /// A request of an observed connection progressed (control connection;
    /// see [`ToNetwork::Observe`]).
    Observed {
        /// The connection.
        connection: ConnectionId,
        /// The request (the connection's id for it).
        request: RequestId,
        /// What happened.
        event: Box<Observation>,
    },
    /// A WebSocket's opening handshake succeeded.
    WebSocketOpened {
        /// Socket id.
        id: RequestId,
        /// The subprotocol the server selected (empty: none).
        protocol: String,
        /// The extensions in use (empty: none).
        extensions: String,
    },
    /// A WebSocket message arrived (the consumer grants its length back
    /// with [`ToNetwork::Credit`] once it handled it).
    WebSocketMessage {
        /// Socket id.
        id: RequestId,
        /// The message.
        message: WebSocketMessage,
    },
    /// Bytes of queued messages were written to the network
    /// (`bufferedAmount`).
    WebSocketSent {
        /// Socket id.
        id: RequestId,
        /// Payload bytes.
        bytes: u64,
    },
    /// A WebSocket closed. Terminal.
    WebSocketClosed {
        /// Socket id.
        id: RequestId,
        /// The close code (1006: closed abnormally).
        code: u16,
        /// The close reason.
        reason: String,
        /// The closing handshake completed.
        clean: bool,
        /// Set when the connection failed (an `error` event fires before
        /// `close`): why.
        error: Option<String>,
    },
    /// An event of a peer connection (see [`crate::rtc_protocol`]).
    Rtc {
        /// The peer connection.
        id: crate::rtc_protocol::RtcId,
        /// What happened.
        event: Box<crate::rtc_protocol::RtcEvent>,
    },
}

impl FromNetwork {
    /// The request this event belongs to (`None` for connection events).
    pub fn id(&self) -> Option<RequestId> {
        match self {
            FromNetwork::Head { id, .. }
            | FromNetwork::Body { id, .. }
            | FromNetwork::Timing { id, .. }
            | FromNetwork::Done { id }
            | FromNetwork::Failed { id, .. } => Some(*id),
            FromNetwork::ConnectionClosed { .. }
            | FromNetwork::CspViolation { .. }
            | FromNetwork::SchemeRequest { .. }
            | FromNetwork::Cookies(_)
            | FromNetwork::ScriptCookies { .. }
            | FromNetwork::Traffic(_)
            | FromNetwork::Observed { .. }
            | FromNetwork::HttpCacheLookup { .. }
            | FromNetwork::HttpCacheStore { .. }
            | FromNetwork::HttpCacheRemove { .. }
            | FromNetwork::WebSocketOpened { .. }
            | FromNetwork::WebSocketMessage { .. }
            | FromNetwork::WebSocketSent { .. }
            | FromNetwork::WebSocketClosed { .. }
            | FromNetwork::Rtc { .. }
            | FromNetwork::Trace(_) => None,
        }
    }
}

/// <https://fetch.spec.whatwg.org/#forbidden-request-header>
pub fn is_forbidden_request_header(name: &str, value: &[u8]) -> bool {
    let name = name.to_ascii_lowercase();
    const FORBIDDEN: &[&str] = &[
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
    if FORBIDDEN.contains(&name.as_str()) || name.starts_with("proxy-") || name.starts_with("sec-")
    {
        return true;
    }
    if matches!(
        name.as_str(),
        "x-http-method" | "x-http-method-override" | "x-method-override"
    ) {
        let value = String::from_utf8_lossy(value);
        return value
            .split(',')
            .any(|m| is_forbidden_method(m.trim_matches([' ', '\t'])));
    }
    false
}

/// <https://fetch.spec.whatwg.org/#forbidden-method>
pub fn is_forbidden_method(method: &str) -> bool {
    ["CONNECT", "TRACE", "TRACK"]
        .iter()
        .any(|m| m.eq_ignore_ascii_case(method))
}

fn check(ok: bool, reason: &str) -> Result<(), ValidationError> {
    if ok {
        Ok(())
    } else {
        Err(ValidationError::new(reason))
    }
}

fn validate_url(url: &str, what: &str) -> Result<rustomium_url::Url, ValidationError> {
    check(url.len() <= MAX_URL_LENGTH, "URL too long")?;
    rustomium_url::Url::parse(url).map_err(|_| ValidationError::new(format!("invalid {what}")))
}

impl Validate for FetchRequest {
    fn validate(&self) -> Result<(), ValidationError> {
        let url = validate_url(&self.url, "URL")?;
        match url.scheme() {
            "http" | "https" | "data" | "about" => {}
            // Renderers have no file system access (SEC-003): only navigations,
            // which the browser process decides, may load file: URLs.
            "file" => check(
                self.destination == Destination::Document,
                "file: URLs are only allowed for navigations",
            )?,
            // Embedder-defined schemes (the service fails them unless
            // scheme handlers are on).
            s if is_custom_scheme(s) => {}
            _ => return Err(ValidationError::new("unsupported scheme")),
        }
        check(
            !self.method.is_empty()
                && self.method.len() <= 32
                && is_valid_header_name(&self.method)
                && !is_forbidden_method(&self.method),
            "invalid or forbidden method",
        )?;
        check(self.headers.len() <= MAX_HEADERS, "too many headers")?;
        check(
            self.headers.byte_size() <= MAX_HEADER_BYTES,
            "headers too large",
        )?;
        for (name, value) in self.headers.iter() {
            check(is_valid_header_name(name), "invalid header name")?;
            check(is_valid_header_value(value), "invalid header value")?;
            check(
                !is_forbidden_request_header(name, value),
                "forbidden request header",
            )?;
        }
        if let Some(body) = &self.body {
            check(body.len() <= MAX_REQUEST_BODY, "request body too large")?;
            check(
                !self.method.eq_ignore_ascii_case("GET")
                    && !self.method.eq_ignore_ascii_case("HEAD"),
                "GET/HEAD requests cannot have a body",
            )?;
        }
        check(
            self.mode != RequestMode::Navigate || self.destination == Destination::Document,
            "only documents can be navigated to",
        )?;
        if matches!(self.mode, RequestMode::Cors | RequestMode::SameOrigin) {
            check(
                self.origin.is_some(),
                "CORS and same-origin requests need an origin",
            )?;
        }
        if self.mode == RequestMode::NoCors && self.origin.is_some() && url.scheme() != "data" {
            check(
                crate::cors::is_cors_safelisted_method(&self.method),
                "no-cors requests can only use GET, HEAD or POST",
            )?;
        }
        if let Some(origin) = &self.origin {
            check(origin.len() <= 4096, "origin too long")?;
            check(
                origin == "null" || validate_url(origin, "origin").is_ok(),
                "invalid origin",
            )?;
        }
        if let Some(referrer) = &self.referrer {
            let r = validate_url(referrer, "referrer")?;
            check(matches!(r.scheme(), "http" | "https"), "invalid referrer")?;
        }
        if let Some(t) = self.timeout_ms {
            check(t > 0 && t <= MAX_TIMEOUT_MS, "invalid timeout")?;
        }
        if let Some(c) = self.credit {
            check(c <= MAX_CREDIT, "credit too large")?;
        }
        check(self.signed_by.len() <= MAX_KEYS, "too many public keys")?;
        self.initiator.validate()?;
        // https://fetch.spec.whatwg.org/#dom-request (step 30).
        check(
            self.cache != CacheMode::OnlyIfCached || self.mode == RequestMode::SameOrigin,
            "only-if-cached requires the same-origin mode",
        )?;
        Ok(())
    }
}

impl Validate for ToNetwork {
    fn validate(&self) -> Result<(), ValidationError> {
        match self {
            ToNetwork::Configure(config) => config.validate(),
            ToNetwork::Fetch { request, .. } => request.validate(),
            ToNetwork::Connect {
                lock, top_level, ..
            } => lock
                .validate()
                .and_then(|()| top_level.as_ref().map_or(Ok(()), SiteLock::validate)),
            ToNetwork::Credit { bytes, .. } => check(*bytes <= MAX_CREDIT, "credit too large"),
            ToNetwork::Cancel { .. }
            | ToNetwork::Trace(_)
            | ToNetwork::Shutdown
            | ToNetwork::ClearCookies { .. }
            | ToNetwork::FlushCookies
            | ToNetwork::EnableHttpCache { .. }
            | ToNetwork::ClearHttpCache { .. }
            | ToNetwork::ClearHttpAuth
            | ToNetwork::GetTraffic => Ok(()),
            ToNetwork::Observe(list) => {
                check(list.len() <= 100_000, "too many observed connections")?;
                check(
                    list.iter().all(|o| {
                        o.extra_headers.len() <= MAX_HEADERS
                            && o.extra_headers
                                .iter()
                                .all(|(n, v)| is_valid_header_name(n) && is_valid_header_value(v))
                    }),
                    "bad extra headers",
                )
            }
            ToNetwork::SetMediaAccess { origins } => check(
                origins.len() <= 10_000 && origins.iter().all(|o| o.len() <= 2048),
                "bad media access list",
            ),
            ToNetwork::SetHttpAuth {
                origin,
                realm,
                username,
                password,
            } => check(
                origin.len() <= 2048
                    && realm.len() <= 4096
                    && username.len() <= 4096
                    && password.len() <= 4096
                    && (origin.starts_with("http://") || origin.starts_with("https://")),
                "bad HTTP credentials",
            ),
            ToNetwork::HttpCacheEntry { entry, .. } => check(
                entry.as_ref().is_none_or(|e| e.is_sane()),
                "bad cache entry",
            ),
            ToNetwork::LoadCookies(list) => check(list.len() <= 100_000, "too many cookies"),
            ToNetwork::Rtc { command, .. } => command.validate().map_err(ValidationError::new),
            ToNetwork::WebSocketOpen { request, .. } => request.validate(),
            ToNetwork::WebSocketSend { message, .. } => check(
                message.len() <= crate::websocket::MAX_MESSAGE,
                "WebSocket message too large",
            ),
            ToNetwork::WebSocketClose { code, reason, .. } => {
                check(
                    code.is_none_or(crate::websocket::is_valid_script_close_code),
                    "invalid WebSocket close code",
                )?;
                check(
                    reason.len() <= crate::websocket::MAX_CLOSE_REASON
                        && (code.is_some() || reason.is_empty()),
                    "invalid WebSocket close reason",
                )
            }
            ToNetwork::GetScriptCookies { url, .. } => validate_script_cookie_url(url),
            ToNetwork::SetScriptCookie { url, cookie } => {
                validate_script_cookie_url(url)?;
                check(cookie.len() <= MAX_SCRIPT_COOKIE, "cookie too long")
            }
            ToNetwork::SchemeResponse { response, .. } => match response {
                None => Ok(()),
                Some(r) => {
                    check(
                        (100..=999).contains(&r.status),
                        "bad scheme response status",
                    )?;
                    check(r.headers.len() <= MAX_HEADERS, "too many headers")?;
                    check(r.body.len() <= MAX_SCHEME_BODY, "scheme response too large")
                }
            },
        }
    }
}

impl Validate for WebSocketRequest {
    fn validate(&self) -> Result<(), ValidationError> {
        check(self.url.len() <= MAX_URL_LENGTH, "URL too long")?;
        crate::websocket::http_url_for(&self.url).map_err(ValidationError::new)?;
        check(
            self.protocols.len() <= crate::websocket::MAX_PROTOCOLS
                && self
                    .protocols
                    .iter()
                    .all(|p| crate::websocket::is_valid_protocol(p)),
            "invalid WebSocket subprotocols",
        )?;
        let mut seen = std::collections::HashSet::new();
        check(
            self.protocols.iter().all(|p| seen.insert(p.as_str())),
            "duplicate WebSocket subprotocols",
        )?;
        if let Some(origin) = &self.origin {
            check(origin.len() <= 4096, "origin too long")?;
            check(
                origin == "null" || validate_url(origin, "origin").is_ok(),
                "invalid origin",
            )?;
        }
        Ok(())
    }
}

fn validate_script_cookie_url(url: &str) -> Result<(), ValidationError> {
    let u = validate_url(url, "URL")?;
    check(
        matches!(u.scheme(), "http" | "https"),
        "cookies are only for http(s) documents",
    )
}

/// The network service is sandboxed too, so the browser validates its replies.
impl Validate for FromNetwork {
    fn validate(&self) -> Result<(), ValidationError> {
        match self {
            FromNetwork::Head { head, .. } => {
                check(
                    !head.url_list.is_empty() && head.url_list.len() <= 21,
                    "bad URL list",
                )?;
                check(
                    head.url_list.iter().all(|u| u.len() <= MAX_URL_LENGTH),
                    "URL too long",
                )?;
                check(
                    (100..=999).contains(&head.status) || head.status == 0,
                    "bad status",
                )?;
                check(head.headers.len() <= 4096, "too many headers")?;
                Ok(())
            }
            FromNetwork::Body { chunk, .. } => check(chunk.len() <= MAX_CHUNK, "chunk too large"),
            FromNetwork::ConnectionClosed { violation, .. } => check(
                violation.as_ref().is_none_or(|v| v.len() <= 4096),
                "violation report too long",
            ),
            FromNetwork::Done { .. } | FromNetwork::Failed { .. } => Ok(()),
            FromNetwork::Timing { timing, .. } => {
                check(timing.url.len() <= MAX_URL_LENGTH, "URL too long")
            }
            FromNetwork::CspViolation { policies, .. } => {
                check(policies.len() <= 4096, "too many violations")
            }
            // Decoded and checked by the client (`ProcessTrace::check`).
            FromNetwork::Trace(_) => Ok(()),
            FromNetwork::SchemeRequest { request, .. } => {
                let url = validate_url(&request.url, "URL")?;
                check(is_custom_scheme(url.scheme()), "not a custom scheme")?;
                check(request.headers.len() <= MAX_HEADERS, "too many headers")
            }
            FromNetwork::Cookies(list) => check(list.len() <= 100_000, "too many cookies"),
            FromNetwork::Traffic(report) => check(
                report.connections.len() <= MAX_TRAFFIC_CONNECTIONS,
                "too many connections",
            ),
            FromNetwork::HttpCacheLookup { key, .. } | FromNetwork::HttpCacheRemove { key } => {
                check(key.len() <= MAX_URL_LENGTH + 1024, "cache key too long")
            }
            FromNetwork::HttpCacheStore { key, entry } => {
                check(key.len() <= MAX_URL_LENGTH + 1024, "cache key too long")?;
                check(entry.is_sane(), "bad cache entry")
            }
            FromNetwork::ScriptCookies { cookies, .. } => {
                check(cookies.len() <= 10_000, "too many cookies")
            }
            FromNetwork::Observed { event, .. } => match event.as_ref() {
                Observation::Request {
                    url,
                    method,
                    headers,
                    body,
                    ..
                } => check(
                    url.len() <= MAX_URL_LENGTH
                        && method.len() <= 64
                        && headers.len() <= 4096
                        && body
                            .as_ref()
                            .is_none_or(|b| b.len() <= MAX_OBSERVED_REQUEST_BODY),
                    "bad observed request",
                ),
                Observation::Response { head, remote, .. } => check(
                    !head.url_list.is_empty()
                        && head.url_list.len() <= 21
                        && head.url_list.iter().all(|u| u.len() <= MAX_URL_LENGTH)
                        && head.headers.len() <= 4096
                        && remote.as_ref().is_none_or(|r| r.len() <= 64),
                    "bad observed response",
                ),
                Observation::Body { data, .. } => check(
                    data.as_ref().is_none_or(|d| d.len() <= MAX_CHUNK),
                    "observed chunk too large",
                ),
                Observation::WebSocketFrame { data, .. } => check(
                    data.len() <= MAX_OBSERVED_REQUEST_BODY,
                    "observed frame too large",
                ),
                Observation::Done | Observation::Failed { .. } => Ok(()),
            },
            FromNetwork::WebSocketOpened {
                protocol,
                extensions,
                ..
            } => check(
                protocol.len() <= 256 && extensions.len() <= 4096,
                "bad WebSocket handshake report",
            ),
            FromNetwork::WebSocketMessage { message, .. } => check(
                message.len() <= crate::websocket::MAX_MESSAGE,
                "WebSocket message too large",
            ),
            FromNetwork::Rtc { event, .. } => event.validate().map_err(ValidationError::new),
            FromNetwork::WebSocketSent { .. } => Ok(()),
            FromNetwork::WebSocketClosed { reason, error, .. } => check(
                reason.len() <= crate::websocket::MAX_CLOSE_REASON
                    && error.as_ref().is_none_or(|e| e.len() <= 4096),
                "bad WebSocket close report",
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid(r: FetchRequest) -> bool {
        ToNetwork::Fetch {
            id: RequestId(1),
            request: Box::new(r),
        }
        .validate()
        .is_ok()
    }

    #[test]
    fn validation() {
        assert!(valid(FetchRequest::get("https://example.com/")));
        assert!(valid(FetchRequest::get("data:,x")));
        assert!(!valid(FetchRequest::get("not a url")));
        assert!(!valid(FetchRequest::get("ftp://example.com/")));
        assert!(!valid(FetchRequest::get("file:///etc/passwd")));
        assert!(valid(FetchRequest::navigate("file:///C:/x.html")));
        assert!(!valid(FetchRequest::get("https://a/").with_method("TRACE")));
        assert!(!valid(
            FetchRequest::get("https://a/").with_method("BAD METHOD")
        ));
        assert!(!valid(
            FetchRequest::get("https://a/").with_header("Cookie", "a=b")
        ));
        assert!(!valid(
            FetchRequest::get("https://a/").with_header("Sec-Fetch-Mode", "x")
        ));
        assert!(!valid(
            FetchRequest::get("https://a/").with_header("X-HTTP-Method-Override", "TRACE")
        ));
        assert!(valid(
            FetchRequest::get("https://a/").with_header("X-Custom", "ok")
        ));
        assert!(!valid(
            FetchRequest::get("https://a/").with_body(b"x".to_vec())
        ));
        assert!(valid(
            FetchRequest::get("https://a/")
                .with_method("POST")
                .with_body(b"x".to_vec())
        ));
        assert!(!valid(FetchRequest::get("https://a/").with_timeout_ms(0)));
        let mut r = FetchRequest::get("https://a/");
        r.headers.append("x", b"a\r\nInjected: 1".to_vec());
        assert!(!valid(r));
        let long = format!("https://a/{}", "x".repeat(MAX_URL_LENGTH));
        assert!(!valid(FetchRequest::get(long)));
    }

    #[test]
    fn messages_round_trip_through_the_wire_format() {
        let msg = ToNetwork::Fetch {
            id: RequestId(7),
            request: Box::new(FetchRequest::get("https://a/").with_header("X", "1")),
        };
        let bytes = rustomium_ipc::wire::encode(&msg).unwrap();
        assert_eq!(
            rustomium_ipc::wire::decode::<ToNetwork>(&bytes).unwrap(),
            msg
        );
    }
}
