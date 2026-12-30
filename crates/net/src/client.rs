//! The client side of the network service, for the browser process.
//!
//! [`NetClient::launch`] starts the service through a [`ProcessLauncher`]
//! and returns a cheap, cloneable handle on its control connection.
//! [`NetClient::start`] begins a fetch and returns a [`FetchHandle`] that
//! streams [`FetchEvent`]s (async or blocking); [`NetClient::fetch`] and
//! [`NetClient::fetch_async`] collect a whole [`Response`].
//!
//! Renderers get their own site-locked connections:
//! [`NetClient::connect`] (a client in this process, e.g. a renderer
//! thread) or [`NetClient::connect_link`] (a link end to hand to a renderer
//! process, which wraps it with [`NetClient::from_endpoint`]).

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use rustomium_base::load_timing::LoadTiming;
use rustomium_ipc::os::{LinkEnd, Transferer};
use rustomium_ipc::{
    ChildExit, ChildProcess, Endpoint, LaunchError, ProcessKind, ProcessLauncher, Receiver,
    RecvError, Sender, ThreadLauncher, Validate,
};
use tokio::sync::mpsc;

use crate::config::NetConfig;
use crate::error::NetError;
use crate::headers::Headers;
use crate::mime::MimeType;
use crate::protocol::{
    ConnectionId, FetchRequest, FromNetwork, RequestId, ResponseHead, SchemeRequest,
    SchemeRequestId, SchemeResponse, ToNetwork,
};
use crate::service::network_service_main;
use crate::site_lock::{BoundLock, SiteLock};

/// One step of a running fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchEvent {
    /// The response head arrived.
    Head(ResponseHead),
    /// A chunk of the decoded body.
    Body(Vec<u8>),
    /// When its steps happened (HTTP only); the end follows.
    Timing(Box<LoadTiming>),
    /// The body is complete. Terminal.
    Done,
    /// The fetch failed. Terminal.
    Failed(NetError),
}

impl FetchEvent {
    fn is_terminal(&self) -> bool {
        matches!(self, FetchEvent::Done | FetchEvent::Failed(_))
    }
}

/// A complete response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    /// HTTP status.
    pub status: u16,
    /// Reason phrase.
    pub status_text: String,
    /// The final URL, after redirects.
    pub url: String,
    /// Every URL fetched.
    pub url_list: Vec<String>,
    /// Response headers.
    pub headers: Headers,
    /// `HTTP/1.1`, `HTTP/2`, or empty for non-HTTP schemes.
    pub http_version: String,
    /// How the response may be exposed (set by the service's CORS layer).
    pub response_type: crate::protocol::ResponseType,
    /// The decoded body.
    pub body: Vec<u8>,
    /// When the steps of the fetch happened (HTTP only).
    pub timing: Option<Box<LoadTiming>>,
}

impl Response {
    /// Whether the status is in 200..=299.
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// Whether a redirect was followed.
    pub fn redirected(&self) -> bool {
        self.url_list.len() > 1
    }

    /// The parsed `Content-Type`.
    pub fn mime_type(&self) -> Option<MimeType> {
        MimeType::parse(&self.headers.get("content-type")?)
    }

    /// The body as UTF-8 (lossy).
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// What happened to a WebSocket ([`NetClient::open_websocket`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebSocketEvent {
    /// The opening handshake succeeded.
    Opened {
        /// The selected subprotocol (empty: none).
        protocol: String,
        /// The extensions in use (empty: none).
        extensions: String,
    },
    /// A message arrived. Grant its length back with
    /// [`WebSocketHandle::grant_credit`] once it was handled.
    Message(crate::protocol::WebSocketMessage),
    /// Bytes of sent messages left the buffer.
    Sent(u64),
    /// The socket closed. Terminal.
    Closed {
        /// The close code (1006: abnormal).
        code: u16,
        /// The reason.
        reason: String,
        /// The closing handshake completed.
        clean: bool,
        /// The connection failed (why).
        error: Option<String>,
    },
}

/// Receives a WebSocket's events, on the client's dispatcher thread (keep
/// it short: queue the event for the consumer's loop).
pub type WebSocketSink = Arc<dyn Fn(WebSocketEvent) + Send + Sync>;

/// Receives a peer connection's events, on the client's dispatcher
/// thread (keep it short).
pub type RtcSink = Arc<dyn Fn(crate::rtc_protocol::RtcEvent) + Send + Sync>;

/// How long [`NetClient::script_cookies`] waits for the service.
pub const SCRIPT_COOKIE_TIMEOUT: Duration = Duration::from_secs(2);

/// Where events of running fetches go; `closed` once the connection ended
/// (later fetches fail at once instead of waiting for events that cannot
/// come: over an OS pipe a send can succeed after the service is gone).
/// Receives the events of a streamed fetch ([`NetClient::start_streaming`]),
/// on the client's dispatcher thread, in order; the last one is terminal.
pub type FetchSink = Arc<dyn Fn(FetchEvent) + Send + Sync>;

/// Where a running fetch's events go.
enum Route {
    /// A [`FetchHandle`]'s queue.
    Channel(mpsc::UnboundedSender<FetchEvent>),
    /// A [`FetchStream`]'s sink.
    Sink(FetchSink),
}

impl Route {
    /// Delivers `event` (a sink is called after the routes are unlocked).
    fn send(&self, event: FetchEvent) -> Option<(FetchSink, FetchEvent)> {
        match self {
            Route::Channel(tx) => {
                let _ = tx.send(event);
                None
            }
            Route::Sink(sink) => Some((sink.clone(), event)),
        }
    }
}

#[derive(Default)]
struct Routes {
    map: HashMap<RequestId, Route>,
    /// The policies of running fetches that have some, with their URLs.
    /// (`true`: those of the form it submits).
    guards: HashMap<(RequestId, bool), (Box<rustomium_csp::Guard>, String)>,
    /// Open peer connections and certificates (see [`NetClient::open_rtc`]).
    rtc: HashMap<crate::rtc_protocol::RtcId, RtcSink>,
    /// Open WebSockets (see [`NetClient::open_websocket`]).
    sockets: HashMap<RequestId, WebSocketSink>,
    /// Pending [`NetClient::script_cookies`] calls.
    cookie_waiters: HashMap<RequestId, std::sync::mpsc::Sender<Vec<crate::cookies::ScriptCookie>>>,
    closed: bool,
}

impl Routes {
    /// Nothing more comes for (or is wanted from) fetch `id`.
    fn forget(&mut self, id: &RequestId) {
        self.map.remove(id);
        for form in [false, true] {
            self.guards.remove(&(*id, form));
        }
    }
}

type Pending = Arc<Mutex<Routes>>;

/// Called once when a renderer connection closes, with the violation that
/// made the service close it (if any).
pub type ConnectionWatcher = Box<dyn FnOnce(Option<String>) + Send>;

