//! The network service process: receives [`ToNetwork`] messages, runs
//! fetches on a Tokio runtime and streams [`FromNetwork`] events back.
//!
//! The service is started with one **control connection** (the browser's).
//! The browser opens further, **site-locked** connections for renderers
//! with [`ToNetwork::Connect`]; each is served on its own thread, shares
//! the runtime, cookie jar and caches, and applies its [`SiteLock`] to
//! every request (see [`crate::site_lock`]). A lock violation closes the
//! connection and is reported on the control connection.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rustomium_ipc::os::LinkEnd;
use rustomium_ipc::{Endpoint, Receiver, RecvError, Sender, Validate};
use tokio::task::AbortHandle;

use crate::config::NetConfig;
use crate::cookies::CookieJar;
use crate::error::NetError;
use crate::fetch::{Event, FetchContext, fetch};
use crate::flow::FlowGate;
use crate::http::{build_client, build_ws_client};
use crate::protocol::FetchRequest;
use crate::protocol::{
    ConnectionId, ConnectionTraffic, FromNetwork, MAX_OBSERVED_BODY, MAX_OBSERVED_REQUEST_BODY,
    Observation, ObservedConnection, RequestId, ToNetwork, TrafficReport,
};

type Tasks = Arc<Mutex<HashMap<RequestId, AbortHandle>>>;
/// The connections whose requests are reported (DevTools).
type Observed = Arc<std::sync::RwLock<HashMap<ConnectionId, ObservedConnection>>>;
/// The flow-controlled fetches of a connection (see `crate::flow`).
type Flows = Arc<Mutex<HashMap<RequestId, Arc<FlowGate>>>>;
/// The open WebSockets of a connection.
type Sockets = Arc<Mutex<HashMap<RequestId, Socket>>>;

/// A running WebSocket's inputs.
#[derive(Debug)]
struct Socket {
    #[cfg(feature = "http")]
    commands: tokio::sync::mpsc::UnboundedSender<crate::websocket::Command>,
    /// Bytes of messages queued for sending.
    queued: Arc<AtomicU64>,
}

/// Bytes moved by one connection (see [`ToNetwork::GetTraffic`]).
#[derive(Debug, Default)]
struct Counters {
    received: AtomicU64,
    sent: AtomicU64,
}

/// The totals of every connection so far, and the open connections'
/// counters (the task manager, UI-051).
#[derive(Debug, Default)]
struct Traffic {
    total: Counters,
    open: Mutex<HashMap<ConnectionId, Arc<Counters>>>,
}

impl Traffic {
    /// Counters for a new connection.
    fn open(&self, id: ConnectionId) -> Arc<Counters> {
        let counters = Arc::new(Counters::default());
        self.open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, counters.clone());
        counters
    }

    fn close(&self, id: ConnectionId) {
        self.open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
    }

    fn add(&self, counters: &Counters, received: u64, sent: u64) {
        for c in [&self.total, counters] {
            c.received.fetch_add(received, Ordering::Relaxed);
            c.sent.fetch_add(sent, Ordering::Relaxed);
        }
    }

    fn report(&self) -> TrafficReport {
        let mut connections: Vec<ConnectionTraffic> = self
            .open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(&connection, c)| ConnectionTraffic {
                connection,
                received: c.received.load(Ordering::Relaxed),
                sent: c.sent.load(Ordering::Relaxed),
            })
            .collect();
        connections.sort_by_key(|c| c.connection);
        connections.truncate(crate::protocol::MAX_TRAFFIC_CONNECTIONS);
        TrafficReport {
            received: self.total.received.load(Ordering::Relaxed),
            sent: self.total.sent.load(Ordering::Relaxed),
            connections,
        }
    }
}

