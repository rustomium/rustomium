//! Clients of the storage service: the browser's [`StorageHandle`]
//! (control connection), a renderer's [`StorageClient`] (site-locked
//! connection) and [`LocalBackend`] (an in-process store for tools and
//! conformance runs).

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;

use rustomium_ipc::os::{LinkEnd, Transferer};
use rustomium_ipc::{
    ChildExit, ChildProcess, Endpoint, LaunchError, ProcessKind, ProcessLauncher, Receiver,
    RecvError, Sender, ThreadLauncher, Validate,
};
use rustomium_net::SiteLock;

use crate::core::{Config, Core};
use crate::protocol::{
    Call, ConnectionId, Event, FromStorage, Post, Reply, StorageBackend, ToStorage,
};
use crate::service::storage_service_main;

/// How long a synchronous call waits for the service.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Called when a connection closes, with the violation that closed it.
pub type ConnectionWatcher = Box<dyn FnOnce(Option<String>) + Send>;
/// Called (on the dispatcher thread) when events arrive.
pub type EventWaker = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct Routes {
    pending: HashMap<u64, mpsc::Sender<Reply>>,
    events: VecDeque<Event>,
    closed: bool,
    waker: Option<EventWaker>,
    watchers: HashMap<ConnectionId, ConnectionWatcher>,
    closed_conns: HashMap<ConnectionId, Option<String>>,
}

type Shared = Arc<Mutex<Routes>>;

fn dispatch(receiver: &Receiver<FromStorage>, routes: &Shared, trusted: bool) {
    loop {
        let msg = match receiver.recv() {
            Ok(m) => m,
            Err(RecvError::Disconnected) => break,
            Err(_) => continue,
        };
        let mut r = routes.lock().unwrap_or_else(PoisonError::into_inner);
        match msg {
            FromStorage::Reply { id, reply } => {
                if let Some(tx) = r.pending.remove(&id) {
                    let _ = tx.send(reply);
                }
            }
            FromStorage::Event(e) => {
                // Bound the queue: a renderer that never reads must not
                // grow without limit.
                if r.events.len() < 100_000 {
                    r.events.push_back(e);
                }
                if let Some(w) = r.waker.clone() {
                    drop(r);
                    w();
                }
            }
            FromStorage::ConnectionClosed {
                connection,
                violation,
            } if trusted => match r.watchers.remove(&connection) {
                Some(w) => {
                    drop(r);
                    w(violation);
                }
                None => {
                    r.closed_conns.insert(connection, violation);
                }
            },
            FromStorage::ConnectionClosed { .. } => {}
        }
    }
    let mut r = routes.lock().unwrap_or_else(PoisonError::into_inner);
    r.closed = true;
    r.pending.clear();
}

struct Inner {
    sender: Sender<ToStorage>,
    routes: Shared,
    next_id: AtomicU64,
    transferer: Option<Transferer>,
    next_conn: AtomicU64,
    child: Mutex<Option<std::thread::JoinHandle<ChildExit>>>,
}

impl Inner {
    fn call(&self, call: Call) -> Reply {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        {
            let mut r = self.routes.lock().unwrap_or_else(PoisonError::into_inner);
            if r.closed {
                return Reply::Error("UnknownError".into(), "The storage service is gone.".into());
            }
            r.pending.insert(id, tx);
        }
        if self.sender.send(ToStorage::Call { id, call }).is_err() {
            return Reply::Error("UnknownError".into(), "The storage service is gone.".into());
        }
        rx.recv_timeout(CALL_TIMEOUT).unwrap_or_else(|_| {
            Reply::Error(
                "UnknownError".into(),
                "The storage service did not answer.".into(),
            )
        })
    }

    fn post(&self, post: Post) {
        let _ = self.sender.send(ToStorage::Post(post));
    }

    fn poll(&self) -> Option<Event> {
        self.routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .events
            .pop_front()
    }
}

/// The browser's connection to the storage service. Cheap to clone.
#[derive(Clone)]
pub struct StorageHandle {
    inner: Arc<Inner>,
}

impl fmt::Debug for StorageHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StorageHandle").finish_non_exhaustive()
    }
}

impl StorageHandle {
    /// Launches a storage service with `launcher` for `config`.
    pub fn launch(
        launcher: &impl ProcessLauncher,
        config: Config,
    ) -> Result<StorageHandle, LaunchError> {
        let child = launcher
            .launch::<ToStorage, FromStorage>(ProcessKind::Storage, storage_service_main)?;
        child
            .endpoint
            .sender
            .send(ToStorage::Configure {
                dir: config.dir.map(|d| d.to_string_lossy().into_owned()),
                quota: config.quota,
            })
            .map_err(|e| LaunchError::new(e.to_string()))?;
        let sender = child.endpoint.sender.clone();
        let transferer = child.transferer().clone();
        let routes: Shared = Arc::default();
        let r = routes.clone();
        let thread = std::thread::Builder::new()
            .name("rustomium-storage-client".into())
            .spawn(move || {
                let child: ChildProcess<ToStorage, FromStorage> = child;
                dispatch(&child.endpoint.receiver, &r, true);
                child.join()
            })
            .map_err(|e| LaunchError::new(e.to_string()))?;
        Ok(StorageHandle {
            inner: Arc::new(Inner {
                sender,
                routes,
                next_id: AtomicU64::new(1),
                transferer: Some(transferer),
                next_conn: AtomicU64::new(1),
                child: Mutex::new(Some(thread)),
            }),
        })
    }

