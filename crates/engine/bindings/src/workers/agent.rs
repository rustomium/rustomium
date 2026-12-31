//! The cross-thread messaging fabric shared by the agents of one renderer
//! (HTML §9.4 "agent clusters", §9.4.3 message ports, §9.5
//! `BroadcastChannel`).
//!
//! Every event loop (a window's page, a dedicated, shared or service
//! worker) is an *agent* with an [`Inbox`]: a thread-safe queue of
//! [`AgentMessage`]s that its event loop drains (see
//! [`super::pump`]) and turns into tasks. A [`Cluster`] ties the agents of
//! one renderer together:
//!
//! - **Message ports** live in the cluster's port table. A port has an
//!   owner (the inbox of the agent whose realm holds the `MessagePort`
//!   object), an entangled peer and a *port message queue*: messages are
//!   kept in the table until the owner enables the queue (`start()` or
//!   setting `onmessage`) and are then pushed into the owner's inbox in
//!   order. Transferring a port ships it (no owner, queue disabled) until
//!   the receiving agent claims it while deserializing the message.
//! - **Broadcast channels** are subscriptions keyed by (origin, name);
//!   posting pushes a copy into the inbox of every other subscriber, in
//!   subscription order.
//! - **Shared workers** are registered by (origin, URL, name) so that
//!   `new SharedWorker()` connects to a running instance.
//!
//! With a [`Relay`] ([`Cluster::set_relay`]) the cluster also reaches the
//! other renderers of its site through the browser's broker: broadcast
//! channels, shared workers and ports entangled across processes (see
//! [`super::remote`]).
//!
//! Everything here is plain data behind mutexes; no JS value crosses a
//! thread (messages are [`SerializedMessage`]s).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use super::clone::SerializedMessage;
use super::remote::{self, HostRuntime, PendingShared, Relay, RelayIn, RelayOut};

/// Wakes an embedder's event loop (e.g. the renderer's main loop) when a
/// message arrives in its inbox.
pub type Waker = Arc<dyn Fn() + Send + Sync>;

/// A message port's id (unique within its cluster).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PortId(pub u64);

/// What happened to a worker, reported to the agent holding its `Worker`
/// object.
#[derive(Debug, Clone)]
pub enum WorkerEvent {
    /// `postMessage` from the worker's global scope.
    Message(SerializedMessage),
    /// A message from the worker could not be deserialized.
    MessageError,
    /// An uncaught exception in the worker (`ErrorEvent` at the `Worker`).
    Error {
        /// The error message.
        message: String,
        /// Script URL.
        filename: String,
        /// Line (1-based).
        lineno: u32,
        /// Column (1-based).
        colno: u32,
    },
    /// The worker script could not be fetched or parsed (simple `error`
    /// event at the `Worker`).
    LoadFailed,
}

/// Service worker related messages (see `super::service`).
#[derive(Debug, Clone)]
pub enum ServiceMessage {
    /// A lifecycle event for the service worker global (`install`,
    /// `activate`); its completion is reported with the token.
    Lifecycle {
        /// `install` or `activate`.
        kind: String,
        /// Completion token.
        token: u64,
    },
    /// A `fetch` event for the service worker global.
    Fetch {
        /// Completion token.
        token: u64,
        /// The request.
        request: crate::NetRequest,
        /// `FetchEvent.clientId` (empty for navigations).
        client: String,
        /// A navigation request (`request.mode == "navigate"`).
        navigate: bool,
        /// `FetchEvent.resultingClientId` (navigations).
        resulting_client: String,
        /// Navigation preload: `preloadResponse` waits for a
        /// [`ServiceMessage::Preload`] with the token.
        preload: bool,
    },
    /// The navigation preload response of the fetch event `token` (`None`:
    /// the preload failed).
    Preload {
        /// The fetch event's token.
        token: u64,
        /// The response.
        response: Option<crate::NetResponse>,
    },
    /// A message for the service worker global (`ServiceWorker.postMessage`).
    Message {
        /// The message.
        message: SerializedMessage,
        /// The sending client's id.
        client: String,
    },
    /// A message from a service worker for a client (`Client.postMessage`),
    /// dispatched at `navigator.serviceWorker`.
    ToClient {
        /// The receiving client id.
        client: String,
        /// The message.
        message: SerializedMessage,
        /// The sending service worker.
        source: super::service::WorkerSnapshot,
    },
    /// The state of a registration changed (sent to every agent of the
    /// origin that has clients or is one of its service workers).
    Registration(super::service::RegSnapshot),
    /// A client's controller changed (`controllerchange`).
    Controller {
        /// The client id.
        client: String,
        /// The new controller.
        controller: Option<super::service::WorkerSnapshot>,
    },
    /// A `register()` / `update()` job finished.
    JobDone {
        /// The job token.
        token: u64,
        /// The registration, or a `DOMException`/`TypeError` (name,
        /// message).
        result: Result<Option<super::service::RegSnapshot>, (String, String)>,
    },
    /// A registration was unregistered.
    Unregistered {
        /// The registration id.
        registration: u64,
    },
    /// `clients.openWindow()`: open a new window (top-level browsing
    /// context) at the URL.
    OpenWindow {
        /// The URL.
        url: String,
    },
}

