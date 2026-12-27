//! The Fetch algorithm, for the parts the network service owns.
//!
//! Spec: <https://fetch.spec.whatwg.org/#fetching>. Implemented: scheme
//! fetch for `about:blank`, `data:`, `file:` and HTTP(S)
//! (<https://fetch.spec.whatwg.org/#scheme-fetch>), HTTP-redirect fetch
//! (<https://fetch.spec.whatwg.org/#http-redirect-fetch>), default request
//! headers, cookies, content decoding, size limits and timeouts, and the
//! request modes with the CORS protocol (preflights, the preflight cache,
//! CORS checks on every hop, response filtering; see [`crate::cors`]), and
//! the HTTP cache with the request's cache mode (NET-003, see
//! [`crate::http_cache`]). CSP, mixed content and the other policy checks
//! (NET-007) come later; they live partly in the renderer-facing layer.

use std::sync::Mutex;
#[cfg(feature = "http")]
use std::sync::PoisonError;
#[cfg(feature = "http")]
use std::time::{Duration, SystemTime};

#[cfg(feature = "http")]
use bytes::Bytes;
#[cfg(feature = "http")]
use http_body_util::{BodyExt, Full};
use rustomium_base::load_timing::LoadTiming;
#[cfg(feature = "http")]
use rustomium_base::load_timing::{CacheState, unix_us};
#[cfg(feature = "http")]
use rustomium_integrity::signature;
use rustomium_url::Url;

use crate::config::NetConfig;
use crate::cookies::CookieJar;
#[cfg(feature = "http")]
use crate::cookies::CookieSource;
use crate::cors::{self, PreflightCache, Tainting};
#[cfg(feature = "http")]
use crate::decode::{ACCEPT_ENCODING, ContentDecoder};
use crate::error::NetError;
use crate::headers::Headers;
use crate::http::HttpClient;
#[cfg(feature = "http")]
use crate::http::{classify, request_uri};
#[cfg(feature = "http")]
use crate::http_cache::{self, CacheMode};
#[cfg(feature = "http")]
use crate::metadata;
#[cfg(feature = "http")]
use crate::orb;
#[cfg(feature = "http")]
use crate::protocol::{CredentialsMode, RedirectMode};
use crate::protocol::{
    Destination, FetchRequest, MAX_CHUNK, RequestMode, ResponseHead, ResponseType,
};
use crate::site_lock::BoundLock;
#[cfg(feature = "http")]
use crate::timing::Timer;
use crate::{data_url, file};

/// Maximum number of redirects. <https://fetch.spec.whatwg.org/#http-redirect-fetch> step 9.
pub const MAX_REDIRECTS: usize = 20;

/// The default `Accept` header of image requests.
///
/// It lists only formats the renderer decodes
/// (`rustomium_renderer::image_decode::is_supported_mime_type`): servers and
/// CDNs negotiate the format from it (`Vary: Accept`), so a type listed here
/// that cannot be decoded turns every such image into an empty box.
pub const IMAGE_ACCEPT: &str =
    "image/webp,image/apng,image/png,image/svg+xml,image/*;q=0.8,*/*;q=0.5";

/// Shared state of one network service instance.
pub(crate) struct FetchContext {
    pub(crate) config: NetConfig,
    /// `Err` if TLS could not be set up; only non-HTTP schemes work then.
    pub(crate) client: Result<HttpClient, NetError>,
    /// The HTTP/1.1-only client for WebSocket handshakes.
    pub(crate) ws_client: Result<HttpClient, NetError>,
    pub(crate) cookies: Mutex<CookieJar>,
    pub(crate) preflight: Mutex<PreflightCache>,
    /// Requests for custom schemes waiting for the client's answer.
    pub(crate) schemes: crate::scheme::SchemeBridge,
    /// The HTTP cache (memory tier and broker to the browser's store).
    pub(crate) http_cache: crate::cache_service::CacheService,
    /// HTTP authentication credentials of the session (from the browser).
    pub(crate) auth: Mutex<crate::auth::AuthCache>,
}

impl std::fmt::Debug for FetchContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FetchContext")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// Output of a running fetch.
#[derive(Debug)]
pub(crate) enum Event {
    Head(ResponseHead),
    Body(Vec<u8>),
    /// An HTTP request (hop) was sent with these headers (for observers).
    Sent {
        url: String,
        method: String,
        headers: Headers,
    },
    /// The server's address of the last response (for observers).
    Remote(String),
    /// The final response's real headers and whether it came from the
    /// HTTP cache, before CORS filtering (for observers).
    Raw {
        headers: Headers,
        from_cache: bool,
    },
    /// A redirect violates these of the requester's policies (`form`: of
    /// [`FetchRequest::form_csp`]).
    CspViolation {
        policies: Vec<u32>,
        form: bool,
    },
    /// When its steps happened (HTTP only), before the end.
    Timing(Box<LoadTiming>),
}

/// Receives fetch events; returns `false` if the consumer is gone.
pub(crate) type Emit<'a> = dyn FnMut(Event) -> bool + Send + 'a;

pub(crate) fn emit_body(emit: &mut Emit<'_>, data: Vec<u8>) -> Result<(), NetError> {
    if data.len() <= MAX_CHUNK {
        if !data.is_empty() && !emit(Event::Body(data)) {
            return Err(NetError::Cancelled);
        }
        return Ok(());
    }
    for chunk in data.chunks(MAX_CHUNK) {
        if !emit(Event::Body(chunk.to_vec())) {
            return Err(NetError::Cancelled);
        }
    }
    Ok(())
}