/// What became of renderer connections (control connections only).
#[derive(Default)]
struct Connections {
    next: u64,
    closed: HashMap<ConnectionId, Option<String>>,
    watchers: HashMap<ConnectionId, ConnectionWatcher>,
    /// Receives cookie snapshots (see [`NetClient::load_cookies`]).
    cookie_sink: Option<CookieSink>,
    /// Serves the HTTP cache's persistent tier (see
    /// [`NetClient::enable_http_cache`]).
    http_cache: Option<CacheWorkers>,
    /// The latest traffic report (see [`NetClient::request_traffic`]).
    traffic: Option<crate::protocol::TrafficReport>,
    /// Callers of [`NetClient::traffic`] waiting for the next report.
    traffic_waiters: Vec<std::sync::mpsc::Sender<crate::protocol::TrafficReport>>,
    /// Receives observed requests (see [`NetClient::observe`]).
    observer: Option<ObserverSink>,
}

/// The browser's persistent HTTP cache store, behind the network service's
/// memory tier (see [`crate::http_cache`]). Called on helper threads of
/// the client; entries come from the (sandboxed) service, so stores
/// validate them.
pub trait HttpCacheStore: Send + Sync {
    /// The entry stored under `key`.
    fn get(&self, key: &str) -> Option<crate::http_cache::CachedResponse>;
    /// Stores (or replaces) the entry under `key`.
    fn put(&self, key: &str, entry: crate::http_cache::CachedResponse);
    /// Removes the entry under `key`.
    fn remove(&self, key: &str);
}

/// Jobs for the cache store threads: lookups and writes run on separate
/// threads so a large write never delays a page's lookups.
struct CacheWorkers {
    lookups: std::sync::mpsc::Sender<(crate::protocol::CacheLookupId, String)>,
    writes: std::sync::mpsc::Sender<CacheWrite>,
    /// Writes queued but not done yet.
    pending_writes: Arc<AtomicU64>,
}

enum CacheWrite {
    Put(String, Box<crate::http_cache::CachedResponse>),
    Remove(String),
}

/// Routes a cache message from the service to the store threads (or
/// answers a lookup with "not stored" when there is no store).
fn dispatch_cache(msg: FromNetwork, connections: &SharedConnections, schemes: &Arc<Schemes>) {
    let c = connections.lock().unwrap_or_else(PoisonError::into_inner);
    match (msg, c.http_cache.as_ref()) {
        (FromNetwork::HttpCacheLookup { id, key }, Some(w)) => {
            if w.lookups.send((id, key)).is_err() {
                let _ = schemes
                    .sender
                    .send(ToNetwork::HttpCacheEntry { id, entry: None });
            }
        }
        (FromNetwork::HttpCacheLookup { id, .. }, None) => {
            let _ = schemes
                .sender
                .send(ToNetwork::HttpCacheEntry { id, entry: None });
        }
        (FromNetwork::HttpCacheStore { key, entry }, Some(w)) => {
            w.pending_writes.fetch_add(1, Ordering::AcqRel);
            if w.writes.send(CacheWrite::Put(key, entry)).is_err() {
                w.pending_writes.fetch_sub(1, Ordering::AcqRel);
            }
        }
        (FromNetwork::HttpCacheRemove { key }, Some(w)) => {
            w.pending_writes.fetch_add(1, Ordering::AcqRel);
            if w.writes.send(CacheWrite::Remove(key)).is_err() {
                w.pending_writes.fetch_sub(1, Ordering::AcqRel);
            }
        }
        _ => {}
    }
}

/// Receives snapshots of the persistent cookies (on the client's
/// dispatcher thread) after the jar changed.
pub type CookieSink = Arc<dyn Fn(Vec<crate::cookies::PersistentCookie>) + Send + Sync>;

/// Receives what the service observed for requests of observed
/// connections (see [`NetClient::observe`]); called on the client's
/// dispatch thread.
pub type ObserverSink = Arc<
    dyn Fn(ConnectionId, crate::protocol::RequestId, crate::protocol::Observation) + Send + Sync,
>;

type SharedConnections = Arc<Mutex<Connections>>;

/// Answers requests for custom-scheme URLs (see
/// [`NetConfig::scheme_handlers`]): `None` means "no such resource" (the
/// fetch fails). Runs on a helper thread of the client, one per request.
pub type SchemeHandler = Arc<dyn Fn(SchemeRequest) -> Option<SchemeResponse> + Send + Sync>;

/// The installed scheme handler and where its answers go.
struct Schemes {
    handler: Mutex<Option<SchemeHandler>>,
    sender: Sender<ToNetwork>,
}

impl Schemes {
    fn new(sender: Sender<ToNetwork>) -> Arc<Schemes> {
        Arc::new(Schemes {
            handler: Mutex::new(None),
            sender,
        })
    }

    /// Runs the handler for a request on its own thread and sends the answer.
    fn serve(self: &Arc<Self>, id: SchemeRequestId, request: SchemeRequest) {
        let handler = self
            .handler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let sender = self.sender.clone();
        let answer = move || {
            let response = handler.and_then(|h| {
                // A panicking handler fails the request instead of the client.
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| h(request)))
                    .ok()
                    .flatten()
            });
            let msg = ToNetwork::SchemeResponse {
                id,
                response: response.map(Box::new),
            };
            if msg.validate().is_ok() {
                let _ = sender.send(msg);
            } else {
                let _ = sender.send(ToNetwork::SchemeResponse { id, response: None });
            }
        };
        if std::thread::Builder::new()
            .name("rustomium-net-scheme".into())
            .spawn(answer)
            .is_err()
        {
            let _ = self
                .sender
                .send(ToNetwork::SchemeResponse { id, response: None });
        }
    }
}

struct Inner {
    sender: Sender<ToNetwork>,
    pending: Pending,
    next_id: AtomicU64,
    dispatcher: Mutex<Option<JoinHandle<ChildExit>>>,
    /// Moves link ends to the service (control connections only).
    transferer: Option<Transferer>,
    connections: SharedConnections,
    schemes: Arc<Schemes>,
    /// The site lock of a renderer's connection (see
    /// [`NetClient::set_site_lock`]).
    lock: std::sync::OnceLock<crate::SiteLock>,
    /// The service's OS process id (out-of-process control connections).
    pid: Option<u32>,
    /// Registration with the browser's tracing (service processes).
    _trace: Option<rustomium_base::trace::RemoteControl>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let _ = self.sender.send(ToNetwork::Shutdown);
    }
}

/// A connection to a network service. Cheap to clone; the service shuts
/// down when the last clone (and every [`FetchHandle`]) is dropped.
#[derive(Clone)]
pub struct NetClient {
    inner: Arc<Inner>,
}

impl fmt::Debug for NetClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetClient").finish_non_exhaustive()
    }
}