    /// Launches a service on a thread of this process.
    pub fn launch_in_process(config: Config) -> Result<StorageHandle, LaunchError> {
        StorageHandle::launch(&ThreadLauncher::default(), config)
    }

    /// Runs a browser request (clearing data, usage, session namespaces).
    pub fn call(&self, call: Call) -> Reply {
        self.inner.call(call)
    }

    /// Whether the service is still running.
    pub fn is_alive(&self) -> bool {
        !self
            .inner
            .routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed
    }

    fn connect_with(
        &self,
        lock: SiteLock,
        top_level: Option<SiteLock>,
        session: u64,
        os: bool,
        broker: Option<Transferer>,
    ) -> io::Result<(ConnectionId, LinkEnd)> {
        let transferer = self.inner.transferer.as_ref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::Unsupported, "not a control connection")
        })?;
        let (service_end, client_end) = if os || transferer.is_os() {
            rustomium_ipc::os::os_link()?
        } else {
            rustomium_ipc::os::local_link()
        };
        let link = transferer.link(service_end)?;
        let connection = ConnectionId(self.inner.next_conn.fetch_add(1, Ordering::Relaxed));
        self.inner
            .sender
            .send(ToStorage::Connect {
                connection,
                lock,
                top_level,
                session,
                link,
                broker: broker.map_or(0, crate::service::register_broker),
            })
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "storage service gone"))?;
        Ok((connection, client_end))
    }

    /// Opens a connection bound to `lock` with session namespace `session`
    /// and returns the other end, to be moved into a renderer process.
    pub fn connect_link(
        &self,
        lock: SiteLock,
        session: u64,
    ) -> io::Result<(ConnectionId, LinkEnd)> {
        self.connect_with(lock, None, session, true, None)
    }

    /// [`StorageHandle::connect_link`] (partitioned by `top_level` for an
    /// out-of-process iframe) for a renderer the service may hand open
    /// files through `broker` (its process's transferer): synchronous
    /// access handles then read and write directly (see [`crate::fs`]).
    pub fn connect_link_brokered(
        &self,
        lock: SiteLock,
        top_level: Option<SiteLock>,
        session: u64,
        broker: Transferer,
    ) -> io::Result<(ConnectionId, LinkEnd)> {
        let top = top_level.filter(|t| *t != lock);
        self.connect_with(lock, top, session, true, Some(broker))
    }

    /// [`StorageHandle::connect_link`] for an out-of-process iframe: its
    /// origins are keyed by the tab's top-level site `top_level` (D-26).
    pub fn connect_link_partitioned(
        &self,
        lock: SiteLock,
        top_level: SiteLock,
        session: u64,
    ) -> io::Result<(ConnectionId, LinkEnd)> {
        let top = (top_level != lock).then_some(top_level);
        self.connect_with(lock, top, session, true, None)
    }

    /// [`StorageHandle::connect`] for an out-of-process iframe (see
    /// [`StorageHandle::connect_link_partitioned`]).
    pub fn connect_partitioned(
        &self,
        lock: SiteLock,
        top_level: SiteLock,
        session: u64,
    ) -> io::Result<(ConnectionId, StorageClient)> {
        let top = (top_level != lock).then_some(top_level);
        let (id, end) =
            self.connect_with(lock.clone(), top, session, false, Some(Transferer::local()))?;
        Ok((
            id,
            StorageClient::from_endpoint(end.into_endpoint()?, lock)?,
        ))
    }

    /// Opens a connection and returns a client for it in this process.
    pub fn connect(
        &self,
        lock: SiteLock,
        session: u64,
    ) -> io::Result<(ConnectionId, StorageClient)> {
        let (id, end) = self.connect_with(
            lock.clone(),
            None,
            session,
            false,
            Some(Transferer::local()),
        )?;
        Ok((
            id,
            StorageClient::from_endpoint(end.into_endpoint()?, lock)?,
        ))
    }

    /// Calls `watcher` once when connection `id` closes.
    pub fn watch_connection(&self, id: ConnectionId, watcher: ConnectionWatcher) {
        let mut r = self
            .inner
            .routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match r.closed_conns.remove(&id) {
            Some(v) => {
                drop(r);
                watcher(v);
            }
            None => {
                r.watchers.insert(id, watcher);
            }
        }
    }

    /// Stops the service and waits for it (pending writes are committed).
    pub fn shutdown(&self) {
        let _ = self.inner.sender.send(ToStorage::Shutdown);
        let thread = self
            .inner
            .child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(t) = thread {
            let _ = t.join();
        }
    }
}