/// Entry point of the network service (a
/// [`ChildMain`](rustomium_ipc::ChildMain) for [`ProcessKind::Network`](rustomium_ipc::ProcessKind::Network)).
///
/// The first message may be [`ToNetwork::Configure`]; otherwise the default
/// configuration is used. The service runs until it receives
/// [`ToNetwork::Shutdown`] or its client disconnects.
pub fn network_service_main(endpoint: Endpoint<FromNetwork, ToNetwork>) {
    let Endpoint { sender, receiver } = endpoint;
    let mut pending_first = None;
    let config = match receiver.recv() {
        Ok(ToNetwork::Configure(config)) if config.validate().is_ok() => *config,
        Ok(ToNetwork::Configure(_)) => NetConfig::default(),
        Ok(other) => {
            pending_first = Some(other);
            NetConfig::default()
        }
        Err(_) => return,
    };
    let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(
            std::thread::available_parallelism()
                .map_or(2, |n| n.get())
                .clamp(2, 4),
        )
        .thread_name("rustomium-net-worker")
        .enable_all()
        .build()
    else {
        return;
    };
    let (client, ws_client) = {
        let _guard = runtime.enter();
        (build_client(&config), build_ws_client(&config))
    };
    let ctx = Arc::new(FetchContext {
        config,
        client,
        ws_client,
        cookies: Mutex::new(CookieJar::new()),
        preflight: Mutex::new(crate::cors::PreflightCache::default()),
        schemes: crate::scheme::SchemeBridge::new(sender.clone()),
        http_cache: crate::cache_service::CacheService::new(sender.clone()),
        auth: Mutex::default(),
    });
    let all_tasks: Arc<Mutex<Vec<Tasks>>> = Arc::default();
    let cookie_sync = crate::cookie_sync::CookieSync::start(ctx.clone(), sender.clone());
    let traffic = Arc::new(Traffic::default());
    let control = Connection {
        runtime: runtime.handle().clone(),
        ctx: ctx.clone(),
        tasks: Tasks::default(),
        flows: Flows::default(),
        sockets: Sockets::default(),
        sender: sender.clone(),
        lock: None,
        cookies_enabled: cookie_sync.enabled.clone(),
        counters: traffic.open(ConnectionId(0)),
        traffic,
        id: ConnectionId(0),
        observed: Observed::default(),
        rtc: RtcPeers::default(),
        control: sender.clone(),
    };
    all_tasks
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(control.tasks.clone());

    let mut running = pending_first.is_none_or(|msg| control.handle_control(msg, &all_tasks));
    while running {
        running = match receiver.recv() {
            Ok(msg) => control.handle_control(msg, &all_tasks),
            Err(RecvError::Disconnected) => false,
            // Undecodable bytes cannot be attributed to a request; drop them.
            Err(_) => true,
        };
    }
    for tasks in all_tasks
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
    {
        for (_, task) in tasks.lock().unwrap_or_else(PoisonError::into_inner).drain() {
            task.abort();
        }
    }
    drop(control);
    cookie_sync.stop();
    runtime.shutdown_timeout(Duration::from_secs(1));
}

/// One client connection: the control connection (unlocked) or a
/// renderer connection (locked).
struct Connection {
    runtime: tokio::runtime::Handle,
    ctx: Arc<FetchContext>,
    tasks: Tasks,
    flows: Flows,
    sockets: Sockets,
    sender: Sender<FromNetwork>,
    lock: Option<crate::site_lock::BoundLock>,
    /// Cookie snapshots are on (shared by all connections).
    cookies_enabled: Arc<std::sync::atomic::AtomicBool>,
    /// Bytes moved by every connection (shared) and by this one.
    traffic: Arc<Traffic>,
    counters: Arc<Counters>,
    /// This connection's id (0: the control connection).
    id: ConnectionId,
    /// The observed connections (shared; see [`ToNetwork::Observe`]).
    observed: Observed,
    /// The control connection, where observations go.
    control: Sender<FromNetwork>,
    /// WebRTC peer connections (see `crate::rtc`).
    #[cfg_attr(not(feature = "webrtc"), allow(dead_code))]
    rtc: RtcPeers,
}

/// What handling one message decided.
enum Next {
    Continue,
    Stop,
    /// The peer broke its site lock.
    Violation(String),
}