/// Routes events from the service to the waiting fetches.
fn dispatch(
    receiver: &Receiver<FromNetwork>,
    pending: &Pending,
    connections: &SharedConnections,
    schemes: &Arc<Schemes>,
    pid: Option<u32>,
) {
    loop {
        let msg = match receiver.recv() {
            Ok(msg) => msg,
            Err(RecvError::Disconnected) => break,
            Err(_) => continue,
        };
        let Some(id) = msg.id() else {
            if let FromNetwork::CspViolation { id, policies, form } = &msg {
                let routes = pending.lock().unwrap_or_else(PoisonError::into_inner);
                if msg.validate().is_ok()
                    && let Some((guard, url)) = routes.guards.get(&(*id, *form))
                {
                    rustomium_csp::pending::push(guard, url, policies);
                }
                continue;
            }
            if matches!(
                msg,
                FromNetwork::WebSocketOpened { .. }
                    | FromNetwork::WebSocketMessage { .. }
                    | FromNetwork::WebSocketSent { .. }
                    | FromNetwork::WebSocketClosed { .. }
            ) {
                dispatch_websocket(msg, pending);
                continue;
            }
            if matches!(msg, FromNetwork::Rtc { .. }) {
                dispatch_rtc(msg, pending);
                continue;
            }
            if let FromNetwork::Trace(bytes) = &msg {
                // What the service recorded, for the browser's tracing session.
                let chunk =
                    rustomium_ipc::wire::decode::<rustomium_base::trace::ProcessTrace>(bytes)
                        .unwrap_or_else(|_| rustomium_base::trace::ProcessTrace {
                            pid: 0,
                            name: String::new(),
                            labels: Vec::new(),
                            threads: Vec::new(),
                            last: true,
                        });
                rustomium_base::trace::deliver_from(chunk, pid);
                continue;
            }
            if msg.validate().is_ok()
                && let FromNetwork::SchemeRequest { id, request } = msg
            {
                schemes.serve(id, *request);
                continue;
            }
            if msg.validate().is_ok()
                && let FromNetwork::ScriptCookies { id, cookies } = msg
            {
                let waiter = pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .cookie_waiters
                    .remove(&id);
                if let Some(tx) = waiter {
                    let _ = tx.send(cookies);
                }
                continue;
            }
            if matches!(
                msg,
                FromNetwork::HttpCacheLookup { .. }
                    | FromNetwork::HttpCacheStore { .. }
                    | FromNetwork::HttpCacheRemove { .. }
            ) {
                if msg.validate().is_ok() {
                    dispatch_cache(msg, connections, schemes);
                }
                continue;
            }
            if msg.validate().is_ok()
                && let FromNetwork::Traffic(report) = msg
            {
                let mut c = connections.lock().unwrap_or_else(PoisonError::into_inner);
                for tx in c.traffic_waiters.drain(..) {
                    let _ = tx.send(report.clone());
                }
                c.traffic = Some(report);
                continue;
            }
            if msg.validate().is_ok()
                && let FromNetwork::Observed {
                    connection,
                    request,
                    event,
                } = msg
            {
                let sink = connections
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .observer
                    .clone();
                if let Some(sink) = sink {
                    sink(connection, request, *event);
                }
                continue;
            }
            if msg.validate().is_ok()
                && let FromNetwork::Cookies(list) = msg
            {
                let sink = connections
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .cookie_sink
                    .clone();
                if let Some(sink) = sink {
                    sink(list);
                }
                continue;
            }
            if msg.validate().is_ok()
                && let FromNetwork::ConnectionClosed {
                    connection,
                    violation,
                } = msg
            {
                let mut c = connections.lock().unwrap_or_else(PoisonError::into_inner);
                match c.watchers.remove(&connection) {
                    Some(watch) => {
                        drop(c);
                        watch(violation);
                    }
                    None => {
                        c.closed.insert(connection, violation);
                    }
                }
            }
            continue;
        };
        let event = match msg.validate() {
            Err(e) => FetchEvent::Failed(NetError::Protocol(e.reason().to_owned())),
            Ok(()) => match msg {
                FromNetwork::Head { head, .. } => FetchEvent::Head(*head),
                FromNetwork::Body { chunk, .. } => FetchEvent::Body(chunk),
                FromNetwork::Timing { timing, .. } => FetchEvent::Timing(timing),
                FromNetwork::Done { .. } => FetchEvent::Done,
                FromNetwork::Failed { error, .. } => FetchEvent::Failed(error),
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
                | FromNetwork::Trace(_) => {
                    continue;
                }
            },
        };
        let terminal = event.is_terminal();
        let mut routes = pending.lock().unwrap_or_else(PoisonError::into_inner);
        let call = routes.map.get(&id).and_then(|route| route.send(event));
        if terminal {
            routes.forget(&id);
        }
        drop(routes);
        if let Some((sink, event)) = call {
            sink(event);
        }
    }
    let mut routes = pending.lock().unwrap_or_else(PoisonError::into_inner);
    routes.closed = true;
    routes.cookie_waiters.clear();
    routes.guards.clear();
    let failed: Vec<(FetchSink, FetchEvent)> = routes
        .map
        .drain()
        .filter_map(|(_, route)| route.send(FetchEvent::Failed(NetError::ServiceUnavailable)))
        .collect();
    let sockets: Vec<WebSocketSink> = routes.sockets.drain().map(|(_, s)| s).collect();
    let peers: Vec<RtcSink> = routes.rtc.drain().map(|(_, s)| s).collect();
    drop(routes);
    for (sink, event) in failed {
        sink(event);
    }
    for sink in sockets {
        sink(WebSocketEvent::Closed {
            code: 1006,
            reason: String::new(),
            clean: false,
            error: Some(NetError::ServiceUnavailable.to_string()),
        });
    }
    for sink in peers {
        sink(crate::rtc_protocol::RtcEvent::Closed {
            error: Some(NetError::ServiceUnavailable.to_string()),
        });
    }
}

/// Routes a peer connection event to its sink (a malformed one ends it).
fn dispatch_rtc(msg: FromNetwork, pending: &Pending) {
    use crate::rtc_protocol::RtcEvent;
    let valid = msg.validate();
    let FromNetwork::Rtc { id, event } = msg else {
        return;
    };
    let event = match valid {
        Ok(()) => *event,
        Err(e) => RtcEvent::Closed {
            error: Some(NetError::Protocol(e.reason().to_owned()).to_string()),
        },
    };
    let terminal = matches!(event, RtcEvent::Closed { .. });
    let sink = {
        let mut routes = pending.lock().unwrap_or_else(PoisonError::into_inner);
        if terminal {
            routes.rtc.remove(&id)
        } else {
            routes.rtc.get(&id).cloned()
        }
    };
    if let Some(sink) = sink {
        sink(event);
    }
}