/// A renderer's connection to the storage service.
#[derive(Clone)]
pub struct StorageClient {
    inner: Arc<Inner>,
    lock: SiteLock,
}

impl fmt::Debug for StorageClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StorageClient")
            .field("lock", &self.lock)
            .finish_non_exhaustive()
    }
}

impl StorageClient {
    /// A client on a site-locked connection received from the browser.
    pub fn from_endpoint(
        endpoint: Endpoint<ToStorage, FromStorage>,
        lock: SiteLock,
    ) -> io::Result<StorageClient> {
        let Endpoint { sender, receiver } = endpoint;
        let routes: Shared = Arc::default();
        let r = routes.clone();
        std::thread::Builder::new()
            .name("rustomium-storage-client".into())
            .spawn(move || {
                dispatch(&receiver, &r, false);
            })?;
        Ok(StorageClient {
            inner: Arc::new(Inner {
                sender,
                routes,
                next_id: AtomicU64::new(1),
                transferer: None,
                next_conn: AtomicU64::new(1),
                child: Mutex::new(None),
            }),
            lock,
        })
    }

    /// Sets the function called when events arrive (wakes the renderer).
    pub fn set_waker(&self, waker: Option<EventWaker>) {
        self.inner
            .routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .waker = waker;
    }

    /// The connection's site lock.
    pub fn site_lock(&self) -> &SiteLock {
        &self.lock
    }
}

impl StorageBackend for StorageClient {
    fn call(&self, call: Call) -> Reply {
        if call.validate().is_err() {
            return Reply::Error("DataError".into(), "The request is too large.".into());
        }
        self.inner.call(call)
    }

    fn post(&self, post: Post) {
        self.inner.post(post);
    }

    fn poll_event(&self) -> Option<Event> {
        self.inner.poll()
    }

    fn allows(&self, origin: &str) -> bool {
        origin != "null" && self.lock.allows_origin(origin)
    }
}

/// An in-process store with a single trusted client: conformance runs and
/// tools (every origin is allowed). Events are queued for
/// [`StorageBackend::poll_event`].
pub struct LocalBackend {
    core: Mutex<Core>,
    events: Arc<Mutex<VecDeque<Event>>>,
    /// Removed when the backend is dropped (temporary profiles).
    temp_dir: Option<std::path::PathBuf>,
}

impl fmt::Debug for LocalBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalBackend")
            .field("temp_dir", &self.temp_dir)
            .finish_non_exhaustive()
    }
}

impl LocalBackend {
    /// A backend storing data as `config` says.
    pub fn new(config: Config) -> LocalBackend {
        let events: Arc<Mutex<VecDeque<Event>>> = Arc::default();
        let mut core = Core::new(config);
        let e = events.clone();
        core.add_client(
            1,
            None,
            1,
            Arc::new(move |ev| {
                e.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push_back(ev);
            }),
        );
        // Access handles get the file itself (an in-process transfer).
        core.set_broker(1, Transferer::local());
        LocalBackend {
            core: Mutex::new(core),
            events,
            temp_dir: None,
        }
    }

    /// A backend in a fresh temporary directory, deleted on drop.
    pub fn temporary() -> io::Result<LocalBackend> {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rustomium-profile-{}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed),
            crate::db::now_ms()
        ));
        std::fs::create_dir_all(&dir)?;
        let mut b = LocalBackend::new(Config::new(Some(dir.join("Site Storage"))));
        b.temp_dir = Some(dir);
        Ok(b)
    }
}

impl Drop for LocalBackend {
    fn drop(&mut self) {
        if let Some(dir) = self.temp_dir.take() {
            // Close the databases before deleting their files.
            let core = std::mem::replace(
                &mut *self.core.lock().unwrap_or_else(PoisonError::into_inner),
                Core::new(Config::new(None)),
            );
            drop(core);
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl StorageBackend for LocalBackend {
    fn call(&self, call: Call) -> Reply {
        if let Err(e) = call.validate() {
            return Reply::Error("DataError".into(), e.reason().to_owned());
        }
        self.core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .call(1, call)
            .unwrap_or_else(|v| Reply::Error("SecurityError".into(), v.0))
    }

    fn post(&self, post: Post) {
        if post.validate().is_err() {
            return;
        }
        let _ = self
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .post(1, post);
    }

    fn poll_event(&self) -> Option<Event> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
    }

    fn allows(&self, origin: &str) -> bool {
        origin != "null"
    }
}
