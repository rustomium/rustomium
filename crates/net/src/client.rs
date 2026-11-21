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
use crate::site_lock::SiteLock;

/// One step of a running fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchEvent {
    /// The response head arrived.
    Head(ResponseHead),
    /// A chunk of the decoded body.
    Body(Vec<u8>),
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

/// Where events of running fetches go; `closed` once the connection ended
/// (later fetches fail at once instead of waiting for events that cannot
/// come: over an OS pipe a send can succeed after the service is gone).
#[derive(Default)]
struct Routes {
    map: HashMap<RequestId, mpsc::UnboundedSender<FetchEvent>>,
    closed: bool,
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
}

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
) {
    loop {
        let msg = match receiver.recv() {
            Ok(msg) => msg,
            Err(RecvError::Disconnected) => break,
            Err(_) => continue,
        };
        let Some(id) = msg.id() else {
            if msg.validate().is_ok()
                && let FromNetwork::SchemeRequest { id, request } = msg
            {
                schemes.serve(id, *request);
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
                FromNetwork::Done { .. } => FetchEvent::Done,
                FromNetwork::Failed { error, .. } => FetchEvent::Failed(error),
                FromNetwork::ConnectionClosed { .. } | FromNetwork::SchemeRequest { .. } => {
                    continue;
                }
            },
        };
        let terminal = event.is_terminal();
        let mut routes = pending.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(tx) = routes.map.get(&id) {
            let _ = tx.send(event);
        }
        if terminal {
            routes.map.remove(&id);
        }
    }
    let mut routes = pending.lock().unwrap_or_else(PoisonError::into_inner);
    routes.closed = true;
    for (_, tx) in routes.map.drain() {
        let _ = tx.send(FetchEvent::Failed(NetError::ServiceUnavailable));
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
        let pending: Pending = Arc::default();
        let connections: SharedConnections = Arc::default();
        let schemes = Schemes::new(sender.clone());
        let (routes, conns, sch) = (pending.clone(), connections.clone(), schemes.clone());
        let dispatcher = std::thread::Builder::new()
            .name("rustomium-net-client".into())
            .spawn(move || {
                let child: ChildProcess<ToNetwork, FromNetwork> = child;
                dispatch(&child.endpoint.receiver, &routes, &conns, &sch);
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
                dispatch(&receiver, &routes, &conns, &sch);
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

    /// Whether the connection is up (the service has not exited or crashed).
    pub fn is_alive(&self) -> bool {
        !self
            .inner
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed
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
        self.connect_link_with(lock, true)
    }

    fn connect_link_with(&self, lock: SiteLock, os: bool) -> io::Result<(ConnectionId, LinkEnd)> {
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
                lock,
                link,
            })
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "network service gone"))?;
        Ok((connection, client_end))
    }

    /// Opens a new connection bound to `lock` and returns a client for it
    /// in this process (single-process renderers, tests).
    pub fn connect(&self, lock: SiteLock) -> io::Result<(ConnectionId, NetClient)> {
        let (id, end) = self.connect_link_with(lock, false)?;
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

    /// Starts a fetch.
    pub fn start(&self, request: FetchRequest) -> FetchHandle {
        let id = RequestId(self.inner.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = mpsc::unbounded_channel();
        let open = {
            let mut routes = self
                .inner
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !routes.closed {
                routes.map.insert(id, tx.clone());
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
                .map
                .remove(&id);
            let _ = tx.send(FetchEvent::Failed(NetError::ServiceUnavailable));
        }
        FetchHandle {
            id,
            events: rx,
            client: self.clone(),
            finished: false,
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
}

impl Collector {
    /// Returns `Some` when the fetch is over.
    fn add(&mut self, event: FetchEvent) -> Option<Result<Response, NetError>> {
        match event {
            FetchEvent::Head(head) => self.head = Some(head),
            FetchEvent::Body(chunk) => self.body.extend_from_slice(&chunk),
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
    pub async fn response(mut self) -> Result<Response, NetError> {
        let mut collector = Collector::default();
        while let Some(event) = self.next_event().await {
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

    /// Cancels the fetch (same as dropping the handle).
    pub fn cancel(self) {}
}

impl Drop for FetchHandle {
    fn drop(&mut self) {
        if !self.finished {
            self.client
                .inner
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .map
                .remove(&self.id);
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