/// Routes a WebSocket event from the service to its sink.
fn dispatch_websocket(msg: FromNetwork, pending: &Pending) {
    let valid = msg.validate();
    let (id, event) = match msg {
        FromNetwork::WebSocketOpened {
            id,
            protocol,
            extensions,
        } => (
            id,
            WebSocketEvent::Opened {
                protocol,
                extensions,
            },
        ),
        FromNetwork::WebSocketMessage { id, message } => (id, WebSocketEvent::Message(message)),
        FromNetwork::WebSocketSent { id, bytes } => (id, WebSocketEvent::Sent(bytes)),
        FromNetwork::WebSocketClosed {
            id,
            code,
            reason,
            clean,
            error,
        } => (
            id,
            WebSocketEvent::Closed {
                code,
                reason,
                clean,
                error,
            },
        ),
        _ => return,
    };
    // A malformed report ends the socket.
    let event = match valid {
        Ok(()) => event,
        Err(e) => WebSocketEvent::Closed {
            code: 1006,
            reason: String::new(),
            clean: false,
            error: Some(NetError::Protocol(e.reason().to_owned()).to_string()),
        },
    };
    let terminal = matches!(event, WebSocketEvent::Closed { .. });
    let sink = {
        let mut routes = pending.lock().unwrap_or_else(PoisonError::into_inner);
        if terminal {
            routes.sockets.remove(&id)
        } else {
            routes.sockets.get(&id).cloned()
        }
    };
    if let Some(sink) = sink {
        sink(event);
    }
}

impl NetClient {
    /// Launches a network service with `launcher` and connects to it.
    pub fn launch(
        launcher: &impl ProcessLauncher,
        config: NetConfig,
    ) -> Result<NetClient, LaunchError> {
        let child = launcher
            .launch::<ToNetwork, FromNetwork>(ProcessKind::Network, network_service_main)?;
        child
            .endpoint
            .sender
            .send(ToNetwork::Configure(Box::new(config)))
            .map_err(|e| LaunchError::new(e.to_string()))?;
        let sender = child.endpoint.sender.clone();
        let transferer = child.transferer().clone();
        let pid = child.pid();
        let pending: Pending = Arc::default();
        let connections: SharedConnections = Arc::default();
        let schemes = Schemes::new(sender.clone());
        let (routes, conns, sch) = (pending.clone(), connections.clone(), schemes.clone());
        // A service process records traces of its own.
        let trace = child.is_out_of_process().then(|| {
            let sender = sender.clone();
            rustomium_base::trace::register_remote(move |c| {
                sender.send(ToNetwork::Trace(c)).is_ok()
            })
        });
        let dispatcher = std::thread::Builder::new()
            .name("rustomium-net-client".into())
            .spawn(move || {
                let child: ChildProcess<ToNetwork, FromNetwork> = child;
                dispatch(&child.endpoint.receiver, &routes, &conns, &sch, pid);
                child.join()
            })
            .map_err(|e| LaunchError::new(e.to_string()))?;
        Ok(NetClient {
            inner: Arc::new(Inner {
                sender,
                pending,
                next_id: AtomicU64::new(1),
                dispatcher: Mutex::new(Some(dispatcher)),
                transferer: Some(transferer),
                connections,
                schemes,
                lock: std::sync::OnceLock::new(),
                pid,
                _trace: trace,
            }),
        })
    }

    /// A client on an existing connection, e.g. the site-locked connection
    /// a renderer process received from the browser.
    pub fn from_endpoint(endpoint: Endpoint<ToNetwork, FromNetwork>) -> io::Result<NetClient> {
        let Endpoint { sender, receiver } = endpoint;
        let pending: Pending = Arc::default();
        let connections: SharedConnections = Arc::default();
        let schemes = Schemes::new(sender.clone());
        let (routes, conns, sch) = (pending.clone(), connections.clone(), schemes.clone());
        let dispatcher = std::thread::Builder::new()
            .name("rustomium-net-client".into())
            .spawn(move || {
                dispatch(&receiver, &routes, &conns, &sch, None);
                ChildExit::Normal
            })?;
        Ok(NetClient {
            inner: Arc::new(Inner {
                sender,
                pending,
                next_id: AtomicU64::new(1),
                dispatcher: Mutex::new(Some(dispatcher)),
                transferer: None,
                connections,
                schemes,
                lock: std::sync::OnceLock::new(),
                pid: None,
                _trace: None,
            }),
        })
    }

    /// Installs (or with `None` removes) the handler that answers fetches of
    /// custom-scheme URLs. The service must have been launched with
    /// [`NetConfig::scheme_handlers`]; only the control connection (the
    /// client returned by [`NetClient::launch`]) receives such requests.
    /// Requests that arrive while no handler is installed fail.
    pub fn set_scheme_handler(&self, handler: Option<SchemeHandler>) {
        *self
            .inner
            .schemes
            .handler
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = handler;
    }

    /// Loads stored persistent cookies into the service's jar and turns on
    /// snapshots: `sink` receives the persistent cookies after every change
    /// (control connection only; private sessions never call this).
    pub fn load_cookies(&self, cookies: Vec<crate::cookies::PersistentCookie>, sink: CookieSink) {
        self.inner
            .connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cookie_sink = Some(sink);
        let _ = self.inner.sender.send(ToNetwork::LoadCookies(cookies));
    }

    /// Reports the requests of `connections` to `sink` (the DevTools
    /// Network domain), replacing the previous list; an empty list stops
    /// reporting. Control connection only.
    pub fn observe(
        &self,
        connections: Vec<crate::protocol::ObservedConnection>,
        sink: ObserverSink,
    ) {
        if self.inner.transferer.is_none() {
            return;
        }
        self.inner
            .connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .observer = Some(sink);
        let _ = self.inner.sender.send(ToNetwork::Observe(connections));
    }

    /// Deletes cookies created at or after `since_ms` (ms since the epoch;
    /// `None`: all cookies).
    pub fn clear_cookies(&self, since_ms: Option<i64>) {
        let _ = self.inner.sender.send(ToNetwork::ClearCookies { since_ms });
    }

    /// Stores HTTP authentication credentials for `origin` and `realm` for
    /// the session (control connection only).
    pub fn set_http_auth(&self, origin: &str, realm: &str, username: &str, password: &str) {
        let _ = self.inner.sender.send(ToNetwork::SetHttpAuth {
            origin: origin.to_owned(),
            realm: realm.to_owned(),
            username: username.to_owned(),
            password: password.to_owned(),
        });
    }

    /// The origins with camera or microphone permission (their peer
    /// connections expose host addresses, WebRTC v3).
    pub fn set_media_access(&self, origins: Vec<String>) {
        let _ = self
            .inner
            .sender
            .send(ToNetwork::SetMediaAccess { origins });
    }

