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
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rustomium_ipc::os::LinkEnd;
use rustomium_ipc::{Endpoint, Receiver, RecvError, Sender, Validate};
use tokio::task::AbortHandle;

use crate::config::NetConfig;
use crate::cookies::CookieJar;
use crate::error::NetError;
use crate::fetch::{Event, FetchContext, fetch};
use crate::http::build_client;
use crate::protocol::{ConnectionId, FromNetwork, RequestId, ToNetwork};
use crate::site_lock::SiteLock;

type Tasks = Arc<Mutex<HashMap<RequestId, AbortHandle>>>;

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
    });
    let all_tasks: Arc<Mutex<Vec<Tasks>>> = Arc::default();
    let control = Connection {
        runtime: runtime.handle().clone(),
        ctx: ctx.clone(),
        tasks: Tasks::default(),
        sender: sender.clone(),
        lock: None,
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
    runtime.shutdown_timeout(Duration::from_secs(1));
}

/// One client connection: the control connection (unlocked) or a
/// renderer connection (locked).
struct Connection {
    runtime: tokio::runtime::Handle,
    ctx: Arc<FetchContext>,
    tasks: Tasks,
    sender: Sender<FromNetwork>,
    lock: Option<SiteLock>,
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
            sender: endpoint.sender,
            lock: Some(lock),
        };
        all_tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(conn.tasks.clone());
        let receiver = endpoint.receiver;
        // If the thread cannot start, the connection is dropped (closed).
        let _ = std::thread::Builder::new()
            .name("rustomium-net-connection".into())
            .spawn(move || closed(conn.serve(&receiver)));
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
                // The task removes itself when done. It cannot do so before it
                // is inserted below because we hold the lock until then.
                let task = self.runtime.spawn(async move {
                    let events = sender.clone();
                    let mut emit = move |event: Event| {
                        let msg = match event {
                            Event::Head(head) => FromNetwork::Head {
                                id,
                                head: Box::new(head),
                            },
                            Event::Body(chunk) => FromNetwork::Body { id, chunk },
                        };
                        events.send(msg).is_ok()
                    };
                    let result = fetch(&ctx, *request, lock.as_ref(), &mut emit).await;
                    let still_running = task_list
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&id)
                        .is_some();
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
            ToNetwork::Cancel { id } => {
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
