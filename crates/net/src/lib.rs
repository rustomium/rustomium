//! Network service: HTTP/1.1, HTTP/2, TLS, fetch, `data:` and `file:` URLs, cookies.
//!
//! The service runs behind the IPC layer as its own process kind
//! ([`ProcessKind::Network`](rustomium_ipc::ProcessKind::Network)); see
//! [`protocol`] for the messages and [`NetClient`] for the browser-side API.
//!
//! - HTTP/1.1 and HTTP/2 (ALPN) with hyper over rustls (TLS 1.2/1.3, ring
//!   provider) and the OS trust store via `rustls-platform-verifier` (NET-001/002),
//!   behind the default `http` feature.
//! - Fetch: redirects (max 20, method rewriting), default headers
//!   (`User-Agent`, `Accept`, `Accept-Language`, `Accept-Encoding`),
//!   gzip/deflate/br/zstd decoding (NET-008), streaming bodies, timeouts,
//!   cancellation, size limits.
//! - `data:` URLs per the Fetch data: URL processor, `file:` URLs, `about:blank`.
//! - An in-memory RFC 6265bis cookie jar with `SameSite` enforcement;
//!   third-party cookies are blocked for renderer connections (NET-004).
//! - WebSockets ([`websocket`]): RFC 6455 connections for renderers, with
//!   the same site lock, cookie and mixed-content rules as fetches.
//! - Site locks ([`site_lock`]): each renderer gets its own connection bound
//!   to the site it was launched for; the service derives request origins
//!   from the lock instead of trusting the renderer (SEC-001/004).
//!
//! ```no_run
//! use rustomium_net::{FetchRequest, NetClient, NetConfig};
//!
//! let client = NetClient::launch_in_process(NetConfig::default()).unwrap();
//! let response = client.fetch(FetchRequest::navigate("https://example.com/")).unwrap();
//! println!("{} {} ({} bytes)", response.status, response.url, response.body.len());
//! ```

#![forbid(unsafe_code)]
// Without HTTP, the cookie jar, CORS helpers and the HTTP client slot are unused.
#![cfg_attr(not(feature = "http"), allow(dead_code))]

pub mod auth;
mod cache_service;
mod client;
pub mod config;
mod cookie_sync;
pub mod cookies;
pub mod cors;
pub mod data_url;
#[cfg(feature = "http")]
mod decode;
pub mod error;
mod fetch;
pub mod file;
mod flow;
pub mod headers;
#[cfg(feature = "http")]
mod http;
#[cfg(not(feature = "http"))]
#[path = "http_stub.rs"]
mod http;
pub mod http_cache;
#[cfg(feature = "http")]
mod loopback;
pub mod metadata;
pub mod mime;
#[cfg(feature = "http")]
mod orb;
pub mod protocol;
#[cfg(feature = "webrtc")]
mod rtc;
#[cfg(feature = "webrtc")]
#[doc(hidden)]
pub use rtc::test_support as rtc_test_support;
pub mod rtc_protocol;
mod scheme;
mod service;
pub mod site_lock;
#[cfg(feature = "http")]
mod timing;
pub mod websocket;

pub use client::{
    ConnectionWatcher, CookieSink, FetchControl, FetchEvent, FetchHandle, FetchSink, FetchStream,
    HttpCacheStore, NetClient, ObserverSink, Response, RtcHandle, RtcSink, SCRIPT_COOKIE_TIMEOUT,
    SchemeHandler, WebSocketEvent, WebSocketHandle, WebSocketSink, fetch,
};
pub use config::{NetConfig, default_user_agent};
pub use cookies::ScriptCookie;
pub use error::NetError;
pub use fetch::{IMAGE_ACCEPT, MAX_REDIRECTS};
pub use headers::Headers;
pub use http_cache::{CacheMode, CachedResponse};
pub use metadata::{Initiator, Purpose};
pub use mime::MimeType;
pub use protocol::{
    ConnectionId, ConnectionTraffic, CredentialsMode, Destination, FetchRequest, FromNetwork,
    Observation, ObservedConnection, RedirectMode, RequestId, RequestMode, ResponseHead,
    ResponseType, SchemeRequest, SchemeRequestId, SchemeResponse, ToNetwork, TrafficReport,
    WebSocketMessage, WebSocketRequest, is_custom_scheme,
};
pub use service::network_service_main;
pub use site_lock::{BoundLock, SiteLock};