/// Emits a complete, non-HTTP response (status 200).
pub(crate) fn emit_basic(
    emit: &mut Emit<'_>,
    url: &Url,
    content_type: &str,
    body: Vec<u8>,
) -> Result<(), NetError> {
    let mut headers = Headers::new();
    headers.append("content-type", content_type.as_bytes());
    let head = ResponseHead {
        url_list: vec![url.href()],
        status: 200,
        status_text: "OK".into(),
        headers,
        http_version: String::new(),
        response_type: ResponseType::Basic,
        timing: Box::default(),
    };
    if !emit(Event::Head(head)) {
        return Err(NetError::Cancelled);
    }
    emit_body(emit, body)
}

/// Runs `request` to completion, reporting the response through `emit`.
/// The request must already have passed validation (and, for a renderer
/// connection, [`SiteLock::apply`] with `lock`).
pub(crate) async fn fetch(
    ctx: &FetchContext,
    request: FetchRequest,
    lock: Option<&BoundLock>,
    emit: &mut Emit<'_>,
) -> Result<(), NetError> {
    let url = Url::parse(&request.url).map_err(|_| NetError::InvalidUrl(request.url.clone()))?;
    // Playback statistics pings carry the page player's state in full.
    let limit = if request.url.contains("/stats/qoe") {
        4000
    } else {
        160
    };
    let log = net_log().then(|| request.url.chars().take(limit).collect::<String>());
    if let Some(u) = &log {
        eprintln!(
            "rustomium: net: {} {u} ({:?})",
            request.method, request.mode
        );
    }
    let start = std::time::Instant::now();
    let result = fetch_url(ctx, request, url, lock, emit).await;
    if let Some(u) = &log {
        let ms = start.elapsed().as_millis();
        match &result {
            Err(e) => eprintln!("rustomium: net: failed {u} after {ms} ms: {e}"),
            Ok(()) => eprintln!("rustomium: net: done {u} in {ms} ms"),
        }
    }
    result
}

/// Whether `RUSTOMIUM_NET_LOG` asks for a log of fetches (standard error).
pub(crate) fn net_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RUSTOMIUM_NET_LOG").is_some_and(|v| !v.is_empty()))
}

async fn fetch_url(
    ctx: &FetchContext,
    request: FetchRequest,
    url: Url,
    lock: Option<&BoundLock>,
    emit: &mut Emit<'_>,
) -> Result<(), NetError> {
    // https://fetch.spec.whatwg.org/#main-fetch step 12: data: URLs are
    // basic; other cross-origin non-HTTP URLs are network errors for CORS
    // and same-origin requests.
    if matches!(request.mode, RequestMode::Cors | RequestMode::SameOrigin)
        && !matches!(url.scheme(), "http" | "https" | "data")
        && cors::tainting(&request, &url, false) != Tainting::Basic
    {
        return Err(NetError::Cors(format!(
            "the {} scheme cannot be fetched cross-origin",
            url.scheme()
        )));
    }
    match url.scheme() {
        // https://fetch.spec.whatwg.org/#scheme-fetch
        "about" if url.pathname() == "blank" => {
            emit_basic(emit, &url, "text/html;charset=utf-8", Vec::new())
        }
        "data" => {
            let data = data_url::process(&url).ok_or(NetError::DataUrl)?;
            emit_basic(emit, &url, &data.mime_type.to_string(), data.body)
        }
        "file" if ctx.config.allow_file_urls && request.destination == Destination::Document => {
            file::fetch(&url, ctx.config.max_body_size, emit).await
        }
        "http" | "https" => http_fetch(ctx, request, url, lock, emit).await,
        s if ctx.config.scheme_handlers && crate::protocol::is_custom_scheme(s) => {
            crate::scheme::fetch(ctx, request, &url, emit).await
        }
        other => Err(NetError::UnsupportedScheme(other.to_owned())),
    }
}

/// HTTP(S) is not part of this build.
#[cfg(not(feature = "http"))]
async fn http_fetch(
    _ctx: &FetchContext,
    _request: FetchRequest,
    url: Url,
    _lock: Option<&BoundLock>,
    _emit: &mut Emit<'_>,
) -> Result<(), NetError> {
    Err(NetError::UnsupportedScheme(format!(
        "{} (built without the `http` feature)",
        url.scheme()
    )))
}

#[cfg(feature = "http")]
/// Whether cookies are sent/stored for `url`.
/// <https://fetch.spec.whatwg.org/#concept-request-credentials-mode>
///
/// On a renderer connection only first-party URLs (the locked site) get
/// cookies: third-party cookies are blocked (NET-004).
fn credentials_apply(request: &FetchRequest, url: &Url, lock: Option<&BoundLock>) -> bool {
    cookie_context(request, url, lock).is_some_and(|c| !c.third_party)
}

#[cfg(feature = "http")]
/// The cookie context of `request` to `url` when its credentials mode lets
/// cookies apply (`None`: no cookies). A third-party frame renderer's
/// requests get only partitioned (CHIPS) cookies (see
/// [`BoundLock::cookie_context`]).
fn cookie_context(
    request: &FetchRequest,
    url: &Url,
    lock: Option<&BoundLock>,
) -> Option<crate::cookies::CookieContext> {
    let mut ctx = match lock {
        Some(l) => l.cookie_context(url)?,
        None => crate::cookies::CookieContext::default(),
    };
    if request.mode == RequestMode::Navigate {
        let frame = request.purpose == Some(crate::metadata::Purpose::Iframe);
        ctx.distance = request.initiator.distance(url, &request.method, frame);
    }
    let applies = match request.credentials {
        CredentialsMode::Omit => false,
        CredentialsMode::Include => true,
        CredentialsMode::SameOrigin => request
            .origin
            .as_deref()
            .is_none_or(|o| url.origin().ascii_serialization() == o),
    };
    applies.then_some(ctx)
}