impl Connection {
    /// Handles a message on the control connection; returns `false` to
    /// stop the service.
    fn handle_control(&self, msg: ToNetwork, all_tasks: &Arc<Mutex<Vec<Tasks>>>) -> bool {
        match &msg {
            ToNetwork::LoadCookies(_)
            | ToNetwork::ClearCookies { .. }
            | ToNetwork::FlushCookies => {
                if msg.validate().is_ok() {
                    crate::cookie_sync::handle(&self.ctx, &self.sender, &self.cookies_enabled, msg);
                }
                return true;
            }
            // The HTTP cache (see `crate::http_cache`).
            ToNetwork::EnableHttpCache {
                persistent,
                memory_bytes,
            } => {
                self.ctx.http_cache.enable(*persistent, *memory_bytes);
                return true;
            }
            ToNetwork::ClearHttpCache { since_ms } => {
                self.ctx.http_cache.clear(*since_ms);
                return true;
            }
            ToNetwork::Trace(control) => {
                for chunk in rustomium_base::trace::handle_control(*control) {
                    if let Ok(bytes) = rustomium_ipc::wire::encode(&chunk) {
                        let _ = self.sender.send(FromNetwork::Trace(bytes));
                    }
                }
                return true;
            }
            ToNetwork::SetMediaAccess { origins } => {
                if msg.validate().is_ok() {
                    #[cfg(feature = "webrtc")]
                    crate::rtc::set_media_access(origins.clone());
                    #[cfg(not(feature = "webrtc"))]
                    let _ = origins;
                }
                return true;
            }
            ToNetwork::SetHttpAuth {
                origin,
                realm,
                username,
                password,
            } => {
                if msg.validate().is_ok() {
                    self.ctx
                        .auth
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .set(origin, realm, username, password);
                }
                return true;
            }
            ToNetwork::ClearHttpAuth => {
                self.ctx
                    .auth
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clear();
                return true;
            }
            ToNetwork::HttpCacheEntry { .. } => {
                if msg.validate().is_ok()
                    && let ToNetwork::HttpCacheEntry { id, entry } = msg
                {
                    self.ctx.http_cache.answer(id, entry.map(|e| *e));
                }
                return true;
            }
            ToNetwork::GetTraffic => {
                let _ = self
                    .sender
                    .send(FromNetwork::Traffic(self.traffic.report()));
                return true;
            }
            ToNetwork::Observe(list) => {
                if msg.validate().is_ok() {
                    *self
                        .observed
                        .write()
                        .unwrap_or_else(PoisonError::into_inner) =
                        list.iter().map(|o| (o.connection, o.clone())).collect();
                }
                return true;
            }
            _ => {}
        }
        if let ToNetwork::Connect {
            connection,
            lock,
            top_level,
            link,
        } = msg
        {
            let bound = crate::site_lock::BoundLock { lock, top_level };
            if bound.validate().is_ok() {
                self.open_connection(connection, bound, link, all_tasks);
            }
            return true;
        }
        matches!(self.handle(msg), Next::Continue)
    }

    fn open_connection(
        &self,
        connection: ConnectionId,
        lock: crate::site_lock::BoundLock,
        link: rustomium_ipc::os::TransferToken,
        all_tasks: &Arc<Mutex<Vec<Tasks>>>,
    ) {
        let control = self.sender.clone();
        let closed = move |violation: Option<String>| {
            let _ = control.send(FromNetwork::ConnectionClosed {
                connection,
                violation,
            });
        };
        let Ok(endpoint) =
            LinkEnd::claim(link).and_then(|l| l.into_endpoint::<FromNetwork, ToNetwork>())
        else {
            closed(Some("cannot adopt the connection".into()));
            return;
        };
        let conn = Connection {
            runtime: self.runtime.clone(),
            ctx: self.ctx.clone(),
            tasks: Tasks::default(),
            flows: Flows::default(),
            sockets: Sockets::default(),
            sender: endpoint.sender,
            lock: Some(lock),
            cookies_enabled: self.cookies_enabled.clone(),
            counters: self.traffic.open(connection),
            traffic: self.traffic.clone(),
            id: connection,
            observed: self.observed.clone(),
            rtc: RtcPeers::default(),
            control: self.sender.clone(),
        };
        all_tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(conn.tasks.clone());
        let receiver = endpoint.receiver;
        // If the thread cannot start, the connection is dropped (closed).
        let _ = std::thread::Builder::new()
            .name("rustomium-net-connection".into())
            .spawn(move || {
                let traffic = conn.traffic.clone();
                let violation = conn.serve(&receiver);
                traffic.close(connection);
                closed(violation);
            });
    }

    /// Serves a renderer connection until it closes; returns the violation
    /// that ended it, if any.
    fn serve(self, receiver: &Receiver<ToNetwork>) -> Option<String> {
        let violation = loop {
            match receiver.recv() {
                Ok(msg) => match self.handle(msg) {
                    Next::Continue => {}
                    Next::Stop => break None,
                    Next::Violation(v) => break Some(v),
                },
                Err(RecvError::Disconnected) => break None,
                // A renderer that sends undecodable bytes is broken or hostile.
                Err(e) => break Some(format!("undecodable message: {e}")),
            }
        };
        for (_, task) in self
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
        {
            task.abort();
        }
        violation
    }