    /// Forgets every HTTP authentication credential.
    pub fn clear_http_auth(&self) {
        let _ = self.inner.sender.send(ToNetwork::ClearHttpAuth);
    }

    /// Asks for a snapshot now if the jar changed (before shutting down).
    pub fn flush_cookies(&self) {
        let _ = self.inner.sender.send(ToNetwork::FlushCookies);
    }

    /// Turns the service's HTTP cache on (control connection only): a
    /// memory tier of `memory_bytes`, backed by `store` (the profile's disk
    /// cache) if given; private sessions pass `None` and keep everything in
    /// the service's memory.
    pub fn enable_http_cache(&self, store: Option<Arc<dyn HttpCacheStore>>, memory_bytes: u64) {
        let persistent = store.is_some();
        if let Some(store) = store {
            let (lookups, lookup_rx) =
                std::sync::mpsc::channel::<(crate::protocol::CacheLookupId, String)>();
            let (writes, write_rx) = std::sync::mpsc::channel::<CacheWrite>();
            let pending_writes = Arc::new(AtomicU64::new(0));
            let pending = pending_writes.clone();
            let reader = store.clone();
            let answers = self.inner.sender.clone();
            let _ = std::thread::Builder::new()
                .name("rustomium-http-cache-read".into())
                .spawn(move || {
                    for (id, key) in lookup_rx {
                        let entry = reader.get(&key).filter(|e| e.is_sane()).map(Box::new);
                        if answers
                            .send(ToNetwork::HttpCacheEntry { id, entry })
                            .is_err()
                        {
                            break;
                        }
                    }
                });
            let _ = std::thread::Builder::new()
                .name("rustomium-http-cache-write".into())
                .spawn(move || {
                    for job in write_rx {
                        match job {
                            CacheWrite::Put(key, entry) => store.put(&key, *entry),
                            CacheWrite::Remove(key) => store.remove(&key),
                        }
                        pending.fetch_sub(1, Ordering::AcqRel);
                    }
                });
            self.inner
                .connections
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .http_cache = Some(CacheWorkers {
                lookups,
                writes,
                pending_writes,
            });
        }
        let _ = self.inner.sender.send(ToNetwork::EnableHttpCache {
            persistent,
            memory_bytes,
        });
    }