#[cfg(feature = "http")]
/// The default `Accept` header. <https://fetch.spec.whatwg.org/#fetching> step 12.
fn default_accept(destination: Destination) -> &'static str {
    match destination {
        Destination::Document => "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        Destination::Image => IMAGE_ACCEPT,
        Destination::Style => "text/css,*/*;q=0.1",
        Destination::Json => "application/json,*/*;q=0.5",
        // Media: what Chromium sends (Firefox lists audio/video types).
        Destination::Script
        | Destination::Font
        | Destination::Audio
        | Destination::Video
        | Destination::Track
        | Destination::Text
        | Destination::Other => "*/*",
    }
}

#[cfg(feature = "http")]
fn build_request(
    ctx: &FetchContext,
    request: &FetchRequest,
    urls: &[Url],
    cors_origin: Option<&str>,
    lock: Option<&BoundLock>,
    authorization: Option<&str>,
    fetch_metadata: &[(&str, &str)],
) -> Result<http::Request<Full<Bytes>>, NetError> {
    let url = urls.last().ok_or(NetError::Cancelled)?;
    let invalid = |e: &dyn std::fmt::Display| NetError::InvalidRequest(e.to_string());
    let method = http::Method::from_bytes(request.method.as_bytes()).map_err(|e| invalid(&e))?;
    let mut builder = http::Request::builder()
        .method(method)
        .uri(request_uri(url)?);
    let mut headers = request.headers.clone();
    let mut set_default = |name: &str, value: &str| {
        if !headers.contains(name) {
            headers.append(name, value.as_bytes());
        }
    };
    // The low-entropy User-Agent Client Hints, on potentially trustworthy
    // URLs only, as Chrome sends them (before `User-Agent`).
    if crate::cookies::is_secure_scheme(url)
        && let Some(brands) = rustomium_base::client_hints::brands(&ctx.config.user_agent, false)
    {
        set_default(
            "sec-ch-ua",
            &rustomium_base::client_hints::header_value(&brands),
        );
        set_default("sec-ch-ua-mobile", "?0");
        set_default(
            "sec-ch-ua-platform",
            &format!("\"{}\"", rustomium_base::client_hints::platform()),
        );
    }
    set_default("user-agent", &ctx.config.user_agent);
    set_default("accept", default_accept(request.destination));
    set_default("accept-language", &ctx.config.accept_language);
    // https://fetch.spec.whatwg.org/#http-network-or-cache-fetch: requests
    // that bypass the cache ask intermediaries not to answer from theirs
    // (not author headers: no CORS preflight for them).
    let preflight = cors_origin.is_some() && request.method == "OPTIONS";
    if matches!(request.cache, CacheMode::NoStore | CacheMode::Reload) && !preflight {
        set_default("pragma", "no-cache");
        set_default("cache-control", "no-cache");
    }
    if let Some(wanted) = signature::accept_signature(&request.signed_by) {
        set_default("accept-signature", &wanted);
    }
    for (name, value) in fetch_metadata {
        headers.set(name, value.as_bytes());
    }
    headers.set("accept-encoding", ACCEPT_ENCODING);
    // (A navigation's initiator knows better than the document it is in.)
    let referrer = if request.mode == RequestMode::Navigate && request.initiator.referrer.is_some()
    {
        request.initiator.referer(url)
    } else {
        request.referrer.clone()
    };
    if let Some(referrer) = referrer.filter(|_| !request.initiator.nameless) {
        headers.set("referer", referrer.as_bytes());
    }
    // https://fetch.spec.whatwg.org/#append-a-request-origin-header
    let navigation_origin = (request.mode == RequestMode::Navigate)
        .then(|| request.initiator.origin_header(urls))
        .flatten();
    if let Some(origin) = cors_origin {
        headers.set("origin", origin.as_bytes());
    } else if let Some(origin) = navigation_origin.as_deref().or(request.origin.as_deref())
        && !matches!(request.method.as_str(), "GET" | "HEAD")
    {
        headers.set("origin", origin.as_bytes());
    }
    if let Some(cookie_ctx) = cookie_context(request, url, lock) {
        let cookie = ctx
            .cookies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cookie_header_in(url, CookieSource::Http, SystemTime::now(), &cookie_ctx);
        if let Some(cookie) = cookie {
            headers.set("cookie", cookie.as_bytes());
        }
    }
    // HTTP authentication (crate::auth), unless the page set its own.
    if let Some(a) = authorization
        && !headers.contains("authorization")
    {
        headers.set("authorization", a.as_bytes());
    }
    for (name, value) in headers.iter() {
        let name = http::HeaderName::from_bytes(name.as_bytes()).map_err(|e| invalid(&e))?;
        let value = http::HeaderValue::from_bytes(value).map_err(|e| invalid(&e))?;
        builder = builder.header(name, value);
    }
    let body = Full::new(Bytes::from(request.body.clone().unwrap_or_default()));
    builder.body(body).map_err(|e| invalid(&e))
}

#[cfg(feature = "http")]
fn version_string(v: http::Version) -> &'static str {
    match v {
        http::Version::HTTP_09 => "HTTP/0.9",
        http::Version::HTTP_10 => "HTTP/1.0",
        http::Version::HTTP_2 => "HTTP/2",
        http::Version::HTTP_3 => "HTTP/3",
        _ => "HTTP/1.1",
    }
}