/// A message for an agent.
#[derive(Debug, Clone)]
pub enum AgentMessage {
    /// Something happened to the worker with this id (owned by the
    /// receiving agent).
    Worker {
        /// The worker id (from [`super::AgentContext`]).
        worker: u64,
        /// What happened.
        event: WorkerEvent,
    },
    /// A message posted to a dedicated worker's global scope.
    Global(SerializedMessage),
    /// A message arrived at an enabled port owned by the receiving agent.
    Port {
        /// The receiving port.
        port: PortId,
        /// The message.
        message: SerializedMessage,
    },
    /// A message posted on a broadcast channel the receiving agent
    /// subscribed to.
    Broadcast {
        /// The receiving subscription.
        channel: u64,
        /// The sender's origin (`MessageEvent.origin`).
        origin: String,
        /// The message.
        message: SerializedMessage,
    },
    /// A new connection to a shared worker (`connect` event; `port` is the
    /// worker's end).
    Connect {
        /// The worker's end of the new channel.
        port: PortId,
    },
    /// Console output of a worker, shown in the receiving agent's console.
    Console {
        /// `log`, `warn`, `error`, ...
        level: &'static str,
        /// The text (already labelled with the worker).
        text: String,
    },
    /// Service worker messages.
    Service(ServiceMessage),
    /// An event of a WebSocket of the receiving agent (see
    /// [`crate::websocket`]).
    WebSocket {
        /// The socket id.
        socket: u64,
        /// What happened.
        event: crate::websocket::SocketEvent,
    },
    /// An event of a streamed request of the receiving agent (see
    /// [`crate::netstream`]).
    NetStream {
        /// The stream id.
        stream: u64,
        /// What happened.
        event: crate::netstream::StreamEvent,
    },
    /// An event of a peer connection of the receiving agent (see
    /// [`crate::webrtc`]).
    Rtc {
        /// The connection id.
        peer: u64,
        /// What happened.
        event: rustomium_webrtc::transport::RtcEvent,
    },
    /// An event of an audio context of the receiving agent (see
    /// [`crate::webaudio`]).
    WebAudio {
        /// The context id.
        context: u64,
        /// What happened.
        event: crate::webaudio::AudioEvent,
    },
    /// An event of a media job of the receiving agent (see
    /// [`crate::mediajobs`]).
    MediaJob {
        /// The job id.
        job: u64,
        /// What happened.
        event: crate::mediajobs::JobEvent,
    },
    /// Only wakes the agent.
    Wake,
}

/// An agent's message queue.
pub struct Inbox {
    id: u64,
    queue: Mutex<VecDeque<AgentMessage>>,
    ready: Condvar,
    /// [`Inbox::notify`] was called since the last [`Inbox::wait`] (set
    /// and taken with `queue` locked).
    notified: AtomicBool,
    waker: Mutex<Option<Waker>>,
    closed: AtomicBool,
    /// Messages queued anywhere in the cluster (shared counter).
    queued: Arc<AtomicUsize>,
}