    /// Whether this connection's requests are reported.
    fn is_observed(&self) -> bool {
        self.observed
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&self.id)
    }

    /// The observer of a request of this connection, if it is observed;
    /// applies the observer's cache bypass and extra headers to `request`.
    fn observer(&self, id: RequestId, request: &mut FetchRequest) -> Option<RequestObserver> {
        let observed = self
            .observed
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&self.id)
            .cloned()?;
        if observed.bypass_cache {
            request.cache = crate::http_cache::CacheMode::NoStore;
        }
        for (name, value) in observed.extra_headers.iter() {
            request.headers.set(name, value.to_vec());
        }
        let body = request
            .body
            .as_ref()
            .map(|b| b[..b.len().min(MAX_OBSERVED_REQUEST_BODY)].to_vec());
        Some(RequestObserver {
            control: self.control.clone(),
            connection: self.id,
            request: id,
            initial: Some(Observation::Request {
                url: request.url.clone(),
                method: request.method.clone(),
                headers: request.headers.clone(),
                body: body.clone(),
                destination: request.destination,
            }),
            body,
            destination: request.destination,
            remote: None,
            raw: None,
            body_bytes: 0,
        })
    }

    /// The URL of a script cookie access, if this connection may access
    /// its cookies: on a renderer connection only URLs of the locked site
    /// (the same first-party rule as for requests, so a renderer cannot
    /// read or write another site's cookies and third-party documents get
    /// none). `HttpOnly`, `Secure` and prefix rules are the jar's.
    fn script_cookie_url(
        &self,
        url: &str,
    ) -> Option<(rustomium_url::Url, crate::cookies::CookieContext)> {
        let u = rustomium_url::Url::parse(url).ok()?;
        let ctx = match &self.lock {
            Some(lock) => lock.cookie_context(&u)?,
            None => crate::cookies::CookieContext::default(),
        };
        Some((u, ctx))
    }

    /// Handles one message.
    fn handle(&self, msg: ToNetwork) -> Next {
        if let Err(e) = msg.validate() {
            if let ToNetwork::Fetch { id, .. } = msg {
                let _ = self.sender.send(FromNetwork::Failed {
                    id,
                    error: NetError::InvalidRequest(e.reason().to_owned()),
                });
            }
            return Next::Continue;
        }
        match msg {
            // Only honoured as the first message (see `ToNetwork::Configure`).
            ToNetwork::Configure(_) => Next::Continue,
            ToNetwork::Connect { .. } => match self.lock {
                // Renderers cannot open connections.
                Some(_) => Next::Violation("Connect on a renderer connection".into()),
                None => Next::Continue,
            },
            ToNetwork::Fetch { id, mut request } => {
                if let Some(lock) = &self.lock
                    && let Err(violation) = lock.apply(&mut request)
                {
                    let _ = self.sender.send(FromNetwork::Failed {
                        id,
                        error: NetError::InvalidRequest(violation.clone()),
                    });
                    return Next::Violation(violation);
                }
                let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
                if tasks.contains_key(&id) {
                    let _ = self.sender.send(FromNetwork::Failed {
                        id,
                        error: NetError::InvalidRequest("request id already in use".into()),
                    });
                    return Next::Continue;
                }
                let ctx = self.ctx.clone();
                let sender = self.sender.clone();
                let task_list = self.tasks.clone();
                let lock = self.lock.clone();
                let (traffic, counters) = (self.traffic.clone(), self.counters.clone());
                let sent = request.body.as_ref().map_or(0, |b| b.len() as u64);
                traffic.add(&counters, 0, sent);
                let gate = request.credit.map(|c| Arc::new(FlowGate::new(c)));
                let flows = self.flows.clone();
                if let Some(gate) = &gate {
                    flows
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(id, gate.clone());
                }
                // The task removes itself when done. It cannot do so before it
                // is inserted below because we hold the lock until then.
                let traced = rustomium_base::trace::enabled().then(|| {
                    static NEXT: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(1);
                    let trace_id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    rustomium_base::trace::async_begin(
                        rustomium_base::trace::Category::Net,
                        "Request",
                        trace_id,
                        rustomium_base::trace_args![
                            ("url", rustomium_base::trace::short(&request.url, 2048)),
                            ("method", request.method.clone()),
                        ],
                    );
                    trace_id
                });
                let observer = self.observer(id, &mut request);
                let task = self.runtime.spawn(async move {
                    let events = sender.clone();
                    let mut observer = observer;
                    let mut emit = |event: Event| {
                        if let Some(o) = observer.as_mut() {
                            o.event(&event);
                        }
                        let msg = match event {
                            Event::Head(head) => FromNetwork::Head {
                                id,
                                head: Box::new(head),
                            },
                            Event::Body(chunk) => {
                                traffic.add(&counters, chunk.len() as u64, 0);
                                FromNetwork::Body { id, chunk }
                            }
                            Event::Timing(timing) => FromNetwork::Timing { id, timing },
                            Event::CspViolation { policies, form } => {
                                FromNetwork::CspViolation { id, policies, form }
                            }
                            Event::Sent { .. } | Event::Remote(_) | Event::Raw { .. } => {
                                return true;
                            }
                        };
                        events.send(msg).is_ok()
                    };
                    let result =
                        crate::flow::scope(gate, fetch(&ctx, *request, lock.as_ref(), &mut emit))
                            .await;
                    if let Some(o) = observer.as_mut() {
                        o.finish(&result);
                    }
                    flows
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&id);
                    let still_running = task_list
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&id)
                        .is_some();
                    if let Some(trace_id) = traced {
                        rustomium_base::trace::async_end(
                            rustomium_base::trace::Category::Net,
                            "Request",
                            trace_id,
                            rustomium_base::trace_args![("ok", result.is_ok())],
                        );
                    }
                    if still_running {
                        let _ = sender.send(match result {
                            Ok(()) => FromNetwork::Done { id },
                            Err(error) => FromNetwork::Failed { id, error },
                        });
                    }
                });
                tasks.insert(id, task.abort_handle());
                Next::Continue
            }
            ToNetwork::Credit { id, bytes } => {
                let gate = self
                    .flows
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&id)
                    .cloned();
                if let Some(gate) = gate {
                    gate.grant(bytes);
                }
                Next::Continue
            }
            ToNetwork::Cancel { id } => {
                self.flows
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
                let socket = self
                    .sockets
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
                if socket.is_some() {
                    // An aborted socket ends without a report.
                    let task = self
                        .tasks
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&id);
                    if let Some(task) = task {
                        task.abort();
                    }
                    return Next::Continue;
                }
                let task = self
                    .tasks
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
                if let Some(task) = task {
                    task.abort();
                    let _ = self.sender.send(FromNetwork::Failed {
                        id,
                        error: NetError::Cancelled,
                    });
                    if self.is_observed() {
                        let _ = self.control.send(FromNetwork::Observed {
                            connection: self.id,
                            request: id,
                            event: Box::new(Observation::Failed {
                                error: NetError::Cancelled,
                            }),
                        });
                    }
                }
                Next::Continue
            }
            ToNetwork::Shutdown => Next::Stop,
            ToNetwork::Rtc { id, command } => self.rtc_command(id, *command),
            ToNetwork::WebSocketOpen { id, request } => self.open_websocket(id, *request),
            ToNetwork::WebSocketSend { id, message } => {
                self.websocket_command(id, message.len() as u64, |queued| {
                    if queued > crate::websocket::MAX_SEND_QUEUE {
                        socket_command_fail("the WebSocket send buffer is full")
                    } else {
                        socket_command_send(message)
                    }
                });
                Next::Continue
            }
            ToNetwork::WebSocketClose { id, code, reason } => {
                self.websocket_command(id, 0, |_| socket_command_close(code, reason));
                Next::Continue
            }
            ToNetwork::LoadCookies(_)
            | ToNetwork::ClearCookies { .. }
            | ToNetwork::FlushCookies => match self.lock {
                Some(_) => Next::Violation("cookie management on a renderer connection".into()),
                None => Next::Continue,
            },
            ToNetwork::GetScriptCookies { id, url } => {
                let cookies = self
                    .script_cookie_url(&url)
                    .map_or_else(Vec::new, |(u, ctx)| {
                        self.ctx
                            .cookies
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .script_cookies_in(&u, std::time::SystemTime::now(), &ctx)
                    });
                let _ = self.sender.send(FromNetwork::ScriptCookies { id, cookies });
                Next::Continue
            }
            ToNetwork::SetScriptCookie { url, cookie } => {
                if let Some((u, ctx)) = self.script_cookie_url(&url) {
                    self.ctx
                        .cookies
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .set_cookie_in(
                            &u,
                            &cookie,
                            crate::cookies::CookieSource::Script,
                            std::time::SystemTime::now(),
                            &ctx,
                        );
                }
                Next::Continue
            }
            ToNetwork::EnableHttpCache { .. }
            | ToNetwork::ClearHttpCache { .. }
            | ToNetwork::HttpCacheEntry { .. } => match self.lock {
                Some(_) => Next::Violation("cache management on a renderer connection".into()),
                None => Next::Continue,
            },
            ToNetwork::Trace(_) => match self.lock {
                Some(_) => Next::Violation("tracing on a renderer connection".into()),
                None => Next::Continue,
            },
            ToNetwork::SetMediaAccess { .. } => match self.lock {
                Some(_) => Next::Violation("media access on a renderer connection".into()),
                None => Next::Continue,
            },
            ToNetwork::SetHttpAuth { .. } | ToNetwork::ClearHttpAuth => match self.lock {
                Some(_) => Next::Violation("HTTP credentials on a renderer connection".into()),
                None => Next::Continue,
            },
            ToNetwork::GetTraffic => match self.lock {
                Some(_) => Next::Violation("traffic report on a renderer connection".into()),
                None => Next::Continue,
            },
            ToNetwork::Observe(_) => match self.lock {
                Some(_) => Next::Violation("observing requests on a renderer connection".into()),
                None => Next::Continue,
            },
            ToNetwork::SchemeResponse { id, response } => match self.lock {
                // Only the embedder (control connection) answers.
                Some(_) => Next::Violation("SchemeResponse on a renderer connection".into()),
                None => {
                    self.ctx.schemes.answer(id, response);
                    Next::Continue
                }
            },
        }
    }
}