#[cfg(feature = "http")]
/// Runs a CORS preflight for `request` at `url` unless the cache allows
/// it. <https://fetch.spec.whatwg.org/#cors-preflight-fetch>
async fn preflight(
    ctx: &FetchContext,
    client: &HttpClient,
    request: &FetchRequest,
    urls: &[Url],
    url: &Url,
    origin: &str,
    deadline: tokio::time::Instant,
) -> Result<(), NetError> {
    let credentials = cors::include_credentials(request);
    let names = cors::cors_unsafe_request_header_names(&request.headers);
    let now = std::time::Instant::now();
    let cached = ctx
        .preflight
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .allows(
            origin,
            &url.href(),
            credentials,
            &request.method,
            &names,
            now,
        );
    if cached {
        return Ok(());
    }
    let pre = cors::preflight_request(request, url, origin);
    let http_request = build_request(
        ctx,
        &pre,
        urls,
        Some(origin),
        None,
        None,
        &metadata::headers(request, urls),
    )?;
    let response = tokio::time::timeout_at(deadline, client.request(http_request))
        .await
        .map_err(|_| NetError::Timeout)?
        .map_err(|e| classify(&e))?;
    let mut headers = Headers::new();
    for (name, value) in response.headers() {
        headers.append(name.as_str(), value.as_bytes());
    }
    let status = response.status().as_u16();
    drop(response);
    let mut cache = ctx.preflight.lock().unwrap_or_else(PoisonError::into_inner);
    cors::check_preflight(
        status,
        &headers,
        request,
        &url.href(),
        origin,
        credentials,
        &mut cache,
        std::time::Instant::now(),
    )
    .map_err(NetError::Cors)
}

#[cfg(feature = "http")]
/// The value a request will carry for header `name` (the author's, or the
/// default the service adds), for `Vary` matching.
fn effective_request_header(
    ctx: &FetchContext,
    request: &FetchRequest,
    urls: &[Url],
    name: &str,
) -> Option<String> {
    if let Some(v) = request.headers.get_combined(name) {
        return Some(v);
    }
    match name {
        "user-agent" => Some(ctx.config.user_agent.clone()),
        "accept" => Some(default_accept(request.destination).to_owned()),
        "accept-language" => Some(ctx.config.accept_language.clone()),
        "accept-encoding" => Some(ACCEPT_ENCODING.to_owned()),
        "accept-signature" => signature::accept_signature(&request.signed_by),
        n if n.starts_with("sec-fetch-") => metadata::headers(request, urls)
            .into_iter()
            .find(|(k, _)| *k == n)
            .map(|(_, v)| v.to_owned()),
        _ => None,
    }
}

#[cfg(feature = "http")]
/// The cache mode after the request's own directives
/// (<https://fetch.spec.whatwg.org/#http-network-or-cache-fetch> step 8).
fn effective_cache_mode(request: &FetchRequest) -> CacheMode {
    let mut mode = request.cache;
    if request.method != "GET" || request.headers.contains("range") {
        // Only GET responses are reused; partial requests bypass the cache.
        return match mode {
            CacheMode::OnlyIfCached => CacheMode::OnlyIfCached,
            _ => CacheMode::NoStore,
        };
    }
    if mode == CacheMode::Default && http_cache::has_conditional_headers(&request.headers) {
        mode = CacheMode::NoStore;
    }
    let cc = http_cache::CacheControl::parse(&request.headers);
    if mode == CacheMode::Default {
        if cc.no_store {
            mode = CacheMode::NoStore;
        } else if cc.only_if_cached {
            mode = CacheMode::OnlyIfCached;
        } else if cc.no_cache
            || (!request.headers.contains("cache-control")
                && request
                    .headers
                    .get("pragma")
                    .is_some_and(|p| p.to_ascii_lowercase().contains("no-cache")))
        {
            mode = CacheMode::NoCache;
        }
    }
    mode
}

#[cfg(feature = "http")]
/// Where the body of the final response comes from.
enum BodySource {
    Network(hyper::body::Incoming),
    Cached(Vec<u8>),
}

#[cfg(feature = "http")]
/// The final response of an HTTP fetch, before filtering and delivery.
struct FinalResponse {
    url_list: Vec<Url>,
    status: u16,
    status_text: String,
    /// The real headers (CORS filtering happens on delivery).
    headers: Headers,
    http_version: String,
    taint: Tainting,
    body: BodySource,
}

#[cfg(feature = "http")]
/// How to store the response being delivered.
struct StorePlan {
    key: String,
    request_time_ms: i64,
    vary: Vec<(String, Option<String>)>,
}

#[cfg(feature = "http")]
/// HTTP(S) fetch, measured.
async fn http_fetch(
    ctx: &FetchContext,
    request: FetchRequest,
    url: Url,
    lock: Option<&BoundLock>,
    emit: &mut Emit<'_>,
) -> Result<(), NetError> {
    let mut timer = Timer::new(&request);
    let result = http_fetch_timed(ctx, request, url, lock, &mut timer, emit).await;
    timer.timing.response_end = unix_us();
    let timing = match result {
        Ok(()) => timer.shown(),
        Err(_) => timer.shown().failed(),
    };
    let _ = emit(Event::Timing(Box::new(timing)));
    result
}