    /// Waits (at most `timeout`) until the cache writes received so far are
    /// in the store, before the browser exits.
    pub fn flush_http_cache(&self, timeout: Duration) {
        let pending = self
            .inner
            .connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .http_cache
            .as_ref()
            .map(|w| w.pending_writes.clone());
        let Some(pending) = pending else { return };
        let deadline = std::time::Instant::now() + timeout;
        while pending.load(Ordering::Acquire) > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Clears the service's memory tier of cached responses stored at or
    /// after `since_ms` (`None`: all); the browser clears its store itself.
    pub fn clear_http_cache(&self, since_ms: Option<i64>) {
        let _ = self
            .inner
            .sender
            .send(ToNetwork::ClearHttpCache { since_ms });
    }

    /// Whether the connection is up (the service has not exited or crashed).
    pub fn is_alive(&self) -> bool {
        !self
            .inner
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed
    }

    /// The service's OS process id (`None`: a thread of this process, or a
    /// renderer's connection).
    pub fn pid(&self) -> Option<u32> {
        self.inner.pid
    }

    /// Asks the service for the bytes each connection moved so far (the
    /// task manager); does not wait: the answer replaces
    /// [`NetClient::last_traffic`]. Control connection only (the service
    /// closes a renderer connection that asks).
    pub fn request_traffic(&self) {
        if self.inner.transferer.is_some() {
            let _ = self.inner.sender.send(ToNetwork::GetTraffic);
        }
    }

    /// The latest traffic report received (see [`NetClient::request_traffic`]).
    pub fn last_traffic(&self) -> Option<crate::protocol::TrafficReport> {
        self.inner
            .connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .traffic
            .clone()
    }

    /// Asks for a traffic report and waits up to `timeout` for it.
    pub fn traffic(&self, timeout: Duration) -> Option<crate::protocol::TrafficReport> {
        self.inner.transferer.as_ref()?;
        let (tx, rx) = std::sync::mpsc::channel();
        self.inner
            .connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .traffic_waiters
            .push(tx);
        self.request_traffic();
        rx.recv_timeout(timeout).ok()
    }

    /// Whether the service runs in another OS process.
    pub fn is_out_of_process(&self) -> bool {
        self.inner
            .transferer
            .as_ref()
            .is_some_and(Transferer::is_os)
    }

    /// Opens a new connection bound to `lock` and returns the other end of
    /// its link, to be moved into a renderer process (always an OS link).
    /// Only clients created by [`NetClient::launch`] can open connections.
    pub fn connect_link(&self, lock: SiteLock) -> io::Result<(ConnectionId, LinkEnd)> {
        self.connect_link_with(BoundLock::top(lock), true)
    }

    /// [`NetClient::connect_link`] for a renderer bound to `lock` *and* the
    /// tab's top-level site (an out-of-process iframe, see
    /// [`BoundLock`]).
    pub fn connect_link_bound(&self, lock: BoundLock) -> io::Result<(ConnectionId, LinkEnd)> {
        self.connect_link_with(lock, true)
    }

    /// [`NetClient::connect`] for a [`BoundLock`].
    pub fn connect_bound(&self, lock: BoundLock) -> io::Result<(ConnectionId, NetClient)> {
        let (id, end) = self.connect_link_with(lock, false)?;
        Ok((id, NetClient::from_endpoint(end.into_endpoint()?)?))
    }

    fn connect_link_with(&self, lock: BoundLock, os: bool) -> io::Result<(ConnectionId, LinkEnd)> {
        let transferer = self.inner.transferer.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "only the control connection can open connections",
            )
        })?;
        let (service_end, client_end) = if os || transferer.is_os() {
            rustomium_ipc::os::os_link()?
        } else {
            rustomium_ipc::os::local_link()
        };
        let link = transferer.link(service_end)?;
        let connection = {
            let mut c = self
                .inner
                .connections
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            c.next += 1;
            ConnectionId(c.next)
        };
        self.inner
            .sender
            .send(ToNetwork::Connect {
                connection,
                lock: lock.lock,
                top_level: lock.top_level,
                link,
            })
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "network service gone"))?;
        Ok((connection, client_end))
    }

    /// Opens a new connection bound to `lock` and returns a client for it
    /// in this process (single-process renderers, tests).
    pub fn connect(&self, lock: SiteLock) -> io::Result<(ConnectionId, NetClient)> {
        let (id, end) = self.connect_link_with(BoundLock::top(lock), false)?;
        Ok((id, NetClient::from_endpoint(end.into_endpoint()?)?))
    }

    /// Calls `watcher` once when connection `id` closes (immediately if it
    /// already did), with the site-lock violation that closed it, if any.
    pub fn watch_connection(&self, id: ConnectionId, watcher: ConnectionWatcher) {
        let mut c = self
            .inner
            .connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match c.closed.remove(&id) {
            Some(violation) => {
                drop(c);
                watcher(violation);
            }
            None => {
                c.watchers.insert(id, watcher);
            }
        }
    }

    /// Launches a service on a thread (single-process mode) with `config`.
    pub fn launch_in_process(config: NetConfig) -> Result<NetClient, LaunchError> {
        NetClient::launch(&ThreadLauncher::default(), config)
    }

    /// Tells a renderer's client the site lock of its connection (set
    /// once; later calls are ignored). A renderer runs the documents of
    /// cross-site iframes in its own process; their requests claim their
    /// own origin, which the service must treat as a lock violation (and
    /// terminate the renderer). With the lock known, such requests are
    /// sent with the opaque origin `null` instead: no cookies (third-party
    /// cookies are blocked anyway) and CORS as for an opaque origin.
    pub fn set_site_lock(&self, lock: crate::SiteLock) {
        let _ = self.inner.lock.set(lock);
    }

    /// The site lock set with [`NetClient::set_site_lock`], if any.
    pub fn site_lock(&self) -> Option<&crate::SiteLock> {
        self.inner.lock.get()
    }

    /// Sends `request` with its events going to `route`; returns its id and
    /// whether it was sent (if not, the route was removed again).
    fn begin(&self, mut request: FetchRequest, route: Route) -> (RequestId, bool) {
        if let (Some(lock), Some(origin)) = (self.inner.lock.get(), &request.origin)
            && !lock.allows_origin(origin)
        {
            request.origin = Some("null".to_owned());
        }
        let id = RequestId(self.inner.next_id.fetch_add(1, Ordering::Relaxed));
        let open = {
            let mut routes = self
                .inner
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !routes.closed {
                routes.map.insert(id, route);
                for (guard, form) in [(&request.csp, false), (&request.form_csp, true)] {
                    if let Some(guard) = guard {
                        routes
                            .guards
                            .insert((id, form), (guard.clone(), request.url.clone()));
                    }
                }
            }
            !routes.closed
        };
        let sent = open
            && self
                .inner
                .sender
                .send(ToNetwork::Fetch {
                    id,
                    request: Box::new(request),
                })
                .is_ok();
        if !sent {
            self.inner
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .forget(&id);
        }
        (id, sent)
    }

    /// Starts a fetch.
    pub fn start(&self, request: FetchRequest) -> FetchHandle {
        let (tx, rx) = mpsc::unbounded_channel();
        let (id, sent) = self.begin(request, Route::Channel(tx.clone()));
        if !sent {
            let _ = tx.send(FetchEvent::Failed(NetError::ServiceUnavailable));
        }
        FetchHandle {
            id,
            events: rx,
            client: self.clone(),
            finished: false,
        }
    }

    /// Starts a fetch whose events go to `sink` as they arrive (on the
    /// client's dispatcher thread, without a task or thread per fetch): the
    /// head, body chunks, then `Done` or `Failed`. Dropping the returned
    /// stream cancels the fetch (the service closes its connection); no
    /// events follow then. If the request cannot be sent, `sink` gets
    /// `Failed` before this returns.
    pub fn start_streaming(&self, request: FetchRequest, sink: FetchSink) -> FetchStream {
        let (id, sent) = self.begin(request, Route::Sink(sink.clone()));
        if !sent {
            sink(FetchEvent::Failed(NetError::ServiceUnavailable));
        }
        FetchStream {
            control: FetchControl {
                id,
                client: self.clone(),
            },
        }
    }

    /// Opens a peer connection or certificate slot (see
    /// [`crate::rtc_protocol`]): `sink` receives its events until one is
    /// [`RtcEvent::Closed`](crate::rtc_protocol::RtcEvent::Closed). Send
    /// [`RtcCommand::Create`](crate::rtc_protocol::RtcCommand::Create) (or
    /// `GenerateCertificate`) with [`RtcHandle::send`]; dropping the handle
    /// closes it.
    pub fn open_rtc(&self, sink: RtcSink, certificate: bool) -> RtcHandle {
        let id = crate::rtc_protocol::RtcId(self.inner.next_id.fetch_add(1, Ordering::Relaxed));
        let open = {
            let mut routes = self
                .inner
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !routes.closed {
                routes.rtc.insert(id, sink.clone());
            }
            !routes.closed
        };
        if !open {
            sink(crate::rtc_protocol::RtcEvent::Closed {
                error: Some(NetError::ServiceUnavailable.to_string()),
            });
        }
        RtcHandle {
            id,
            client: self.clone(),
            certificate,
        }
    }

    /// Opens a WebSocket (see [`crate::websocket`]); `sink` receives its
    /// events. On a renderer's client, an origin outside the site lock is
    /// replaced by `null` (as for fetches). Dropping the handle aborts the
    /// socket.
    pub fn open_websocket(
        &self,
        mut request: crate::protocol::WebSocketRequest,
        sink: WebSocketSink,
    ) -> WebSocketHandle {
        if let (Some(lock), Some(origin)) = (self.inner.lock.get(), &request.origin)
            && !lock.allows_origin(origin)
        {
            request.origin = Some("null".to_owned());
        }
        let id = RequestId(self.inner.next_id.fetch_add(1, Ordering::Relaxed));
        let open = {
            let mut routes = self
                .inner
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !routes.closed {
                routes.sockets.insert(id, sink.clone());
            }
            !routes.closed
        };
        let msg = ToNetwork::WebSocketOpen {
            id,
            request: Box::new(request),
        };
        let error = match msg.validate() {
            Err(e) => Some(e.reason().to_owned()),
            Ok(()) if !open => Some(NetError::ServiceUnavailable.to_string()),
            Ok(()) => self
                .inner
                .sender
                .send(msg)
                .err()
                .map(|_| NetError::ServiceUnavailable.to_string()),
        };
        if let Some(error) = error {
            let removed = self
                .inner
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .sockets
                .remove(&id);
            if removed.is_some() || !open {
                sink(WebSocketEvent::Closed {
                    code: 1006,
                    reason: String::new(),
                    clean: false,
                    error: Some(error),
                });
            }
        }
        WebSocketHandle {
            id,
            client: self.clone(),
        }
    }

    /// The cookies a script of a document at `url` may see
    /// (`document.cookie`, `cookieStore`), from the service's jar. Blocks
    /// for the round trip (at most [`SCRIPT_COOKIE_TIMEOUT`]; an empty list
    /// if the service does not answer). On a renderer connection the
    /// service only answers for URLs of the connection's site.
    pub fn script_cookies(&self, url: &str) -> Vec<crate::cookies::ScriptCookie> {
        let id = RequestId(self.inner.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = std::sync::mpsc::channel();
        {
            let mut routes = self
                .inner
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if routes.closed {
                return Vec::new();
            }
            routes.cookie_waiters.insert(id, tx);
        }
        let msg = ToNetwork::GetScriptCookies {
            id,
            url: url.to_owned(),
        };
        let sent = msg.validate().is_ok() && self.inner.sender.send(msg).is_ok();
        let result = if sent {
            rx.recv_timeout(SCRIPT_COOKIE_TIMEOUT).ok()
        } else {
            None
        };
        self.inner
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cookie_waiters
            .remove(&id);
        result.unwrap_or_default()
    }

    /// Stores a cookie written by a script of a document at `url`
    /// (`document.cookie = cookie`). Does not wait: later calls on this
    /// client (cookie reads, fetches) are handled after it.
    pub fn set_script_cookie(&self, url: &str, cookie: &str) {
        let msg = ToNetwork::SetScriptCookie {
            url: url.to_owned(),
            cookie: cookie.to_owned(),
        };
        if msg.validate().is_ok() {
            let _ = self.inner.sender.send(msg);
        }
    }

    /// Fetches `request` and collects the whole response. Blocks; must not
    /// be called from within an async runtime (use [`NetClient::fetch_async`]).
    pub fn fetch(&self, request: FetchRequest) -> Result<Response, NetError> {
        self.start(request).blocking_response()
    }

    /// Fetches `request` and collects the whole response.
    pub async fn fetch_async(&self, request: FetchRequest) -> Result<Response, NetError> {
        self.start(request).response().await
    }

    /// Stops the service and waits for it to exit.
    pub fn shutdown(self) -> ChildExit {
        let _ = self.inner.sender.send(ToNetwork::Shutdown);
        let handle = self
            .inner
            .dispatcher
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match handle.map(JoinHandle::join) {
            Some(Ok(exit)) => exit,
            Some(Err(_)) => ChildExit::Crashed("network client dispatcher panicked".into()),
            None => ChildExit::Normal,
        }
    }
}