#[cfg(feature = "http")]
type SocketCommand = crate::websocket::Command;
#[cfg(not(feature = "http"))]
type SocketCommand = ();

#[cfg(feature = "http")]
fn socket_command_send(m: crate::protocol::WebSocketMessage) -> SocketCommand {
    crate::websocket::Command::Send(m)
}
#[cfg(feature = "http")]
fn socket_command_close(code: Option<u16>, reason: String) -> SocketCommand {
    crate::websocket::Command::Close { code, reason }
}
#[cfg(feature = "http")]
fn socket_command_fail(reason: &str) -> SocketCommand {
    crate::websocket::Command::Fail(reason.to_owned())
}
#[cfg(not(feature = "http"))]
fn socket_command_send(_m: crate::protocol::WebSocketMessage) -> SocketCommand {}
#[cfg(not(feature = "http"))]
fn socket_command_close(_code: Option<u16>, _reason: String) -> SocketCommand {}
#[cfg(not(feature = "http"))]
fn socket_command_fail(_reason: &str) -> SocketCommand {}

impl Connection {
    /// Gives a running socket a command (`make` sees the bytes queued
    /// including `add`). Unknown sockets are ignored (they ended).
    fn websocket_command(&self, id: RequestId, add: u64, make: impl FnOnce(u64) -> SocketCommand) {
        let sockets = self.sockets.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(socket) = sockets.get(&id) else {
            return;
        };
        let queued = socket.queued.fetch_add(add, Ordering::AcqRel) + add;
        #[cfg(feature = "http")]
        let _ = socket.commands.send(make(queued));
        #[cfg(not(feature = "http"))]
        make(queued);
    }