#[cfg(feature = "http")]
/// HTTP(S) fetch with redirects and the HTTP cache.
async fn http_fetch_timed(
    ctx: &FetchContext,
    mut request: FetchRequest,
    url: Url,
    lock: Option<&BoundLock>,
    timer: &mut Timer,
    emit: &mut Emit<'_>,
) -> Result<(), NetError> {
    let client = ctx.client.as_ref().map_err(Clone::clone)?;
    let head_timeout =
        Duration::from_millis(request.timeout_ms.unwrap_or(ctx.config.request_timeout_ms));
    let deadline = tokio::time::Instant::now() + head_timeout;

    // The HTTP cache (https://fetch.spec.whatwg.org/#http-network-or-cache-fetch).
    let cache_key = ctx.http_cache.key_for(&request, &url, lock);
    let mode = effective_cache_mode(&request);
    let first_taint = cors::tainting(&request, &url, false);
    let cache_usable = cache_key.is_some()
        && mode != CacheMode::NoStore
        && !(first_taint == Tainting::Cors && cors::needs_preflight(&request))
        && !(request.mode == RequestMode::SameOrigin && first_taint != Tainting::Basic);
    let mut stored = None;
    if let Some(key) = cache_key.as_deref()
        && cache_usable
        && mode != CacheMode::Reload
    {
        stored = ctx.http_cache.lookup(key).await.filter(|e| {
            e.url == url.without_fragment().href()
                && http_cache::vary_matches(e, &|n| {
                    effective_request_header(ctx, &request, std::slice::from_ref(&url), n)
                })
        });
    }
    let now = http_cache::now_ms();
    let serve = match (&stored, mode) {
        (None, CacheMode::OnlyIfCached) => {
            return Err(NetError::Http(
                "the response is not in the cache (only-if-cached)".into(),
            ));
        }
        (Some(_), CacheMode::OnlyIfCached | CacheMode::ForceCache) => true,
        (Some(e), CacheMode::Default) => http_cache::is_fresh(e, &request.headers, now),
        _ => false,
    };
    if serve && let Some(e) = stored.take() {
        if first_taint == Tainting::Cors
            && let Some(origin) = &request.origin
        {
            cors::cors_check(&e.headers, origin, cors::include_credentials(&request))
                .map_err(NetError::Cors)?;
        }
        timer.timing.cache = CacheState::Local;
        timer.response(&url, None, 0, first_taint, &e.headers);
        let response = FinalResponse {
            url_list: vec![url],
            status: e.status,
            status_text: e.status_text,
            headers: e.headers,
            http_version: e.http_version,
            taint: first_taint,
            body: BodySource::Cached(e.body),
        };
        return deliver(ctx, &request, response, None, timer, emit).await;
    }
    // A stale (or no-cache) stored response with a validator: ask the
    // server whether it changed. Not for CORS requests (a 304 may lack the
    // CORS headers the stored response had).
    let validating = match &stored {
        Some(e)
            if matches!(mode, CacheMode::Default | CacheMode::NoCache)
                && first_taint != Tainting::Cors
                && http_cache::has_validator(e) =>
        {
            for (name, value) in http_cache::conditional_headers(e) {
                request.headers.set(name, value.into_bytes());
            }
            true
        }
        _ => false,
    };
    let mut validating_hop = validating;
    let request_time_ms = http_cache::now_ms();

    let mut url_list = vec![url];
    // https://fetch.spec.whatwg.org/#concept-request-tainted-origin
    let mut origin_tainted = false;
    // The answer to a 401 challenge, sent once per hop.
    let mut auth_retry: Option<String> = None;
    let mut auth_retried = false;

    let (response, taint) = loop {
        let current = url_list.last().cloned().ok_or(NetError::Cancelled)?;
        let taint = cors::tainting(&request, &current, origin_tainted);
        timer.hop();
        if request.mode == RequestMode::SameOrigin && taint != Tainting::Basic {
            return Err(NetError::Cors(format!(
                "request mode 'same-origin' does not allow the cross-origin URL '{}'",
                current.href()
            )));
        }
        let cors_origin = match (&request.origin, request.mode, taint) {
            (Some(o), RequestMode::Cors, Tainting::Cors) => Some(if origin_tainted {
                "null".to_owned()
            } else {
                o.clone()
            }),
            _ => None,
        };
        if let Some(origin) = &cors_origin
            && cors::needs_preflight(&request)
        {
            preflight(ctx, client, &request, &url_list, &current, origin, deadline).await?;
        }
        let auth_applies = credentials_apply(&request, &current, lock)
            && !request.headers.contains("authorization")
            && !current.origin().is_opaque();
        let auth_uri = request_uri(&current)?
            .path_and_query()
            .map_or_else(|| "/".to_owned(), |p| p.as_str().to_owned());
        let authorization = match auth_retry.take() {
            Some(a) => Some(a),
            None if auth_applies => ctx
                .auth
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .preemptive(
                    &current.origin().ascii_serialization(),
                    &request.method,
                    &auth_uri,
                ),
            None => None,
        };
        let http_request = build_request(
            ctx,
            &request,
            &url_list,
            cors_origin.as_deref(),
            lock,
            authorization.as_deref(),
            &metadata::headers(&request, &url_list),
        )?;
        {
            let mut sent = Headers::new();
            for (name, value) in http_request.headers() {
                sent.append(name.as_str(), value.as_bytes());
            }
            emit(Event::Sent {
                url: current.href(),
                method: http_request.method().as_str().to_owned(),
                headers: sent,
            });
        }
        let sent = unix_us();
        let response = tokio::time::timeout_at(deadline, client.request(http_request))
            .await
            .map_err(|_| NetError::Timeout)?
            .map_err(|e| classify(&e))?;
        let mut hop_headers = Headers::new();
        for value in response.headers().get_all("timing-allow-origin") {
            hop_headers.append("timing-allow-origin", value.as_bytes());
        }
        let connection = response.extensions().get().copied();
        timer.response(
            &current,
            Some(connection.unwrap_or_default()),
            sent,
            taint,
            &hop_headers,
        );
        if let Some(info) = response
            .extensions()
            .get::<hyper_util::client::legacy::connect::HttpInfo>()
        {
            emit(Event::Remote(info.remote_addr().to_string()));
        }

        if let Some(cookie_ctx) = cookie_context(&request, &current, lock) {
            let mut jar = ctx.cookies.lock().unwrap_or_else(PoisonError::into_inner);
            let now = SystemTime::now();
            for value in response.headers().get_all(http::header::SET_COOKIE) {
                jar.set_cookie_in(
                    &current,
                    &String::from_utf8_lossy(value.as_bytes()),
                    CookieSource::Http,
                    now,
                    &cookie_ctx,
                );
            }
        }

        let status = response.status().as_u16();
        // A 401 the session has credentials for: answer it once.
        if status == 401 && auth_applies && !auth_retried {
            let header: Vec<String> = response
                .headers()
                .get_all(http::header::WWW_AUTHENTICATE)
                .iter()
                .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
                .collect();
            let challenges = crate::auth::parse_challenges(&header.join(", "));
            let answer = ctx
                .auth
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .respond(
                    &current.origin().ascii_serialization(),
                    &request.method,
                    &auth_uri,
                    &challenges,
                    authorization.as_deref(),
                );
            if let Some(a) = answer {
                auth_retried = true;
                auth_retry = Some(a);
                continue;
            }
        }
        // https://fetch.spec.whatwg.org/#concept-cors-check, for every hop.
        if let Some(origin) = &cors_origin {
            let mut h = Headers::new();
            for (name, value) in response.headers() {
                h.append(name.as_str(), value.as_bytes());
            }
            cors::cors_check(&h, origin, cors::include_credentials(&request))
                .map_err(NetError::Cors)?;
        }
        let location = response.headers().get(http::header::LOCATION);
        // https://fetch.spec.whatwg.org/#redirect-status
        let is_redirect = matches!(status, 301 | 302 | 303 | 307 | 308) && location.is_some();
        if !is_redirect || request.redirect == RedirectMode::Manual {
            break (response, taint);
        }
        if request.redirect == RedirectMode::Error {
            return Err(NetError::RedirectNotAllowed);
        }
        // https://fetch.spec.whatwg.org/#http-redirect-fetch
        let location =
            String::from_utf8_lossy(location.map_or(&[][..], |l| l.as_bytes())).into_owned();
        let mut location_url = current
            .join(&location)
            .map_err(|_| NetError::InvalidUrl(location.clone()))?;
        if location_url.fragment().is_none()
            && let Some(f) = current.fragment()
        {
            location_url.set_hash(f);
        }
        for guard in [&request.csp, &request.form_csp].into_iter().flatten() {
            guard.upgrade(&mut location_url);
        }
        if !matches!(location_url.scheme(), "http" | "https") {
            return Err(NetError::UnsupportedScheme(
                location_url.scheme().to_owned(),
            ));
        }
        // https://fetch.spec.whatwg.org/#http-redirect-fetch steps 7-8.
        let has_credentials =
            !location_url.username().is_empty() || !location_url.password().is_empty();
        if has_credentials
            && request.origin.is_some()
            && ((request.mode == RequestMode::Cors
                && request.origin.as_deref()
                    != Some(location_url.origin().ascii_serialization().as_str()))
                || taint == Tainting::Cors)
        {
            return Err(NetError::Cors("a redirect URL includes credentials".into()));
        }
        if let Some(o) = &request.origin
            && location_url.origin() != current.origin()
            && current.origin().ascii_serialization() != *o
        {
            origin_tainted = true;
        }
        if url_list.len() > MAX_REDIRECTS {
            return Err(NetError::TooManyRedirects);
        }
        let method = request.method.as_str();
        if ((status == 301 || status == 302) && method == "POST")
            || (status == 303 && method != "GET" && method != "HEAD")
        {
            request.method = "GET".into();
            request.body = None;
            // Request-body-header names.
            for name in [
                "content-encoding",
                "content-language",
                "content-location",
                "content-type",
            ] {
                request.headers.remove(name);
            }
        }
        if location_url.origin() != current.origin() || current.origin().is_opaque() {
            request.headers.remove("authorization");
        }
        auth_retried = false;
        // The validators were for the stored response of the first URL.
        if validating_hop {
            request.headers.remove("if-none-match");
            request.headers.remove("if-modified-since");
            validating_hop = false;
        }
        // Before anything goes to the target ("main fetch" step 7).
        for (guard, form) in [(&request.csp, false), (&request.form_csp, true)] {
            let Some(guard) = guard else { continue };
            let (blocked, policies) = guard.redirect(&location_url);
            if !policies.is_empty() && !emit(Event::CspViolation { policies, form }) {
                return Err(NetError::Cancelled);
            }
            if blocked {
                return Err(NetError::Blocked(
                    "a redirect violates the Content Security Policy".into(),
                ));
            }
        }
        timer.redirected(&current, &hop_headers);
        let leaves = request.redirect == RedirectMode::WithinSite
            && lock.is_some_and(|l| !l.contains(&location_url));
        url_list.push(location_url);
        if leaves {
            emit(Event::Head(ResponseHead {
                url_list: url_list.iter().map(Url::href).collect(),
                status,
                status_text: String::new(),
                headers: Headers::new(),
                http_version: String::new(),
                response_type: ResponseType::Elsewhere,
                timing: Box::new(timer.shown()),
            }));
            return Ok(());
        }
    };

    let status = response.status();
    let mut headers = Headers::new();
    for (name, value) in response.headers() {
        headers.append(name.as_str(), value.as_bytes());
    }
    let status_text = response
        .extensions()
        .get::<hyper::ext::ReasonPhrase>()
        .map(|r| String::from_utf8_lossy(r.as_bytes()).into_owned())
        .unwrap_or_else(|| status.canonical_reason().unwrap_or("").to_owned());
    let http_version = version_string(response.version()).to_owned();
    let response_time_ms = http_cache::now_ms();
    let status = status.as_u16();

    // A 304 for our validation: the stored response is still good.
    if validating_hop
        && status == 304
        && let Some(mut e) = stored.take()
    {
        drop(response);
        http_cache::merge_not_modified(&mut e, &headers, request_time_ms, response_time_ms);
        if let Some(key) = cache_key.as_deref() {
            ctx.http_cache.store(key, e.clone());
        }
        timer.timing.cache = CacheState::Validated;
        let response = FinalResponse {
            url_list,
            status: e.status,
            status_text: e.status_text,
            headers: e.headers,
            http_version: e.http_version,
            taint,
            body: BodySource::Cached(e.body),
        };
        return deliver(ctx, &request, response, None, timer, emit).await;
    }

    // Unsafe methods invalidate stored responses for the URL.
    if http_cache::invalidates(&request.method, status)
        && let Some(key) = cache_key.as_deref()
    {
        ctx.http_cache.remove(key);
    }
    // Store the final response (under its own URL's key) when allowed.
    let final_url = url_list.last().cloned().ok_or(NetError::Cancelled)?;
    let store = if cache_usable
        && http_cache::is_storable(&request.method, &request.headers, status, &headers)
    {
        let key = if url_list.len() == 1 {
            cache_key.clone()
        } else {
            ctx.http_cache.key_for(&request, &final_url, lock)
        };
        key.map(|key| StorePlan {
            key,
            request_time_ms,
            vary: http_cache::vary_names(&headers)
                .into_iter()
                .map(|n| {
                    let v = effective_request_header(ctx, &request, &url_list, &n);
                    (n, v)
                })
                .collect(),
        })
    } else {
        None
    };
    let final_response = FinalResponse {
        url_list,
        status,
        status_text,
        headers,
        http_version,
        taint,
        body: BodySource::Network(response.into_body()),
    };
    deliver(ctx, &request, final_response, store, timer, emit).await
}