/// A running fetch. Dropping it before completion cancels the fetch.
#[derive(Debug)]
pub struct FetchHandle {
    id: RequestId,
    events: mpsc::UnboundedReceiver<FetchEvent>,
    client: NetClient,
    finished: bool,
}

#[derive(Default)]
struct Collector {
    head: Option<ResponseHead>,
    body: Vec<u8>,
    timing: Option<Box<LoadTiming>>,
}

impl Collector {
    /// Returns `Some` when the fetch is over.
    fn add(&mut self, event: FetchEvent) -> Option<Result<Response, NetError>> {
        match event {
            FetchEvent::Head(head) => self.head = Some(head),
            FetchEvent::Body(chunk) => self.body.extend_from_slice(&chunk),
            FetchEvent::Timing(t) => self.timing = Some(t),
            FetchEvent::Failed(e) => return Some(Err(e)),
            FetchEvent::Done => {
                let Some(head) = self.head.take() else {
                    return Some(Err(NetError::Protocol(
                        "completed without a response head".into(),
                    )));
                };
                return Some(Ok(Response {
                    status: head.status,
                    status_text: head.status_text,
                    url: head.url_list.last().cloned().unwrap_or_default(),
                    url_list: head.url_list,
                    headers: head.headers,
                    http_version: head.http_version,
                    response_type: head.response_type,
                    body: std::mem::take(&mut self.body),
                    timing: self.timing.take(),
                }));
            }
        }
        None
    }
}

impl FetchHandle {
    /// The request id.
    pub fn id(&self) -> RequestId {
        self.id
    }

    fn after(&mut self, event: Option<FetchEvent>) -> FetchEvent {
        let event = event.unwrap_or(FetchEvent::Failed(NetError::ServiceUnavailable));
        if event.is_terminal() {
            self.finished = true;
        }
        event
    }

    /// The next event, or `None` after the terminal event.
    pub async fn next_event(&mut self) -> Option<FetchEvent> {
        if self.finished {
            return None;
        }
        let event = self.events.recv().await;
        Some(self.after(event))
    }

    /// Blocking version of [`FetchHandle::next_event`]. Must not be called
    /// from within an async runtime.
    pub fn blocking_next_event(&mut self) -> Option<FetchEvent> {
        if self.finished {
            return None;
        }
        let event = self.events.blocking_recv();
        Some(self.after(event))
    }

    /// Collects the whole response.
    pub async fn response(self) -> Result<Response, NetError> {
        self.response_if(|_| true).await
    }

    /// [`FetchHandle::response`], but the fetch ends at the head, without a
    /// body, if that is not `wanted`.
    pub async fn response_if(
        mut self,
        wanted: impl FnOnce(&ResponseHead) -> bool,
    ) -> Result<Response, NetError> {
        let mut collector = Collector::default();
        let mut wanted = Some(wanted);
        while let Some(mut event) = self.next_event().await {
            if let FetchEvent::Head(head) = &event
                && wanted.take().is_some_and(|wanted| !wanted(head))
            {
                collector.add(event);
                event = FetchEvent::Done;
            }
            if let Some(result) = collector.add(event) {
                return result;
            }
        }
        Err(NetError::ServiceUnavailable)
    }

    /// Blocking version of [`FetchHandle::response`].
    pub fn blocking_response(mut self) -> Result<Response, NetError> {
        let mut collector = Collector::default();
        while let Some(event) = self.blocking_next_event() {
            if let Some(result) = collector.add(event) {
                return result;
            }
        }
        Err(NetError::ServiceUnavailable)
    }

    /// Lets a flow-controlled fetch ([`FetchRequest::credit`]) deliver
    /// `bytes` more of its body (capped at
    /// [`MAX_CREDIT`](crate::protocol::MAX_CREDIT)).
    pub fn grant_credit(&self, bytes: u64) {
        if !self.finished {
            let _ = self.client.inner.sender.send(ToNetwork::Credit {
                id: self.id,
                bytes: bytes.min(crate::protocol::MAX_CREDIT),
            });
        }
    }

    /// Cancels the fetch (same as dropping the handle).
    pub fn cancel(self) {}

    /// A handle that grants credit to, or cancels, this fetch from another
    /// thread while this one waits for its events.
    pub fn control(&self) -> FetchControl {
        FetchControl {
            id: self.id,
            client: self.client.clone(),
        }
    }
}

/// Grants credit to or cancels a running fetch ([`FetchHandle::control`]);
/// cheap to clone and usable from any thread.
#[derive(Debug, Clone)]
pub struct FetchControl {
    id: RequestId,
    client: NetClient,
}

impl FetchControl {
    /// Same as [`FetchHandle::grant_credit`] (ignored once the fetch is
    /// over).
    pub fn grant_credit(&self, bytes: u64) {
        let _ = self.client.inner.sender.send(ToNetwork::Credit {
            id: self.id,
            bytes: bytes.min(crate::protocol::MAX_CREDIT),
        });
    }