    fn websocket_closed(&self, id: RequestId, error: String) {
        let _ = self.sender.send(FromNetwork::WebSocketClosed {
            id,
            code: 1006,
            reason: String::new(),
            clean: false,
            error: Some(error),
        });
    }

    /// Starts a WebSocket (see [`crate::websocket`]).
    fn open_websocket(
        &self,
        id: RequestId,
        mut request: crate::protocol::WebSocketRequest,
    ) -> Next {
        if let Some(lock) = &self.lock {
            match &request.origin {
                Some(origin) if !lock.allows_origin(origin) => {
                    let violation = format!(
                        "claimed origin {origin} is outside the renderer's site lock {}",
                        lock.lock
                    );
                    self.websocket_closed(id, violation.clone());
                    return Next::Violation(violation);
                }
                Some(_) => {}
                None => request.origin = Some("null".into()),
            }
        }
        #[cfg_attr(not(feature = "http"), allow(unused_mut))]
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        #[cfg_attr(not(feature = "http"), allow(unused_mut))]
        let mut sockets = self.sockets.lock().unwrap_or_else(PoisonError::into_inner);
        if tasks.contains_key(&id) || sockets.contains_key(&id) {
            drop((tasks, sockets));
            self.websocket_closed(id, "request id already in use".into());
            return Next::Continue;
        }
        if sockets.len() >= crate::websocket::MAX_SOCKETS_PER_CONNECTION {
            drop((tasks, sockets));
            self.websocket_closed(id, "too many WebSocket connections".into());
            return Next::Continue;
        }
        #[cfg(not(feature = "http"))]
        {
            drop((tasks, sockets));
            self.websocket_closed(id, "WebSockets need the `http` feature".into());
            Next::Continue
        }
        #[cfg(feature = "http")]
        {
            use crate::websocket::Event as WsEvent;
            let (commands, receiver) = tokio::sync::mpsc::unbounded_channel();
            let queued = Arc::new(AtomicU64::new(0));
            sockets.insert(
                id,
                Socket {
                    commands,
                    queued: queued.clone(),
                },
            );
            let gate = Arc::new(FlowGate::new(crate::websocket::RECEIVE_WINDOW));
            self.flows
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(id, gate.clone());
            let ctx = self.ctx.clone();
            let sender = self.sender.clone();
            let lock = self.lock.clone();
            let (traffic, counters) = (self.traffic.clone(), self.counters.clone());
            let (task_list, socket_list, flows) =
                (self.tasks.clone(), self.sockets.clone(), self.flows.clone());
            let observer = self.is_observed().then(|| RequestObserver {
                control: self.control.clone(),
                connection: self.id,
                request: id,
                initial: None,
                body: None,
                destination: crate::protocol::Destination::Other,
                remote: None,
                raw: None,
                body_bytes: 0,
            });
            let url = request.url.clone();
            let observed = observer.is_some();
            let task = self.runtime.spawn(async move {
                let mut observer = observer;
                let mut emit = |event: WsEvent| {
                    if let Some(o) = observer.as_mut() {
                        o.websocket(&url, &event);
                    }
                    let msg = match event {
                        WsEvent::Opened {
                            protocol,
                            extensions,
                        } => FromNetwork::WebSocketOpened {
                            id,
                            protocol,
                            extensions,
                        },
                        WsEvent::Message(message) => {
                            traffic.add(&counters, message.len() as u64, 0);
                            FromNetwork::WebSocketMessage { id, message }
                        }
                        WsEvent::Sent(bytes) => {
                            traffic.add(&counters, 0, bytes);
                            FromNetwork::WebSocketSent { id, bytes }
                        }
                        WsEvent::Request(_) | WsEvent::Response { .. } | WsEvent::Frame(..) => {
                            return true;
                        }
                    };
                    sender.send(msg).is_ok()
                };
                let ended = crate::websocket::run(
                    &ctx,
                    request,
                    lock.as_ref(),
                    crate::websocket::Inputs {
                        commands: receiver,
                        queued,
                        gate,
                        observe: observed,
                    },
                    &mut emit,
                )
                .await;
                if let Some(o) = observer.as_mut() {
                    o.websocket_closed(&ended);
                }
                flows
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
                let still_open = socket_list
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id)
                    .is_some();
                task_list
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
                if still_open {
                    let _ = sender.send(FromNetwork::WebSocketClosed {
                        id,
                        code: ended.code,
                        reason: ended.reason,
                        clean: ended.clean,
                        error: ended.error,
                    });
                }
            });
            tasks.insert(id, task.abort_handle());
            Next::Continue
        }
    }
}

