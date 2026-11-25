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
use crate::http::build_client;
use crate::protocol::{
    ConnectionId, ConnectionTraffic, FromNetwork, RequestId, ToNetwork, TrafficReport,
};
use crate::site_lock::SiteLock;

type Tasks = Arc<Mutex<HashMap<RequestId, AbortHandle>>>;
/// The flow-controlled fetches of a connection (see `crate::flow`).
type Flows = Arc<Mutex<HashMap<RequestId, Arc<FlowGate>>>>;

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
    let client = {
        let _guard = runtime.enter();
        build_client(&config)
    };
    let ctx = Arc::new(FetchContext {
        config,
        client,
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
        sender: sender.clone(),
        lock: None,
        cookies_enabled: cookie_sync.enabled.clone(),
        counters: traffic.open(ConnectionId(0)),
        traffic,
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
    sender: Sender<FromNetwork>,
    lock: Option<SiteLock>,
    /// Cookie snapshots are on (shared by all connections).
    cookies_enabled: Arc<std::sync::atomic::AtomicBool>,
    /// Bytes moved by every connection (shared) and by this one.
    traffic: Arc<Traffic>,
    counters: Arc<Counters>,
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
            _ => {}
        }
        if let ToNetwork::Connect {
            connection,
            lock,
            link,
        } = msg
        {
            if lock.validate().is_ok() {
                self.open_connection(connection, lock, link, all_tasks);
            }
            return true;
        }
        matches!(self.handle(msg), Next::Continue)
    }

    fn open_connection(
        &self,
        connection: ConnectionId,
        lock: SiteLock,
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
            sender: endpoint.sender,
            lock: Some(lock),
            cookies_enabled: self.cookies_enabled.clone(),
            counters: self.traffic.open(connection),
            traffic: self.traffic.clone(),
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

    /// The URL of a script cookie access, if this connection may access
    /// its cookies: on a renderer connection only URLs of the locked site
    /// (the same first-party rule as for requests, so a renderer cannot
    /// read or write another site's cookies and third-party documents get
    /// none). `HttpOnly`, `Secure` and prefix rules are the jar's.
    fn script_cookie_url(&self, url: &str) -> Option<rustomium_url::Url> {
        let u = rustomium_url::Url::parse(url).ok()?;
        match &self.lock {
            Some(lock) if !lock.allows_cookies_for(&u) => None,
            _ => Some(u),
        }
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
                let task = self.runtime.spawn(async move {
                    let events = sender.clone();
                    let mut emit = move |event: Event| {
                        let msg = match event {
                            Event::Head(head) => FromNetwork::Head {
                                id,
                                head: Box::new(head),
                            },
                            Event::Body(chunk) => {
                                traffic.add(&counters, chunk.len() as u64, 0);
                                FromNetwork::Body { id, chunk }
                            }
                        };
                        events.send(msg).is_ok()
                    };
                    let result =
                        crate::flow::scope(gate, fetch(&ctx, *request, lock.as_ref(), &mut emit))
                            .await;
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
                }
                Next::Continue
            }
            ToNetwork::Shutdown => Next::Stop,
            ToNetwork::LoadCookies(_)
            | ToNetwork::ClearCookies { .. }
            | ToNetwork::FlushCookies => match self.lock {
                Some(_) => Next::Violation("cookie management on a renderer connection".into()),
                None => Next::Continue,
            },
            ToNetwork::GetScriptCookies { id, url } => {
                let cookies = self.script_cookie_url(&url).map_or_else(Vec::new, |u| {
                    self.ctx
                        .cookies
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .script_cookies(&u, std::time::SystemTime::now())
                });
                let _ = self.sender.send(FromNetwork::ScriptCookies { id, cookies });
                Next::Continue
            }
            ToNetwork::SetScriptCookie { url, cookie } => {
                if let Some(u) = self.script_cookie_url(&url) {
                    self.ctx
                        .cookies
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .set_cookie(
                            &u,
                            &cookie,
                            crate::cookies::CookieSource::Script,
                            std::time::SystemTime::now(),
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
            ToNetwork::SetHttpAuth { .. } | ToNetwork::ClearHttpAuth => match self.lock {
                Some(_) => Next::Violation("HTTP credentials on a renderer connection".into()),
                None => Next::Continue,
            },
            ToNetwork::GetTraffic => match self.lock {
                Some(_) => Next::Violation("traffic report on a renderer connection".into()),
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