#[cfg(feature = "http")]
/// Filters the final response for the requester (CORS, opaque responses),
/// emits it and streams its body, storing it in the cache per `store`.
async fn deliver(
    ctx: &FetchContext,
    request: &FetchRequest,
    response: FinalResponse,
    store: Option<StorePlan>,
    timer: &mut Timer,
    emit: &mut Emit<'_>,
) -> Result<(), NetError> {
    let FinalResponse {
        url_list,
        status,
        status_text,
        headers: raw_headers,
        http_version,
        taint,
        body,
    } = response;
    let mut headers = raw_headers.clone();
    let cached = matches!(body, BodySource::Cached(_));
    emit(Event::Raw {
        headers: raw_headers.clone(),
        from_cache: cached,
    });
    if net_log() {
        let u: String = request.url.chars().take(160).collect();
        eprintln!("rustomium: net: {status} {u} (cached: {cached}, taint {taint:?})");
    }
    // Decoding uses the real headers (CORS filtering may hide them).
    let content_encoding = if cached {
        None
    } else {
        headers.get_combined("content-encoding")
    };
    let content_length = headers
        .get("content-length")
        .and_then(|l| l.trim().parse::<u64>().ok());
    let mut response_type = cors::response_type(taint);
    let mut withhold = false;
    match taint {
        Tainting::Cors => {
            headers = cors::cors_filter_headers(&headers, cors::include_credentials(request));
        }
        Tainting::Opaque if cors::withhold_opaque_body(request.destination, &headers) => {
            withhold = true;
        }
        _ => {}
    }
    let manual_redirect = request.redirect == RedirectMode::Manual
        && request.origin.is_some()
        && request.destination == Destination::Other
        && matches!(status, 301 | 302 | 303 | 307 | 308)
        && headers.contains("location");
    if manual_redirect {
        response_type = ResponseType::OpaqueRedirect;
        withhold = true;
    }
    if let Some(url) = url_list.last() {
        timer.head(url, status, &http_version, &raw_headers, withhold);
    }
    let head = if withhold {
        ResponseHead {
            url_list: url_list.iter().map(Url::href).collect(),
            status: 0,
            status_text: String::new(),
            headers: Headers::new(),
            http_version: http_version.clone(),
            response_type,
            timing: Box::new(timer.shown()),
        }
    } else {
        ResponseHead {
            url_list: url_list.iter().map(Url::href).collect(),
            status,
            status_text: status_text.clone(),
            headers,
            http_version: http_version.clone(),
            response_type,
            timing: Box::new(timer.shown()),
        }
    };
    // Downloads (browser connection only) are not limited.
    // So are long-lived streams whose consumer bounds its buffering with
    // flow control (an `EventSource` stays open for days).
    let max = if request.download || (request.long_lived && request.credit.is_some()) {
        u64::MAX
    } else {
        ctx.config.max_body_size
    };
    if !cached && content_length.is_some_and(|l| l > max) {
        return Err(NetError::BodyTooLarge);
    }
    let mut decoder = content_encoding.and_then(|enc| ContentDecoder::new(&enc, max));
    let bodiless = request.method == "HEAD" || matches!(status, 204 | 205 | 304);
    let has_body = !withhold && !bodiless;
    // Digests and signatures need the whole body: until it was checked
    // nothing of the response is shown. (Downloads and endless streams
    // are not held.)
    let mut unchecked = (!manual_redirect
        && !request.download
        && !request.long_lived
        && (!request.signed_by.is_empty()
            || (!bodiless && signature::asks_for_checks(&|n| raw_headers.get_combined(n)))))
    .then(Vec::new);
    if orb::blocked_by_nosniff(request.destination, &raw_headers) {
        return Err(NetError::Blocked(
            "X-Content-Type-Options: nosniff and a wrong MIME type".into(),
        ));
    }
    // Opaque response blocking: decided from the headers, or held back
    // until the first bytes of the body are sniffed.
    let mut gate: Option<(ResponseHead, Vec<u8>)> = None;
    let mut waiting: Option<ResponseHead> = None;
    let orb_verdict = if taint == Tainting::Opaque && !withhold && orb::applies(request.destination)
    {
        orb::check(status, &raw_headers)
    } else {
        orb::Verdict::Allow
    };
    match orb_verdict {
        orb::Verdict::Block => return Err(NetError::Blocked(ORB_BLOCKED.into())),
        orb::Verdict::Sniff if has_body => gate = Some((head, Vec::new())),
        _ if unchecked.is_some() => waiting = Some(head),
        _ => {
            if !emit(Event::Head(head)) {
                return Err(NetError::Cancelled);
            }
        }
    }
    // (A withheld body is not read, so there is nothing to store.)
    let mut keep: Option<Vec<u8>> = store.as_ref().filter(|_| !withhold).map(|_| Vec::new());
    if has_body || (unchecked.is_some() && !bodiless) {
        match body {
            BodySource::Cached(bytes) => {
                timer.timing.encoded_size = bytes.len() as u64;
                timer.timing.decoded_size = bytes.len() as u64;
                match unchecked.as_mut() {
                    Some(all) => *all = bytes,
                    None => gated_body(emit, &mut gate, bytes)?,
                }
            }
            BodySource::Network(mut body) => {
                let idle = Duration::from_millis(ctx.config.body_idle_timeout_ms);
                let mut received: u64 = 0;
                loop {
                    // Flow-controlled fetches stop reading the socket while
                    // the consumer has no credit (TCP pushes back on the
                    // server); the idle timeout only runs while reading.
                    crate::flow::wait_for_credit().await;
                    // Long-lived streams may stay silent indefinitely.
                    let frame = if request.long_lived {
                        body.frame().await
                    } else {
                        tokio::time::timeout(idle, body.frame())
                            .await
                            .map_err(|_| NetError::Timeout)?
                    };
                    let Some(frame) = frame else { break };
                    let frame = frame.map_err(|e| NetError::Http(e.to_string()))?;
                    let Ok(data) = frame.into_data() else {
                        continue; // trailers
                    };
                    received += data.len() as u64;
                    timer.timing.encoded_size = received;
                    if received > max {
                        return Err(NetError::BodyTooLarge);
                    }
                    let out = match decoder.as_mut() {
                        Some(d) => d.push(&data)?,
                        None => data.to_vec(),
                    };
                    timer.timing.decoded_size += out.len() as u64;
                    keep_bytes(&mut keep, &out);
                    if let Some(all) = unchecked.as_mut() {
                        all.extend_from_slice(&out);
                        continue;
                    }
                    crate::flow::consume(out.len());
                    gated_body(emit, &mut gate, out)?;
                }
                if let Some(d) = decoder.as_mut() {
                    let out = d.finish()?;
                    timer.timing.decoded_size += out.len() as u64;
                    keep_bytes(&mut keep, &out);
                    match unchecked.as_mut() {
                        Some(all) => all.extend_from_slice(&out),
                        None => gated_body(emit, &mut gate, out)?,
                    }
                }
                if net_log() {
                    let u: String = request.url.chars().take(100).collect();
                    eprintln!("rustomium: net: {received} bytes of {u}");
                }
            }
        }
    }
    if let Some(all) = unchecked {
        let url = url_list.last().ok_or(NetError::Cancelled)?;
        check_signatures(request, url, status, &raw_headers, &all)?;
        if let Some(head) = waiting
            && !emit(Event::Head(head))
        {
            return Err(NetError::Cancelled);
        }
        if has_body {
            crate::flow::consume(all.len());
            gated_body(emit, &mut gate, all)?;
        }
    }
    // A body shorter than the sniffing window.
    open_gate(emit, &mut gate)?;
    if let (Some(plan), Some(body)) = (store, keep) {
        let url = url_list
            .last()
            .map(|u| u.without_fragment().href())
            .unwrap_or_default();
        let entry = http_cache::CachedResponse {
            url,
            status,
            status_text,
            headers: http_cache::storable_headers(&raw_headers, body.len()),
            http_version,
            body,
            request_time_ms: plan.request_time_ms,
            response_time_ms: http_cache::now_ms(),
            vary: plan.vary,
        };
        ctx.http_cache.store(&plan.key, entry);
    }
    Ok(())
}