/// Reports one request of an observed connection to the control
/// connection (see [`ToNetwork::Observe`]).
struct RequestObserver {
    control: Sender<FromNetwork>,
    connection: ConnectionId,
    request: RequestId,
    /// The request as the client gave it, reported if no HTTP hop is sent
    /// (other schemes, the HTTP cache).
    initial: Option<Observation>,
    body: Option<Vec<u8>>,
    destination: crate::protocol::Destination,
    remote: Option<String>,
    raw: Option<(crate::headers::Headers, bool)>,
    body_bytes: usize,
}

impl RequestObserver {
    fn send(&self, event: Observation) {
        let _ = self.control.send(FromNetwork::Observed {
            connection: self.connection,
            request: self.request,
            event: Box::new(event),
        });
    }

    fn report_initial(&mut self) {
        if let Some(r) = self.initial.take() {
            self.send(r);
        }
    }

    fn event(&mut self, event: &Event) {
        match event {
            Event::Sent {
                url,
                method,
                headers,
            } => {
                // The first hop replaces the client's request; later ones
                // are redirects.
                self.initial = None;
                self.send(Observation::Request {
                    url: url.clone(),
                    method: method.clone(),
                    headers: headers.clone(),
                    body: self.body.clone(),
                    destination: self.destination,
                });
            }
            Event::Remote(addr) => self.remote = Some(addr.clone()),
            Event::CspViolation { .. } | Event::Timing(_) => {}
            Event::Raw {
                headers,
                from_cache,
            } => self.raw = Some((headers.clone(), *from_cache)),
            Event::Head(head) => {
                self.report_initial();
                let mut head = head.clone();
                let mut from_cache = false;
                if let Some((headers, cached)) = self.raw.take() {
                    head.headers = headers;
                    from_cache = cached;
                }
                self.send(Observation::Response {
                    head: Box::new(head),
                    remote: if from_cache {
                        None
                    } else {
                        self.remote.clone()
                    },
                    from_cache,
                });
            }
            Event::Body(chunk) => {
                let keep = self.body_bytes + chunk.len() <= MAX_OBSERVED_BODY;
                self.body_bytes += chunk.len();
                self.send(Observation::Body {
                    len: chunk.len() as u64,
                    data: keep.then(|| chunk.clone()),
                });
            }
        }
    }