    /// Cancels the fetch: the service stops it, and its handle's next
    /// event is a failure (`ServiceUnavailable`) unless it already ended.
    pub fn cancel(&self) {
        // Dropping the route ends the handle's event stream.
        self.client
            .inner
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .forget(&self.id);
        let _ = self
            .client
            .inner
            .sender
            .send(ToNetwork::Cancel { id: self.id });
    }
}

/// A fetch started with [`NetClient::start_streaming`]. Dropping it cancels
/// the fetch unless it already ended.
#[derive(Debug)]
pub struct FetchStream {
    control: FetchControl,
}

impl FetchStream {
    /// Lets a flow-controlled fetch deliver `bytes` more of its body (see
    /// [`FetchHandle::grant_credit`]).
    pub fn grant_credit(&self, bytes: u64) {
        if self.is_running() {
            self.control.grant_credit(bytes);
        }
    }

    /// Whether the fetch has not ended yet (no terminal event was routed).
    pub fn is_running(&self) -> bool {
        self.control
            .client
            .inner
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .map
            .contains_key(&self.control.id)
    }
}

impl Drop for FetchStream {
    fn drop(&mut self) {
        if self.is_running() {
            self.control.cancel();
        }
    }
}

impl Drop for FetchHandle {
    fn drop(&mut self) {
        if !self.finished {
            self.client
                .inner
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .forget(&self.id);
            let _ = self
                .client
                .inner
                .sender
                .send(ToNetwork::Cancel { id: self.id });
        }
    }
}

/// A peer connection or certificate ([`NetClient::open_rtc`]). Dropping it
/// closes the connection (or forgets the certificate); no events follow.
#[derive(Debug)]
pub struct RtcHandle {
    id: crate::rtc_protocol::RtcId,
    client: NetClient,
    certificate: bool,
}

impl RtcHandle {
    /// Its id (certificates are named by it in
    /// [`PeerConfig::certificate`](crate::rtc_protocol::PeerConfig::certificate)).
    pub fn id(&self) -> crate::rtc_protocol::RtcId {
        self.id
    }

    /// Sends a command; an invalid one ends the connection with an error.
    /// On a renderer's client, an origin outside the site lock is left out:
    /// the opaque one, as for fetches (see [`NetClient::set_site_lock`]).
    pub fn send(&self, mut command: crate::rtc_protocol::RtcCommand) {
        if let crate::rtc_protocol::RtcCommand::Create(config) = &mut command
            && let (Some(lock), Some(origin)) = (self.client.inner.lock.get(), &config.origin)
            && !lock.allows_origin(origin)
        {
            config.origin = None;
        }
        if let Err(e) = command.validate() {
            let sink = self
                .client
                .inner
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .rtc
                .remove(&self.id);
            if let Some(sink) = sink {
                sink(crate::rtc_protocol::RtcEvent::Closed {
                    error: Some(e.to_owned()),
                });
            }
            return;
        }
        let _ = self.client.inner.sender.send(ToNetwork::Rtc {
            id: self.id,
            command: Box::new(command),
        });
    }
}

impl Drop for RtcHandle {
    fn drop(&mut self) {
        self.client
            .inner
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .rtc
            .remove(&self.id);
        let _ = self.client.inner.sender.send(ToNetwork::Rtc {
            id: self.id,
            command: Box::new(if self.certificate {
                crate::rtc_protocol::RtcCommand::DropCertificate
            } else {
                crate::rtc_protocol::RtcCommand::Close
            }),
        });
    }
}

/// An open WebSocket ([`NetClient::open_websocket`]). Dropping it aborts
/// the socket (no closing handshake, no more events).
#[derive(Debug)]
pub struct WebSocketHandle {
    id: RequestId,
    client: NetClient,
}

impl WebSocketHandle {
    /// The socket's id.
    pub fn id(&self) -> RequestId {
        self.id
    }

    /// Sends a message (dropped unless the socket is open). Larger than
    /// [`crate::websocket::MAX_MESSAGE`]: the socket fails.
    pub fn send(&self, message: crate::protocol::WebSocketMessage) {
        if message.len() > crate::websocket::MAX_MESSAGE {
            self.close_with_error("the message is too large");
            return;
        }
        let _ = self.client.inner.sender.send(ToNetwork::WebSocketSend {
            id: self.id,
            message,
        });
    }

    /// Starts the closing handshake (`code`: 1000 or 3000–4999; the reason
    /// is cut to 123 bytes).
    pub fn close(&self, code: Option<u16>, reason: &str) {
        let mut reason = if code.is_some() { reason } else { "" };
        let mut end = reason.len().min(crate::websocket::MAX_CLOSE_REASON);
        while !reason.is_char_boundary(end) {
            end -= 1;
        }
        reason = &reason[..end];
        let code = code.filter(|c| crate::websocket::is_valid_script_close_code(*c));
        let _ = self.client.inner.sender.send(ToNetwork::WebSocketClose {
            id: self.id,
            code,
            reason: if code.is_some() {
                reason.to_owned()
            } else {
                String::new()
            },
        });
    }

    /// Lets the socket deliver `bytes` more of messages (what the consumer
    /// handled).
    pub fn grant_credit(&self, bytes: u64) {
        let _ = self.client.inner.sender.send(ToNetwork::Credit {
            id: self.id,
            bytes: bytes.min(crate::protocol::MAX_CREDIT),
        });
    }

    /// Aborts the socket and reports `error` as its end.
    fn close_with_error(&self, error: &str) {
        let sink = self
            .client
            .inner
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sockets
            .remove(&self.id);
        let _ = self
            .client
            .inner
            .sender
            .send(ToNetwork::Cancel { id: self.id });
        if let Some(sink) = sink {
            sink(WebSocketEvent::Closed {
                code: 1006,
                reason: String::new(),
                clean: false,
                error: Some(error.to_owned()),
            });
        }
    }
}

impl Drop for WebSocketHandle {
    fn drop(&mut self) {
        let open = self
            .client
            .inner
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sockets
            .remove(&self.id)
            .is_some();
        if open {
            let _ = self
                .client
                .inner
                .sender
                .send(ToNetwork::Cancel { id: self.id });
        }
    }
}

/// Fetches `url` with a temporary in-process network service and the
/// default configuration (OS trust store). Convenient for tools and tests;
/// the browser keeps one long-lived [`NetClient`] instead.
pub fn fetch(url: &str) -> Result<Response, NetError> {
    let client = NetClient::launch_in_process(NetConfig::default())
        .map_err(|_| NetError::ServiceUnavailable)?;
    let result = client.fetch(FetchRequest::get(url));
    client.shutdown();
    result
}