#[cfg(feature = "http")]
/// Refuses a response whose content does not match the digest it declares,
/// that has a bad signature, or that lacks the one the request needs.
fn check_signatures(
    request: &FetchRequest,
    url: &Url,
    status: u16,
    headers: &Headers,
    body: &[u8],
) -> Result<(), NetError> {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let exchange = signature::Exchange {
        method: &request.method,
        url,
        status,
        header: &|name| headers.get_combined(name),
        body,
        now,
    };
    signature::check_signed_by(&exchange, &request.signed_by).map_err(NetError::Blocked)
}

#[cfg(feature = "http")]
const ORB_BLOCKED: &str =
    "opaque response blocking (a cross-origin document or data as a subresource)";

#[cfg(feature = "http")]
/// Emits body bytes, or holds them while the response head waits for
/// opaque response blocking to sniff [`orb::SNIFF_LEN`] bytes.
fn gated_body(
    emit: &mut Emit<'_>,
    gate: &mut Option<(ResponseHead, Vec<u8>)>,
    data: Vec<u8>,
) -> Result<(), NetError> {
    let Some((_, held)) = gate.as_mut() else {
        return emit_body(emit, data);
    };
    held.extend_from_slice(&data);
    if held.len() >= orb::SNIFF_LEN {
        open_gate(emit, gate)?;
    }
    Ok(())
}

#[cfg(feature = "http")]
/// Sniffs the held bytes: a network error for a document or data, else
/// the response head and the bytes so far.
fn open_gate(
    emit: &mut Emit<'_>,
    gate: &mut Option<(ResponseHead, Vec<u8>)>,
) -> Result<(), NetError> {
    let Some((head, held)) = gate.take() else {
        return Ok(());
    };
    if orb::sniff_blocks(&held[..held.len().min(orb::SNIFF_LEN)]) {
        return Err(NetError::Blocked(ORB_BLOCKED.into()));
    }
    if !emit(Event::Head(head)) {
        return Err(NetError::Cancelled);
    }
    emit_body(emit, held)
}

#[cfg(feature = "http")]
/// Accumulates body bytes for the cache, giving up past the entry limit.
fn keep_bytes(keep: &mut Option<Vec<u8>>, data: &[u8]) {
    if let Some(buf) = keep {
        if buf.len() + data.len() > http_cache::MAX_ENTRY_BODY {
            *keep = None;
        } else {
            buf.extend_from_slice(data);
        }
    }
}