    /// Reports a WebSocket's progress.
    #[cfg(feature = "http")]
    fn websocket(&mut self, url: &str, event: &crate::websocket::Event) {
        use crate::websocket::Event as WsEvent;
        match event {
            WsEvent::Request(headers) => self.send(Observation::Request {
                url: url.to_owned(),
                method: "GET".into(),
                headers: headers.clone(),
                body: None,
                destination: self.destination,
            }),
            WsEvent::Response { status, headers } => {
                self.send(Observation::Response {
                    head: Box::new(crate::protocol::ResponseHead {
                        url_list: vec![url.to_owned()],
                        status: *status,
                        status_text: if *status == 101 {
                            "Switching Protocols".into()
                        } else {
                            String::new()
                        },
                        headers: headers.clone(),
                        http_version: "HTTP/1.1".into(),
                        response_type: crate::protocol::ResponseType::Basic,
                        timing: Box::default(),
                    }),
                    remote: None,
                    from_cache: false,
                });
            }
            WsEvent::Frame(opcode, sent, data) => self.send(Observation::WebSocketFrame {
                sent: *sent,
                opcode: *opcode,
                data: data.clone(),
            }),
            WsEvent::Opened { .. } | WsEvent::Message(_) | WsEvent::Sent(_) => {}
        }
    }

    /// Reports the end of a WebSocket.
    #[cfg(feature = "http")]
    fn websocket_closed(&mut self, ended: &crate::websocket::Ended) {
        self.send(match &ended.error {
            None => Observation::Done,
            Some(e) => Observation::Failed {
                error: NetError::Http(e.clone()),
            },
        });
    }

    fn finish(&mut self, result: &Result<(), NetError>) {
        self.report_initial();
        self.send(match result {
            Ok(()) => Observation::Done,
            Err(error) => Observation::Failed {
                error: error.clone(),
            },
        });
    }
}

#[cfg(feature = "webrtc")]
type RtcPeers = crate::rtc::Peers;
#[cfg(not(feature = "webrtc"))]
type RtcPeers = ();

impl Connection {
    /// A command for a peer connection (see [`crate::rtc`]).
    fn rtc_command(
        &self,
        id: crate::rtc_protocol::RtcId,
        command: crate::rtc_protocol::RtcCommand,
    ) -> Next {
        #[cfg(feature = "webrtc")]
        {
            let (traffic, counters) = (self.traffic.clone(), self.counters.clone());
            let env = crate::rtc::Env {
                sender: self.sender.clone(),
                account: Arc::new(move |rx, tx| traffic.add(&counters, rx, tx)),
                runtime: self.runtime.clone(),
            };
            match self.rtc.command(&env, self.lock.as_ref(), id, command) {
                Ok(()) => Next::Continue,
                Err(v) => Next::Violation(v),
            }
        }
        #[cfg(not(feature = "webrtc"))]
        {
            if matches!(command, crate::rtc_protocol::RtcCommand::Create(_)) {
                let _ = self.sender.send(FromNetwork::Rtc {
                    id,
                    event: Box::new(crate::rtc_protocol::RtcEvent::Closed {
                        error: Some("WebRTC needs the `webrtc` feature".into()),
                    }),
                });
            }
            Next::Continue
        }
    }
}