impl std::fmt::Debug for Inbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inbox")
            .field("id", &self.id)
            .field("closed", &self.closed.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Inbox {
    /// The inbox id (unique within the cluster).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Queues a message and wakes the agent. Returns `false` if the agent
    /// is gone.
    pub fn push(&self, message: AgentMessage) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        lock(&self.queue).push_back(message);
        self.queued.fetch_add(1, Ordering::AcqRel);
        self.ready.notify_all();
        let waker = lock(&self.waker).clone();
        if let Some(w) = waker {
            w();
        }
        true
    }

    /// Takes every queued message.
    pub fn drain(&self) -> Vec<AgentMessage> {
        let v: Vec<AgentMessage> = lock(&self.queue).drain(..).collect();
        if !v.is_empty() {
            self.queued.fetch_sub(v.len(), Ordering::AcqRel);
        }
        v
    }

    /// Whether messages are queued.
    pub fn has_messages(&self) -> bool {
        !lock(&self.queue).is_empty()
    }

    /// Blocks until a message is queued, [`Inbox::notify`] is called or the
    /// timeout passes (`None`: no timeout). A notification since the last
    /// call returns at once: what it announced (a storage event, a network
    /// result) may have arrived after the caller last looked for it.
    /// Returns whether messages are queued.
    pub fn wait(&self, timeout: Option<Duration>) -> bool {
        let q = lock(&self.queue);
        let notified = self.notified.swap(false, Ordering::AcqRel);
        if notified || !q.is_empty() || self.closed.load(Ordering::Acquire) {
            return !q.is_empty();
        }
        let q = match timeout {
            Some(t) => {
                self.ready
                    .wait_timeout(q, t)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
            None => self.ready.wait(q).unwrap_or_else(PoisonError::into_inner),
        };
        self.notified.store(false, Ordering::Release);
        !q.is_empty()
    }

    /// Wakes a thread blocked in [`Inbox::wait`], or lets its next call
    /// return at once (and calls the waker).
    pub fn notify(&self) {
        let _guard = lock(&self.queue);
        self.notified.store(true, Ordering::Release);
        self.ready.notify_all();
        drop(_guard);
        let waker = lock(&self.waker).clone();
        if let Some(w) = waker {
            w();
        }
    }

    /// Sets the function called whenever a message arrives.
    pub fn set_waker(&self, waker: Option<Waker>) {
        *lock(&self.waker) = waker;
    }

    /// Closes the inbox: later messages are dropped, queued ones discarded.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.drain();
        self.notify();
    }

    /// Whether the inbox was closed.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

/// A port in the cluster's table.
#[derive(Debug, Default)]
struct PortEntry {
    owner: Option<Arc<Inbox>>,
    peer: Option<PortId>,
    enabled: bool,
    pending: VecDeque<SerializedMessage>,
    /// The peer is a port in another renderer, at the other end of this
    /// link (see [`super::remote`]).
    peer_link: Option<u64>,
    /// This port moved to another renderer through this link: messages
    /// delivered to it are forwarded, messages arriving on the link are
    /// posted from it. `false` while the link waits for the broker's
    /// answer (messages stay in `pending`).
    away: Option<(u64, bool)>,
}

#[derive(Debug)]
struct Subscriber {
    id: u64,
    origin: String,
    name: String,
    inbox: Weak<Inbox>,
}

/// Control of a running worker thread: termination.
#[derive(Debug, Default)]
pub struct WorkerControl {
    terminated: AtomicBool,
    interrupt: Mutex<Option<Arc<AtomicBool>>>,
    /// The worker's inbox (to wake its loop).
    inbox: Mutex<Option<Weak<Inbox>>>,
}

impl WorkerControl {
    /// A control for a worker whose loop waits on `inbox`.
    pub fn new(inbox: &Arc<Inbox>) -> Arc<WorkerControl> {
        Arc::new(WorkerControl {
            terminated: AtomicBool::new(false),
            interrupt: Mutex::new(None),
            inbox: Mutex::new(Some(Arc::downgrade(inbox))),
        })
    }

    /// Called on the worker thread once its runtime exists: `interrupt`
    /// stops running script. Returns whether the worker was already
    /// terminated.
    pub fn attach(&self, interrupt: Arc<AtomicBool>) -> bool {
        let mut slot = lock(&self.interrupt);
        if self.terminated.load(Ordering::Acquire) {
            interrupt.store(true, Ordering::Release);
        }
        *slot = Some(interrupt);
        self.terminated.load(Ordering::Acquire)
    }

    /// Terminates the worker: running script is interrupted and its loop
    /// exits (HTML "terminate a worker").
    pub fn terminate(&self) {
        self.terminated.store(true, Ordering::Release);
        if let Some(i) = lock(&self.interrupt).as_ref() {
            i.store(true, Ordering::Release);
        }
        let inbox = lock(&self.inbox).as_ref().and_then(Weak::upgrade);
        if let Some(inbox) = inbox {
            inbox.close();
        }
    }

    /// Whether the worker was terminated.
    pub fn is_terminated(&self) -> bool {
        self.terminated.load(Ordering::Acquire)
    }
}

/// A running shared worker.
#[derive(Debug, Clone)]
pub struct SharedWorkerEntry {
    /// The constructor's origin.
    pub origin: String,
    /// The script URL (absolute).
    pub url: String,
    /// The worker name.
    pub name: String,
    /// The worker's inbox (for `connect` messages).
    pub inbox: Arc<Inbox>,
    /// Termination.
    pub control: Arc<WorkerControl>,
    /// Inbox ids of the agents that connected (the owner set).
    pub owners: Vec<u64>,
}

#[derive(Debug, Default)]
struct ClusterState {
    ports: HashMap<PortId, PortEntry>,
    subscribers: Vec<Subscriber>,
    shared: Vec<SharedWorkerEntry>,
    /// Link id → the port that is its end here.
    links: HashMap<u64, PortId>,
    /// Broadcast channels announced to the broker.
    announced: HashSet<(String, String)>,
    /// Shared worker connections waiting for the broker, by link.
    pending_shared: HashMap<u64, PendingShared>,
    /// Clients in other renderers of shared workers hosted here: link →
    /// (worker inbox id, owner id).
    remote_owners: HashMap<u64, (u64, u64)>,
    /// The shared workers the broker knows this renderer hosts: inbox id →
    /// (origin, script URL, name).
    hosted: HashMap<u64, (String, String, String)>,
}

impl ClusterState {
    /// Delivers `message` to port `id` (forwarded when it moved to another
    /// renderer).
    fn deliver(
        &mut self,
        id: PortId,
        message: SerializedMessage,
        ids: &AtomicU64,
        out: &mut Vec<RelayOut>,
    ) {
        let Some(entry) = self.ports.get_mut(&id) else {
            return;
        };
        if let Some((link, ready)) = entry.away {
            if ready {
                self.send_link(link, message, ids, out);
            } else {
                entry.pending.push_back(message);
            }
            return;
        }
        // (The page hears about a worker that failed also if it does not
        // listen to the port.)
        let failed = message.value == super::SerializedValue::WorkerFailed;
        match (&entry.owner, entry.enabled || failed) {
            (Some(owner), true) => {
                if !owner.push(AgentMessage::Port { port: id, message }) {
                    entry.owner = None;
                    entry.enabled = false;
                }
            }
            _ => entry.pending.push_back(message),
        }
    }

    /// Posts `message` from port `from` to its peer.
    fn post_from(
        &mut self,
        from: PortId,
        message: SerializedMessage,
        ids: &AtomicU64,
        out: &mut Vec<RelayOut>,
    ) {
        let Some(entry) = self.ports.get(&from) else {
            return;
        };
        if let Some(peer) = entry.peer {
            self.deliver(peer, message, ids, out);
        } else if let Some(link) = entry.peer_link {
            self.send_link(link, message, ids, out);
        }
    }

    /// Sends `message` over `link`; its ports move to the other renderer
    /// (each gets a new link; messages already queued at them follow).
    fn send_link(
        &mut self,
        link: u64,
        message: SerializedMessage,
        ids: &AtomicU64,
        out: &mut Vec<RelayOut>,
    ) {
        let mut links = Vec::with_capacity(message.ports.len());
        let mut later = Vec::new();
        for p in &message.ports {
            let l = ids.fetch_add(1, Ordering::Relaxed);
            links.push(l);
            let pending = match self.ports.get_mut(p) {
                Some(e) => {
                    e.owner = None;
                    e.enabled = false;
                    e.away = Some((l, true));
                    std::mem::take(&mut e.pending)
                }
                None => {
                    // Closed meanwhile: the other side learns at once.
                    later.push((l, None));
                    continue;
                }
            };
            self.links.insert(l, *p);
            for m in pending {
                later.push((l, Some(m)));
            }
        }
        out.push(RelayOut::LinkPost {
            link,
            payload: super::clone::encode(&message.value),
            links,
        });
        for (l, m) in later {
            match m {
                Some(m) => self.send_link(l, m, ids, out),
                None => out.push(RelayOut::LinkClose { link: l }),
            }
        }
    }

    /// Removes a port (closed, or its agent is gone): its peer is
    /// disentangled, and links it had are closed.
    fn remove_port(&mut self, port: PortId, out: &mut Vec<RelayOut>) {
        let Some(entry) = self.ports.remove(&port) else {
            return;
        };
        for link in [entry.away.map(|a| a.0), entry.peer_link]
            .into_iter()
            .flatten()
        {
            self.links.remove(&link);
            self.pending_shared.remove(&link);
            out.push(RelayOut::LinkClose { link });
        }
        if let Some(peer) = entry.peer
            && let Some(p) = self.ports.get_mut(&peer)
        {
            p.peer = None;
            // A forwarder whose local peer closed: close it remotely too.
            if p.away.is_some() && p.peer_link.is_none() {
                self.remove_port(peer, out);
            }
        }
    }

    /// The broadcast channels with live subscribers that go through the
    /// broker, compared with those announced: the messages that bring the
    /// broker up to date.
    fn sync_announced(&mut self, site: Option<&str>, out: &mut Vec<RelayOut>) {
        let Some(site) = site else {
            return;
        };
        let now: HashSet<(String, String)> = self
            .subscribers
            .iter()
            .filter(|s| s.inbox.strong_count() > 0 && remote::relayed_origin(&s.origin, site))
            .map(|s| (s.origin.clone(), s.name.clone()))
            .collect();
        for (origin, name) in now.difference(&self.announced) {
            out.push(RelayOut::Subscribe {
                origin: origin.clone(),
                name: name.clone(),
            });
        }
        for (origin, name) in self.announced.difference(&now) {
            out.push(RelayOut::Unsubscribe {
                origin: origin.clone(),
                name: name.clone(),
            });
        }
        self.announced = now;
    }

    /// Removes `owner` from shared workers' owner sets; returns the
    /// workers left without owners (to terminate).
    fn remove_owner(&mut self, owner: u64) -> Vec<Arc<WorkerControl>> {
        let mut orphans = Vec::new();
        self.shared.retain_mut(|s| {
            let had = s.owners.contains(&owner);
            s.owners.retain(|o| *o != owner);
            if had && s.owners.is_empty() {
                orphans.push(s.control.clone());
                false
            } else {
                s.inbox.id != owner
            }
        });
        orphans
    }
}

/// The agents of one renderer (an "agent cluster" in the loose sense: all
/// event loops that may exchange messages).
pub struct Cluster {
    state: Mutex<ClusterState>,
    next_id: AtomicU64,
    queued: Arc<AtomicUsize>,
    busy: AtomicUsize,
    live_workers: AtomicUsize,
    max_workers: usize,
    /// The service worker registry of this renderer, if any (set by the
    /// embedder; see `super::service`).
    pub(crate) services: Mutex<Option<Arc<super::service::ServiceWorkers>>>,
    /// The connection to the browser's broker, if any.
    relay: Mutex<Option<Arc<dyn Relay>>>,
    /// The site the renderer is locked to (with a relay).
    relay_site: Mutex<Option<String>>,
    /// Starts shared workers for clients in other renderers.
    host_runtime: Mutex<Option<HostRuntime>>,
}

impl std::fmt::Debug for Cluster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cluster")
            .field("live_workers", &self.live_workers.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// Default bound on concurrently running workers per cluster.
pub const DEFAULT_MAX_WORKERS: usize = 32;

impl Default for Cluster {
    fn default() -> Self {
        Cluster::with_max_workers(DEFAULT_MAX_WORKERS)
    }
}

impl Cluster {
    /// A cluster allowing at most `max` concurrently running workers.
    pub fn with_max_workers(max: usize) -> Cluster {
        Cluster {
            state: Mutex::new(ClusterState::default()),
            next_id: AtomicU64::new(1),
            queued: Arc::new(AtomicUsize::new(0)),
            busy: AtomicUsize::new(0),
            live_workers: AtomicUsize::new(0),
            max_workers: max,
            services: Mutex::new(None),
            relay: Mutex::new(None),
            relay_site: Mutex::new(None),
            host_runtime: Mutex::new(None),
        }
    }

    /// A new cluster in an `Arc`.
    pub fn new_shared() -> Arc<Cluster> {
        Arc::new(Cluster::default())
    }

    /// A fresh id (ports, subscriptions, workers, tokens).
    pub fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// A new, open inbox in this cluster.
    pub fn new_inbox(&self) -> Arc<Inbox> {
        Arc::new(Inbox {
            id: self.next_id(),
            queue: Mutex::new(VecDeque::new()),
            ready: Condvar::new(),
            notified: AtomicBool::new(false),
            waker: Mutex::new(None),
            closed: AtomicBool::new(false),
            queued: self.queued.clone(),
        })
    }

    // ------------------------------------------------------------ activity

    /// Marks an agent busy (running, or with timers or requests pending).
    pub fn add_busy(&self) {
        self.busy.fetch_add(1, Ordering::AcqRel);
    }

    /// Undoes [`Cluster::add_busy`].
    pub fn remove_busy(&self) {
        let _ = self
            .busy
            .try_update(Ordering::AcqRel, Ordering::Acquire, |b| b.checked_sub(1));
    }

    /// Whether any worker is busy or any message is queued: an embedder
    /// running on virtual time waits for this before advancing its clock.
    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Acquire) > 0 || self.queued.load(Ordering::Acquire) > 0
    }

    /// Reserves a worker slot (`false` if the cap is reached).
    pub fn reserve_worker(&self) -> bool {
        self.live_workers
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.max_workers).then_some(n + 1)
            })
            .is_ok()
    }

    /// Releases a slot taken with [`Cluster::reserve_worker`].
    pub fn release_worker(&self) {
        let _ = self
            .live_workers
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
    }

    /// Number of running workers.
    pub fn live_workers(&self) -> usize {
        self.live_workers.load(Ordering::Acquire)
    }

    // ------------------------------------------------------------ ports

    /// Creates an entangled pair of ports owned by `owner`.
    pub fn new_channel(&self, owner: &Arc<Inbox>) -> (PortId, PortId) {
        let a = PortId(self.next_id());
        let b = PortId(self.next_id());
        let mut st = lock(&self.state);
        st.ports.insert(
            a,
            PortEntry {
                owner: Some(owner.clone()),
                peer: Some(b),
                ..PortEntry::default()
            },
        );
        st.ports.insert(
            b,
            PortEntry {
                owner: Some(owner.clone()),
                peer: Some(a),
                ..PortEntry::default()
            },
        );
        (a, b)
    }

    /// Whether `port` exists and is owned by `owner`.
    pub fn owns_port(&self, port: PortId, owner: &Inbox) -> bool {
        lock(&self.state)
            .ports
            .get(&port)
            .and_then(|p| p.owner.as_ref())
            .is_some_and(|o| o.id == owner.id)
    }

    /// The entangled peer of `port`.
    pub fn port_peer(&self, port: PortId) -> Option<PortId> {
        lock(&self.state).ports.get(&port).and_then(|p| p.peer)
    }

    /// Whether `port` is entangled (with a local port or one in another
    /// renderer).
    pub fn port_entangled(&self, port: PortId) -> bool {
        lock(&self.state)
            .ports
            .get(&port)
            .is_some_and(|p| p.peer.is_some() || p.peer_link.is_some())
    }

    /// Posts `message` from `from` to its entangled peer (dropped when the
    /// port is not entangled).
    pub fn port_post(&self, from: PortId, message: SerializedMessage) {
        let mut out = Vec::new();
        lock(&self.state).post_from(from, message, &self.next_id, &mut out);
        self.emit(out);
    }

    /// Sends messages to the broker (outside the state lock).
    fn emit(&self, out: Vec<RelayOut>) {
        if out.is_empty() {
            return;
        }
        let relay = lock(&self.relay).clone();
        if let Some(r) = relay {
            for m in out {
                r.send(m);
            }
        }
    }

    /// Enables a port's message queue: pending messages go to the owner.
    pub fn port_start(&self, port: PortId) {
        let mut st = lock(&self.state);
        let Some(entry) = st.ports.get_mut(&port) else {
            return;
        };
        let Some(owner) = entry.owner.clone() else {
            return;
        };
        entry.enabled = true;
        while let Some(m) = entry.pending.pop_front() {
            owner.push(AgentMessage::Port { port, message: m });
        }
    }

    /// Ships a port for transfer: it has no owner and a disabled queue
    /// until [`Cluster::port_claim`].
    pub fn port_ship(&self, port: PortId) {
        if let Some(entry) = lock(&self.state).ports.get_mut(&port) {
            entry.owner = None;
            entry.enabled = false;
        }
    }

    /// Claims a shipped port for `owner` (its queue stays disabled).
    /// Returns whether the port exists.
    pub fn port_claim(&self, port: PortId, owner: &Arc<Inbox>) -> bool {
        match lock(&self.state).ports.get_mut(&port) {
            Some(entry) => {
                entry.owner = Some(owner.clone());
                entry.enabled = false;
                true
            }
            None => false,
        }
    }

    /// A message for `port` reached an agent that no longer holds the port
    /// (it was transferred meanwhile): route it to the current owner.
    pub fn port_requeue(&self, port: PortId, message: SerializedMessage) {
        let mut out = Vec::new();
        lock(&self.state).deliver(port, message, &self.next_id, &mut out);
        self.emit(out);
    }

    /// Closes a port: it and its peer are disentangled.
    pub fn port_close(&self, port: PortId) {
        let mut out = Vec::new();
        lock(&self.state).remove_port(port, &mut out);
        self.emit(out);
    }

    /// Number of ports in the table (tests).
    pub fn port_count(&self) -> usize {
        lock(&self.state).ports.len()
    }

    // ------------------------------------------------------------ broadcast

    /// Subscribes `inbox` to the broadcast channel (`origin`, `name`).
    pub fn subscribe(&self, origin: &str, name: &str, inbox: &Arc<Inbox>) -> u64 {
        let id = self.next_id();
        let mut out = Vec::new();
        {
            let mut st = lock(&self.state);
            st.subscribers.push(Subscriber {
                id,
                origin: origin.to_owned(),
                name: name.to_owned(),
                inbox: Arc::downgrade(inbox),
            });
            st.sync_announced(self.relay_site().as_deref(), &mut out);
        }
        self.emit(out);
        id
    }

    /// Ends a subscription.
    pub fn unsubscribe(&self, id: u64) {
        let mut out = Vec::new();
        {
            let mut st = lock(&self.state);
            st.subscribers.retain(|s| s.id != id);
            st.sync_announced(self.relay_site().as_deref(), &mut out);
        }
        self.emit(out);
    }

    /// Posts on the channel of subscription `from` to every other live
    /// subscriber of the same (origin, name), in subscription order.
    pub fn broadcast(&self, from: u64, message: &SerializedMessage) {
        let mut out = Vec::new();
        let site = self.relay_site();
        let targets: Vec<(u64, String, Arc<Inbox>)> = {
            let mut st = lock(&self.state);
            st.subscribers.retain(|s| s.inbox.strong_count() > 0);
            let Some(src) = st.subscribers.iter().find(|s| s.id == from) else {
                return;
            };
            let (origin, name) = (src.origin.clone(), src.name.clone());
            if site
                .as_deref()
                .is_some_and(|site| remote::relayed_origin(&origin, site))
            {
                out.push(RelayOut::Broadcast {
                    origin: origin.clone(),
                    name: name.clone(),
                    payload: super::clone::encode(&message.value),
                });
            }
            let targets = st
                .subscribers
                .iter()
                .filter(|s| s.id != from && s.origin == origin && s.name == name)
                .filter_map(|s| s.inbox.upgrade().map(|i| (s.id, s.origin.clone(), i)))
                .collect();
            st.sync_announced(site.as_deref(), &mut out);
            targets
        };
        self.emit(out);
        for (channel, origin, inbox) in targets {
            inbox.push(AgentMessage::Broadcast {
                channel,
                origin,
                message: message.clone(),
            });
        }
    }

    // ------------------------------------------------------------ shared workers

    /// The running shared worker for (`origin`, `url`, `name`).
    pub fn find_shared(&self, origin: &str, url: &str, name: &str) -> Option<SharedWorkerEntry> {
        let mut st = lock(&self.state);
        st.shared
            .retain(|s| !s.control.is_terminated() && !s.inbox.is_closed());
        st.shared
            .iter()
            .find(|s| s.origin == origin && s.url == url && s.name == name)
            .cloned()
    }

    /// Registers a shared worker.
    pub fn add_shared(&self, entry: SharedWorkerEntry) {
        lock(&self.state).shared.push(entry);
    }

    /// Adds `owner` (an inbox id) to the owner set of the shared worker
    /// with this inbox.
    pub fn add_shared_owner(&self, worker_inbox: u64, owner: u64) {
        let mut st = lock(&self.state);
        if let Some(s) = st.shared.iter_mut().find(|s| s.inbox.id == worker_inbox)
            && !s.owners.contains(&owner)
        {
            s.owners.push(owner);
        }
    }

    // ------------------------------------------------------------ agents

    /// An agent is gone: its ports are closed, its subscriptions ended and
    /// shared workers it was the last owner of are terminated.
    pub fn agent_gone(&self, inbox: &Inbox) {
        let id = inbox.id;
        let mut out = Vec::new();
        let site = self.relay_site();
        let orphans: Vec<Arc<WorkerControl>> = {
            let mut st = lock(&self.state);
            let owned: Vec<PortId> = st
                .ports
                .iter()
                .filter(|(_, p)| p.owner.as_ref().is_some_and(|o| o.id == id))
                .map(|(k, _)| *k)
                .collect();
            for port in owned {
                st.remove_port(port, &mut out);
            }
            st.subscribers.retain(|s| {
                s.inbox
                    .upgrade()
                    .is_some_and(|i| i.id != id && !i.is_closed())
            });
            st.sync_announced(site.as_deref(), &mut out);
            st.remove_owner(id)
        };
        self.emit(out);
        for c in orphans {
            c.terminate();
        }
    }

    // ------------------------------------------------------------ the broker

    /// Connects the cluster to the browser's broker (see
    /// [`super::remote`]): the renderer is locked to `site`
    /// (`scheme://registrable-domain`; only origins of that site are
    /// relayed) and `runtime` starts shared workers for clients in other
    /// renderers. Call before any page runs.
    pub fn set_relay(&self, relay: Option<(Arc<dyn Relay>, String)>, runtime: Option<HostRuntime>) {
        let (relay, site) = relay.unzip();
        *lock(&self.relay) = relay;
        *lock(&self.relay_site) = site;
        *lock(&self.host_runtime) = runtime;
    }

    /// Whether the cluster is connected to a broker.
    pub fn has_relay(&self) -> bool {
        lock(&self.relay).is_some()
    }

    fn relay_site(&self) -> Option<String> {
        if !self.has_relay() {
            return None;
        }
        lock(&self.relay_site).clone()
    }

    /// Whether broadcasts and shared workers of `origin` go through the
    /// broker.
    pub fn relays(&self, origin: &str) -> bool {
        self.relay_site()
            .is_some_and(|site| remote::relayed_origin(origin, &site))
    }

    /// Asks the broker for the shared worker of `pending` (not running in
    /// this renderer); the client's port waits for the answer.
    pub(crate) fn shared_connect_remote(&self, pending: PendingShared) {
        let link = self.next_id();
        let message = RelayOut::SharedConnect {
            origin: pending.origin.clone(),
            url: pending.url.clone(),
            name: pending.name.clone(),
            module: pending.module,
            credentials: pending.credentials.clone(),
            link,
        };
        {
            let mut st = lock(&self.state);
            if let Some(e) = st.ports.get_mut(&pending.port) {
                e.away = Some((link, false));
            }
            st.links.insert(link, pending.port);
            st.pending_shared.insert(link, pending);
        }
        self.emit(vec![message]);
    }

    /// The shared worker with inbox `inbox` ended (its thread exits).
    pub fn worker_exited(&self, inbox: &Inbox) {
        let mut out = Vec::new();
        {
            let mut st = lock(&self.state);
            if let Some((origin, url, name)) = st.hosted.remove(&inbox.id) {
                out.push(RelayOut::SharedGone { origin, url, name });
            }
            st.shared.retain(|s| s.inbox.id != inbox.id);
        }
        self.emit(out);
    }

    /// Moves `ports` (already shipped by their agent) to another renderer
    /// without a message port of their own: a window `postMessage` to a
    /// window in another process (out-of-process iframes, D-26). Returns
    /// one new link per port, in order; the broker entangles each with a
    /// port in the receiving renderer ([`Cluster::import_links`]). The
    /// window message carrying the links reaches the browser after this
    /// returns, so messages for the ports wait (as for a shared worker
    /// connection) until the broker confirms each link
    /// ([`RelayIn::SharedConnected`]).
    pub fn export_ports(&self, ports: &[PortId]) -> Vec<u64> {
        let mut out = Vec::new();
        let links = {
            let mut st = lock(&self.state);
            let mut links = Vec::with_capacity(ports.len());
            for p in ports {
                let l = self.next_id.fetch_add(1, Ordering::Relaxed);
                links.push(l);
                match st.ports.get_mut(p) {
                    Some(e) => {
                        e.owner = None;
                        e.enabled = false;
                        e.away = Some((l, false));
                        st.links.insert(l, *p);
                    }
                    None => out.push(RelayOut::LinkClose { link: l }),
                }
            }
            links
        };
        self.emit(out);
        links
    }

    /// Ports for links the broker assigned to this renderer (the ports a
    /// window message from another process transferred, see
    /// [`Cluster::export_ports`]); they are claimed by the agent the
    /// message is delivered to.
    pub fn import_links(&self, links: &[u64]) -> Vec<PortId> {
        let mut st = lock(&self.state);
        let mut ports = Vec::with_capacity(links.len());
        for &l in links {
            let p = PortId(self.next_id());
            st.ports.insert(
                p,
                PortEntry {
                    peer_link: Some(l),
                    ..PortEntry::default()
                },
            );
            st.links.insert(l, p);
            ports.push(p);
        }
        ports
    }

    /// Closes ports made by [`Cluster::import_links`] whose message was
    /// not delivered (the other ends learn it).
    pub fn close_imported(&self, ports: &[PortId]) {
        let mut out = Vec::new();
        {
            let mut st = lock(&self.state);
            for p in ports {
                st.remove_port(*p, &mut out);
            }
        }
        self.emit(out);
    }

    /// Notes that the broker knows this renderer hosts the shared worker
    /// `entry`.
    pub(crate) fn mark_hosted(&self, entry: &SharedWorkerEntry) {
        lock(&self.state).hosted.insert(
            entry.inbox.id,
            (entry.origin.clone(), entry.url.clone(), entry.name.clone()),
        );
    }

    /// Handles a message from the broker.
    pub fn relay_in(self: &Arc<Self>, message: RelayIn) {
        let mut out = Vec::new();
        match message {
            RelayIn::Broadcast {
                origin,
                name,
                payload,
            } => {
                let Some(value) = super::clone::decode(&payload) else {
                    return;
                };
                let message = SerializedMessage {
                    value,
                    ports: Vec::new(),
                };
                let targets: Vec<(u64, Arc<Inbox>)> = lock(&self.state)
                    .subscribers
                    .iter()
                    .filter(|s| s.origin == origin && s.name == name)
                    .filter_map(|s| s.inbox.upgrade().map(|i| (s.id, i)))
                    .collect();
                for (channel, inbox) in targets {
                    inbox.push(AgentMessage::Broadcast {
                        channel,
                        origin: origin.clone(),
                        message: message.clone(),
                    });
                }
            }
            RelayIn::LinkPost {
                link,
                payload,
                links,
            } => {
                let mut st = lock(&self.state);
                // The transferred ports arrive as ports entangled through
                // their links (even if the message is dropped, so that
                // closing them reaches the other side).
                let mut ports = Vec::with_capacity(links.len());
                for l in links {
                    let p = PortId(self.next_id());
                    st.ports.insert(
                        p,
                        PortEntry {
                            peer_link: Some(l),
                            ..PortEntry::default()
                        },
                    );
                    st.links.insert(l, p);
                    ports.push(p);
                }
                let value = super::clone::decode(&payload);
                let target = st.links.get(&link).copied();
                match (value, target) {
                    (Some(value), Some(port)) => {
                        let message = SerializedMessage { value, ports };
                        let (peer_end, away_end) =
                            st.ports.get(&port).map_or((false, false), |e| {
                                (
                                    e.peer_link == Some(link),
                                    e.away.is_some_and(|a| a.0 == link),
                                )
                            });
                        if peer_end {
                            st.deliver(port, message, &self.next_id, &mut out);
                        } else if away_end {
                            st.post_from(port, message, &self.next_id, &mut out);
                        } else {
                            for p in message.ports {
                                st.remove_port(p, &mut out);
                            }
                        }
                    }
                    _ => {
                        for p in ports {
                            st.remove_port(p, &mut out);
                        }
                    }
                }
            }
            RelayIn::LinkClose { link } => {
                let orphans = {
                    let mut st = lock(&self.state);
                    let orphans = match st.remote_owners.remove(&link) {
                        Some((_, owner)) => st.remove_owner(owner),
                        None => Vec::new(),
                    };
                    if let Some(port) = st.links.remove(&link)
                        && let Some(e) = st.ports.get_mut(&port)
                    {
                        if e.peer_link == Some(link) {
                            e.peer_link = None;
                            // A forwarder without a peer now: close it.
                            if e.away.is_some() && e.peer.is_none() {
                                st.remove_port(port, &mut out);
                            }
                        } else if e.away.is_some_and(|a| a.0 == link) {
                            e.away = None;
                            st.remove_port(port, &mut out);
                        }
                    }
                    orphans
                };
                for c in orphans {
                    c.terminate();
                }
            }
            RelayIn::SharedConnected { link } => {
                let mut st = lock(&self.state);
                st.pending_shared.remove(&link);
                if let Some(&port) = st.links.get(&link)
                    && let Some(e) = st.ports.get_mut(&port)
                    && e.away == Some((link, false))
                {
                    e.away = Some((link, true));
                    let pending = std::mem::take(&mut e.pending);
                    for m in pending {
                        st.send_link(link, m, &self.next_id, &mut out);
                    }
                }
            }
            RelayIn::SharedHost { link } => {
                let pending = {
                    let mut st = lock(&self.state);
                    let pending = st.pending_shared.remove(&link);
                    if let Some(port) = st.links.remove(&link)
                        && let Some(e) = st.ports.get_mut(&port)
                    {
                        e.away = None;
                    }
                    pending
                };
                if let Some(p) = pending {
                    super::connect_hosted(self, p);
                }
            }
            RelayIn::SharedConnect {
                origin,
                url,
                name,
                module,
                credentials,
                link,
            } => {
                let runtime = lock(&self.host_runtime).clone();
                let port = PortId(self.next_id());
                {
                    let mut st = lock(&self.state);
                    st.ports.insert(
                        port,
                        PortEntry {
                            peer_link: Some(link),
                            ..PortEntry::default()
                        },
                    );
                    st.links.insert(link, port);
                }
                let owner = self.next_id();
                let connected = runtime.is_some_and(|runtime| {
                    super::connect_hosted(
                        self,
                        PendingShared {
                            origin,
                            url,
                            name,
                            module,
                            credentials,
                            client_url: String::new(),
                            port,
                            owner,
                            console_to_stderr: false,
                            runtime,
                            policies: Default::default(),
                            guard: None,
                        },
                    )
                    .is_some_and(|worker| {
                        lock(&self.state)
                            .remote_owners
                            .insert(link, (worker, owner));
                        true
                    })
                });
                if !connected {
                    lock(&self.state).remove_port(port, &mut out);
                }
            }
        }
        self.emit(out);
    }

    /// Queues an outgoing broker message (used by the shared worker code in
    /// the parent module).
    pub(crate) fn emit_one(&self, message: RelayOut) {
        self.emit(vec![message]);
    }

    /// Waits until `inbox` has messages or the cluster is idle, at most
    /// `timeout`. Returns whether messages arrived.
    pub fn wait_for_activity(&self, inbox: &Inbox, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if inbox.has_messages() {
                return true;
            }
            if !self.is_busy() {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return inbox.has_messages();
            }
            // Workers going idle do not notify this inbox: poll.
            inbox.wait(Some((deadline - now).min(Duration::from_millis(5))));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workers::clone::{SerializedMessage, SerializedValue};

    fn msg(n: f64) -> SerializedMessage {
        SerializedMessage {
            value: SerializedValue::Number(n),
            ports: Vec::new(),
        }
    }

    fn numbers(inbox: &Inbox) -> Vec<f64> {
        inbox
            .drain()
            .into_iter()
            .filter_map(|m| match m {
                AgentMessage::Port { message, .. } | AgentMessage::Broadcast { message, .. } => {
                    match message.value {
                        SerializedValue::Number(n) => Some(n),
                        _ => None,
                    }
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn port_queue_is_held_until_started_and_keeps_order() {
        let c = Cluster::default();
        let a = c.new_inbox();
        let (p1, p2) = c.new_channel(&a);
        c.port_post(p1, msg(1.0));
        c.port_post(p1, msg(2.0));
        assert!(!a.has_messages());
        c.port_start(p2);
        c.port_post(p1, msg(3.0));
        assert_eq!(numbers(&a), vec![1.0, 2.0, 3.0]);
    }

    #[test]
    fn shipped_ports_queue_until_claimed_by_the_new_owner() {
        let c = Cluster::default();
        let a = c.new_inbox();
        let b = c.new_inbox();
        let (p1, p2) = c.new_channel(&a);
        c.port_ship(p2);
        c.port_post(p1, msg(1.0));
        assert!(c.port_claim(p2, &b));
        c.port_post(p1, msg(2.0));
        c.port_start(p2);
        assert!(!a.has_messages());
        assert_eq!(numbers(&b), vec![1.0, 2.0]);
        assert!(c.owns_port(p2, &b) && c.owns_port(p1, &a));
        c.port_close(p1);
        c.port_post(p2, msg(3.0));
        assert!(!a.has_messages());
        assert_eq!(c.port_peer(p2), None);
    }

    #[test]
    fn broadcast_reaches_other_subscribers_of_the_same_origin_and_name() {
        let c = Cluster::default();
        let a = c.new_inbox();
        let b = c.new_inbox();
        let x = c.new_inbox();
        let s1 = c.subscribe("https://a.test", "ch", &a);
        let _s2 = c.subscribe("https://a.test", "ch", &b);
        let _s3 = c.subscribe("https://a.test", "ch", &a);
        let _other_origin = c.subscribe("https://b.test", "ch", &x);
        let _other_name = c.subscribe("https://a.test", "other", &x);
        c.broadcast(s1, &msg(7.0));
        assert_eq!(numbers(&a), vec![7.0]);
        assert_eq!(numbers(&b), vec![7.0]);
        assert!(!x.has_messages());
        // A gone agent no longer receives anything.
        c.agent_gone(&b);
        c.broadcast(s1, &msg(8.0));
        assert!(!b.has_messages());
        assert_eq!(numbers(&a), vec![8.0]);
    }

    #[test]
    fn closed_inboxes_refuse_messages_and_the_queue_counter_balances() {
        let c = Cluster::default();
        let a = c.new_inbox();
        assert!(a.push(AgentMessage::Wake));
        assert!(c.is_busy());
        a.drain();
        assert!(!c.is_busy());
        a.close();
        assert!(!a.push(AgentMessage::Wake));
        assert!(!c.is_busy());
    }

    #[test]
    fn a_notification_before_the_wait_is_not_lost() {
        let c = Cluster::default();
        let a = c.new_inbox();
        let long = Duration::from_secs(30);
        a.notify();
        let start = Instant::now();
        assert!(!a.wait(Some(long)));
        assert!(start.elapsed() < long);
        // It ends one wait only.
        let short = Duration::from_millis(30);
        let start = Instant::now();
        assert!(!a.wait(Some(short)));
        assert!(start.elapsed() >= short / 2);
    }

    #[test]
    fn worker_cap_is_enforced() {
        let c = Cluster::with_max_workers(2);
        assert!(c.reserve_worker() && c.reserve_worker());
        assert!(!c.reserve_worker());
        c.release_worker();
        assert!(c.reserve_worker());
    }

    #[test]
    fn terminate_before_attach_interrupts_on_attach() {
        let c = Cluster::default();
        let inbox = c.new_inbox();
        let ctl = WorkerControl::new(&inbox);
        ctl.terminate();
        let flag = Arc::new(AtomicBool::new(false));
        assert!(ctl.attach(flag.clone()));
        assert!(flag.load(Ordering::Acquire));
        assert!(inbox.is_closed());
    }
}
