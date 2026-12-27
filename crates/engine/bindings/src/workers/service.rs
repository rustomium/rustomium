//! Service workers (Service Workers spec, requirement API-006): the
//! registry of a renderer, the lifecycle (Update, Install, Activate jobs),
//! clients, and fetch event dispatch.
//!
//! # Design
//!
//! - **Registry.** [`ServiceWorkers`] holds the registrations of the
//!   renderer's cluster (one site, so one or a few origins): scope, script
//!   URL, and the installing / waiting / active [`Version`]s. Registrations
//!   are loaded lazily per origin from the embedder's
//!   [`RegistrationStore`] (the profile's site storage, see
//!   `rustomium_storage::service_workers`) and saved when a version
//!   activates, together with its script and imported scripts, so that a
//!   later renderer can run the worker offline.
//! - **Threads.** A version runs on demand as a worker thread of kind
//!   [`AgentKind::Service`](super::AgentKind) (see
//!   `rustomium_script::workers`), started with the registry's spawner and
//!   environment; it stops after a while without events and starts again
//!   when needed (from the stored script once installed).
//! - **Jobs.** `register()`/`update()` create a version and start its
//!   thread, which fetches the script. The registry is told when the script
//!   arrived ([`script_loaded`]: an update whose bytes equal the newest
//!   version's is dropped), failed, or was evaluated ([`script_evaluated`]:
//!   the version becomes `installing`, the job promise resolves, `install`
//!   is dispatched). `waitUntil` promises settle → `N.swDone` →
//!   `installed`/`waiting`; then Activate runs when no client uses the old
//!   active worker (or `skipWaiting()`), dispatching `activate`.
//! - **State in the realms.** Every change sends a [`RegSnapshot`] to the
//!   agents of the origin; `workers.js` applies the snapshots in order
//!   (updating `installing`/`waiting`/`active` and firing `updatefound` and
//!   `statechange`), so events follow the spec's order.
//! - **Clients** are window realms (and their controllers). A realm
//!   becomes a client when it touches `navigator.serviceWorker` (the
//!   top-level window does so at start-up); its controller is the active
//!   worker of the registration matching its URL.
//! - **Fetch.** [`ServiceWorkers::dispatch_fetch`] queues a `FetchEvent` in
//!   the controlling version's thread and calls back with the response
//!   (`respondWith`), `None` (fall back to the network) or an error. The
//!   renderer routes navigations (top-level and `iframe`) and the requests
//!   of controlled pages through it. With navigation preload enabled
//!   ([`ServiceWorkers::navigation_preload`]) the embedder fetches the
//!   navigation in parallel and hands the response to the event's
//!   `preloadResponse` ([`ServiceWorkers::deliver_preload`]).
//! - **Timeouts.** An `install`, `activate` or `fetch` event that is not
//!   settled within the event timeout ([`EVENT_TIMEOUT`],
//!   [`ServiceWorkers::set_event_timeout`]) terminates the worker (a
//!   handler stuck in a loop is interrupted): its unanswered fetches fall
//!   back to the network and its lifecycle events fail.
//! - **Scope.** The maximum scope is the script's directory, or the path
//!   of its `Service-Worker-Allowed` response header (checked when the
//!   script arrives, [`script_loaded`]).

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use oxide_js::vm::{CallCtx, JsResult, PropertyKey, RealmId, Value, Vm};
use rustomium_storage::service_workers::SwRecord;

use super::{
    AgentContext, AgentKind, AgentMessage, Cluster, Inbox, ScriptResponse, ServiceMessage, Spawner,
    WorkerControl, WorkerEnvironment, WorkerStart,
};
use crate::state::env;
use crate::view::{NetRequest, NetResponse};

/// How often a registration is checked for updates on navigation.
pub const UPDATE_INTERVAL_MS: i64 = 24 * 60 * 60 * 1000;

/// How long an `install`, `activate` or `fetch` event may stay unsettled
/// before the service worker is terminated.
pub const EVENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Persists registrations (implemented by the embedder over its storage
/// service).
pub trait RegistrationStore: Send + Sync + std::fmt::Debug {
    /// The registrations of `origin`.
    fn load(&self, origin: &str) -> Vec<SwRecord>;
    /// Stores a registration.
    fn save(&self, origin: &str, record: SwRecord);
    /// Deletes the registration with `scope`.
    fn delete(&self, origin: &str, scope: &str);
    /// Records an update check.
    fn touch(&self, origin: &str, scope: &str, when_ms: i64) {
        let _ = (origin, scope, when_ms);
    }
}

/// A service worker's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwState {
    /// Fetched and evaluating (not yet exposed).
    Parsed,
    /// `installing`.
    Installing,
    /// `installed` (waiting).
    Installed,
    /// `activating`.
    Activating,
    /// `activated`.
    Activated,
    /// `redundant`.
    Redundant,
}

impl SwState {
    /// The `ServiceWorker.state` string.
    pub fn name(self) -> &'static str {
        match self {
            SwState::Parsed => "parsed",
            SwState::Installing => "installing",
            SwState::Installed => "installed",
            SwState::Activating => "activating",
            SwState::Activated => "activated",
            SwState::Redundant => "redundant",
        }
    }
}

/// What a realm sees of a service worker.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkerSnapshot {
    /// The version id.
    pub id: u64,
    /// `scriptURL`.
    pub script_url: String,
    /// `state`.
    pub state: SwState,
}

/// What a realm sees of a registration.
#[derive(Debug, Clone, PartialEq)]
pub struct RegSnapshot {
    /// The registration id.
    pub id: u64,
    /// `scope`.
    pub scope: String,
    /// `updateViaCache`.
    pub update_via_cache: String,
    /// `installing`.
    pub installing: Option<WorkerSnapshot>,
    /// `waiting`.
    pub waiting: Option<WorkerSnapshot>,
    /// `active`.
    pub active: Option<WorkerSnapshot>,
}

/// What a Register job asks for.
#[derive(Debug)]
struct JobParams {
    script_url: String,
    module: bool,
    update_via_cache: String,
}

/// A service worker version.
#[derive(Debug)]
pub struct Version {
    id: u64,
    registration: u64,
    script_url: String,
    module: bool,
    /// The job's `updateViaCache`: the registration takes it (and the
    /// script URL and type) when this version starts installing.
    update_via_cache: String,
    state: SwState,
    script: Option<ScriptResponse>,
    imported: Vec<ScriptResponse>,
    running: Option<(Arc<Inbox>, Arc<WorkerControl>)>,
    skip_waiting: bool,
    has_fetch: bool,
    /// A job waits for this version's script (token and the client's
    /// inbox), or `None` for a soft update.
    job: Option<(u64, Option<Arc<Inbox>>)>,
}

#[derive(Debug)]
struct Registration {
    id: u64,
    origin: String,
    scope: String,
    script_url: String,
    module: bool,
    update_via_cache: String,
    installing: Option<u64>,
    waiting: Option<u64>,
    active: Option<u64>,
    last_update_check: i64,
    /// Navigation preload is enabled.
    preload: bool,
    /// The `Service-Worker-Navigation-Preload` header value.
    preload_header: String,
}

#[derive(Debug, Clone)]
struct Client {
    id: String,
    /// The creation URL (`Client.url`).
    url: String,
    /// The document's current URL (changed by `pushState` and fragment
    /// navigations): the runner finds nested documents' clients by it.
    current_url: String,
    origin: String,
    inbox: Weak<Inbox>,
    inbox_id: u64,
    controller: Option<u64>,
    nested: bool,
    seq: u64,
}

/// What a pending token is for.
enum Pending {
    Lifecycle {
        version: u64,
        kind: String,
    },
    Fetch {
        version: u64,
        callback: FetchCallback,
    },
}

/// Receives the answer to a fetch event: the response, `None` (not handled:
/// use the network) or `Err` (a network error).
pub type FetchCallback = Box<dyn FnOnce(Option<Result<NetResponse, String>>) + Send>;

#[derive(Default)]
struct Registry {
    registrations: Vec<Registration>,
    versions: HashMap<u64, Version>,
    clients: Vec<Client>,
    loaded: HashSet<String>,
    pending: HashMap<u64, Pending>,
    seq: u64,
}

/// Event deadlines (when, token) and the watchdog's wake-up.
type Deadlines = (Mutex<Vec<(std::time::Instant, u64)>>, std::sync::Condvar);

/// The service worker registry of a renderer (see the module docs).
pub struct ServiceWorkers {
    state: Mutex<Registry>,
    cluster: Weak<Cluster>,
    spawner: Mutex<Option<Spawner>>,
    environment: Mutex<Option<Arc<dyn WorkerEnvironment>>>,
    store: Mutex<Option<Arc<dyn RegistrationStore>>>,
    console_to_stderr: AtomicBool,
    /// Event deadlines: (when, token).
    deadlines: Arc<Deadlines>,
    timeout: Mutex<std::time::Duration>,
    watchdog: AtomicBool,
}

impl std::fmt::Debug for ServiceWorkers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceWorkers").finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn origin_of(url: &str) -> Option<String> {
    let u = rustomium_url::Url::parse(url).ok()?;
    match u.scheme() {
        "http" | "https" => Some(u.origin().ascii_serialization()),
        _ => None,
    }
}

fn without_fragment(url: &str) -> String {
    url.split('#').next().unwrap_or(url).to_owned()
}

impl Registry {
    fn snapshot_version(&self, id: Option<u64>) -> Option<WorkerSnapshot> {
        let v = self.versions.get(&id?)?;
        Some(WorkerSnapshot {
            id: v.id,
            script_url: v.script_url.clone(),
            state: v.state,
        })
    }

    fn snapshot(&self, reg: &Registration) -> RegSnapshot {
        RegSnapshot {
            id: reg.id,
            scope: reg.scope.clone(),
            update_via_cache: reg.update_via_cache.clone(),
            installing: self.snapshot_version(reg.installing),
            waiting: self.snapshot_version(reg.waiting),
            active: self.snapshot_version(reg.active),
        }
    }

    fn reg(&self, id: u64) -> Option<&Registration> {
        self.registrations.iter().find(|r| r.id == id)
    }

    fn reg_mut(&mut self, id: u64) -> Option<&mut Registration> {
        self.registrations.iter_mut().find(|r| r.id == id)
    }

    /// Match Service Worker Registration: the longest scope that prefixes
    /// `url`.
    fn matching(&self, url: &str) -> Option<&Registration> {
        let url = without_fragment(url);
        self.registrations
            .iter()
            .filter(|r| url.starts_with(&r.scope))
            .max_by_key(|r| r.scope.len())
    }

    /// The newest version of a registration.
    fn newest(&self, reg: &Registration) -> Option<&Version> {
        reg.installing
            .or(reg.waiting)
            .or(reg.active)
            .and_then(|v| self.versions.get(&v))
    }

    /// Inboxes of the agents interested in `origin`'s registrations
    /// (clients and service workers), without duplicates.
    fn interested(&self, origin: &str) -> Vec<Arc<Inbox>> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for c in &self.clients {
            if c.origin == origin
                && let Some(i) = c.inbox.upgrade()
                && seen.insert(i.id())
            {
                out.push(i);
            }
        }
        for v in self.versions.values() {
            let same = self.reg(v.registration).is_some_and(|r| r.origin == origin);
            if same
                && let Some((i, _)) = &v.running
                && seen.insert(i.id())
            {
                out.push(i.clone());
            }
        }
        out
    }

    fn notify(&self, reg_id: u64) {
        let Some(reg) = self.reg(reg_id) else { return };
        let snap = self.snapshot(reg);
        for inbox in self.interested(&reg.origin) {
            inbox.push(AgentMessage::Service(ServiceMessage::Registration(
                snap.clone(),
            )));
        }
    }

    fn set_controller(&mut self, client: usize, version: Option<u64>) {
        if self.clients[client].controller == version {
            return;
        }
        self.clients[client].controller = version;
        let snap = self.snapshot_version(version);
        let c = &self.clients[client];
        if let Some(i) = c.inbox.upgrade() {
            i.push(AgentMessage::Service(ServiceMessage::Controller {
                client: c.id.clone(),
                controller: snap,
            }));
        }
    }

    fn set_state(&mut self, version: u64, state: SwState) {
        if let Some(v) = self.versions.get_mut(&version) {
            v.state = state;
        }
    }

    fn make_redundant(&mut self, version: u64) {
        if let Some(v) = self.versions.get_mut(&version) {
            v.state = SwState::Redundant;
            if let Some((_, c)) = v.running.take() {
                c.terminate();
            }
        }
        self.pending.retain(|_, p| match p {
            Pending::Lifecycle { version: v, .. } => *v != version,
            Pending::Fetch { version: v, .. } => *v != version,
        });
    }

    fn record(&self, reg: &Registration) -> Option<SwRecord> {
        let v = self.versions.get(&reg.active?)?;
        let s = v.script.as_ref()?;
        Some(SwRecord {
            scope: reg.scope.clone(),
            script_url: reg.script_url.clone(),
            module: reg.module,
            update_via_cache: reg.update_via_cache.clone(),
            last_update_check: reg.last_update_check,
            script: (s.url.clone(), s.content_type.clone(), s.body.clone()),
            imported: v
                .imported
                .iter()
                .map(|r| (r.url.clone(), r.content_type.clone(), r.body.clone()))
                .collect(),
            navigation_preload: reg.preload,
            preload_header: reg.preload_header.clone(),
            policies: (!s.policies.csp.is_empty())
                .then(|| serde_json::to_string(&s.policies.csp).ok())
                .flatten()
                .unwrap_or_default(),
        })
    }
}

impl ServiceWorkers {
    /// A registry for `cluster`.
    pub fn new(cluster: &Arc<Cluster>) -> Arc<ServiceWorkers> {
        Arc::new(ServiceWorkers {
            state: Mutex::new(Registry::default()),
            cluster: Arc::downgrade(cluster),
            spawner: Mutex::new(None),
            environment: Mutex::new(None),
            store: Mutex::new(None),
            console_to_stderr: AtomicBool::new(false),
            deadlines: Arc::default(),
            timeout: Mutex::new(EVENT_TIMEOUT),
            watchdog: AtomicBool::new(false),
        })
    }

    /// The registry of `cluster` (created on first use).
    pub fn of(cluster: &Arc<Cluster>) -> Arc<ServiceWorkers> {
        let mut s = lock(&cluster.services);
        match &*s {
            Some(r) => r.clone(),
            None => {
                let r = ServiceWorkers::new(cluster);
                *s = Some(r.clone());
                r
            }
        }
    }

    /// Sets the store registrations persist in.
    pub fn set_store(&self, store: Option<Arc<dyn RegistrationStore>>) {
        *lock(&self.store) = store;
    }

    /// Sets how service worker threads are started and what they use
    /// (fetching, network, storage).
    pub fn set_runtime(&self, spawner: Spawner, environment: Arc<dyn WorkerEnvironment>) {
        *lock(&self.spawner) = Some(spawner);
        *lock(&self.environment) = Some(environment);
    }

    /// Echo service workers' console output to stderr.
    pub fn set_console_to_stderr(&self, on: bool) {
        self.console_to_stderr.store(on, Ordering::Relaxed);
    }

    /// Sets how long an event may stay unsettled before the worker is
    /// terminated (default [`EVENT_TIMEOUT`]).
    pub fn set_event_timeout(&self, timeout: std::time::Duration) {
        *lock(&self.timeout) = timeout;
    }

    /// Watches the deadline of the event `token` (a watchdog thread per
    /// registry, started on first use, terminates workers that miss one).
    fn watch(self: &Arc<Self>, token: u64) {
        let due = std::time::Instant::now() + *lock(&self.timeout);
        let (list, cv) = &*self.deadlines;
        lock(list).push((due, token));
        cv.notify_all();
        if self.watchdog.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak = Arc::downgrade(self);
        let deadlines = self.deadlines.clone();
        let spawned = std::thread::Builder::new()
            .name("rustomium-sw-watchdog".into())
            .spawn(move || {
                let (list, cv) = &*deadlines;
                loop {
                    let mut l = lock(list);
                    let now = std::time::Instant::now();
                    let expired: Vec<u64> = l
                        .iter()
                        .filter(|(due, _)| *due <= now)
                        .map(|(_, t)| *t)
                        .collect();
                    l.retain(|(due, _)| *due > now);
                    let next = l.iter().map(|(due, _)| *due).min();
                    drop(l);
                    let Some(sw) = weak.upgrade() else { return };
                    for token in expired {
                        sw.event_timed_out(token);
                    }
                    drop(sw);
                    let wait = next.map_or(std::time::Duration::from_secs(1), |d| {
                        d.saturating_duration_since(std::time::Instant::now())
                    });
                    let l = lock(list);
                    let _ = cv.wait_timeout(l, wait.max(std::time::Duration::from_millis(1)));
                }
            });
        if spawned.is_err() {
            self.watchdog.store(false, Ordering::Release);
        }
    }

    /// The event `token` missed its deadline: if it is still pending, its
    /// worker is terminated (the worker's thread then fails its events and
    /// sends its fetches to the network, see [`worker_stopped`]).
    fn event_timed_out(&self, token: u64) {
        let control = {
            let mut st = lock(&self.state);
            let version = match st.pending.get(&token) {
                Some(Pending::Lifecycle { version, .. } | Pending::Fetch { version, .. }) => {
                    *version
                }
                None => return,
            };
            st.versions
                .get_mut(&version)
                .and_then(|v| v.running.as_ref().map(|(_, c)| c.clone()))
        };
        if let Some(c) = control {
            c.terminate();
        }
    }

    /// Uses `agent`'s spawner and (explicitly set) environment for service
    /// worker threads unless the embedder set them.
    pub fn adopt_runtime(&self, agent: &AgentContext) {
        if lock(&self.spawner).is_none()
            && let Some(s) = agent.spawner()
        {
            *lock(&self.spawner) = Some(s);
        }
        if lock(&self.environment).is_none()
            && let Some(e) = agent.environment.borrow().clone()
        {
            *lock(&self.environment) = Some(e);
        }
        if agent.console_to_stderr.get() {
            self.console_to_stderr.store(true, Ordering::Relaxed);
        }
    }

    /// Loads `origin`'s stored registrations (once).
    fn ensure_loaded(&self, st: &mut Registry, origin: &str) {
        if !st.loaded.insert(origin.to_owned()) {
            return;
        }
        let Some(store) = lock(&self.store).clone() else {
            return;
        };
        let Some(cluster) = self.cluster.upgrade() else {
            return;
        };
        for r in store.load(origin) {
            if st.registrations.iter().any(|x| x.scope == r.scope) {
                continue;
            }
            let reg_id = cluster.next_id();
            let ver_id = cluster.next_id();
            st.versions.insert(
                ver_id,
                Version {
                    id: ver_id,
                    registration: reg_id,
                    script_url: r.script_url.clone(),
                    module: r.module,
                    update_via_cache: r.update_via_cache.clone(),
                    state: SwState::Activated,
                    script: Some(ScriptResponse {
                        url: r.script.0,
                        content_type: r.script.1,
                        body: r.script.2,
                        policies: crate::policies::Policies {
                            csp: serde_json::from_str(&r.policies).unwrap_or_default(),
                            ..Default::default()
                        },
                        ..ScriptResponse::default()
                    }),
                    imported: r
                        .imported
                        .into_iter()
                        .map(|(url, content_type, body)| ScriptResponse {
                            url,
                            content_type,
                            body,
                            ..ScriptResponse::default()
                        })
                        .collect(),
                    running: None,
                    skip_waiting: false,
                    has_fetch: true,
                    job: None,
                },
            );
            st.registrations.push(Registration {
                id: reg_id,
                origin: origin.to_owned(),
                scope: r.scope,
                script_url: r.script_url,
                module: r.module,
                update_via_cache: r.update_via_cache,
                installing: None,
                waiting: None,
                active: Some(ver_id),
                last_update_check: r.last_update_check,
                preload: r.navigation_preload,
                preload_header: if r.preload_header.is_empty() {
                    "true".into()
                } else {
                    r.preload_header
                },
            });
        }
    }

    /// The inbox of a running version, starting its thread if needed.
    fn ensure_running(&self, st: &mut Registry, version: u64) -> Option<Arc<Inbox>> {
        let cluster = self.cluster.upgrade()?;
        let v = st.versions.get(&version)?;
        if v.state == SwState::Redundant {
            return None;
        }
        if let Some((inbox, control)) = &v.running
            && !inbox.is_closed()
            && !control.is_terminated()
        {
            return Some(inbox.clone());
        }
        let reg = st.reg(v.registration)?;
        let spawner = lock(&self.spawner).clone()?;
        let environment = lock(&self.environment).clone()?;
        let inbox = cluster.new_inbox();
        let control = WorkerControl::new(&inbox);
        let start = WorkerStart {
            id: version,
            url: v.script_url.clone(),
            kind: AgentKind::Service,
            module: v.module,
            name: String::new(),
            credentials: "same-origin".into(),
            origin: reg.origin.clone(),
            secure_context: crate::crypto::url_is_secure(&v.script_url).unwrap_or(false),
            client_url: reg.scope.clone(),
            creator_origin: reg.origin.clone(),
            policies: Default::default(),
            guard: None,
            parent: None,
            inbox: inbox.clone(),
            control: control.clone(),
            cluster: cluster.clone(),
            environment,
            spawner: spawner.clone(),
            console_to_stderr: self.console_to_stderr.load(Ordering::Relaxed),
            scope: Some(reg.scope.clone()),
            script: v.script.clone(),
            worklet: None,
        };
        if !cluster.reserve_worker() {
            return None;
        }
        if spawner(start).is_err() {
            cluster.release_worker();
            return None;
        }
        if let Some(v) = st.versions.get_mut(&version) {
            v.running = Some((inbox.clone(), control));
        }
        Some(inbox)
    }

    // ------------------------------------------------------------ jobs

    /// Starts an Update job for registration `reg` (a new version fetched by
    /// its own thread). `job`: the token and client inbox to answer.
    fn start_update(&self, st: &mut Registry, reg_id: u64, job: Option<(u64, Option<Arc<Inbox>>)>) {
        let Some(reg) = st.reg(reg_id) else { return };
        let params = JobParams {
            script_url: reg.script_url.clone(),
            module: reg.module,
            update_via_cache: reg.update_via_cache.clone(),
        };
        self.start_job(st, reg_id, job, params);
    }

    /// Starts an update of `reg_id` with a job's script URL, type and
    /// `updateViaCache` (the registration keeps its own until the new
    /// version installs: a job that fails changes nothing).
    fn start_job(
        &self,
        st: &mut Registry,
        reg_id: u64,
        job: Option<(u64, Option<Arc<Inbox>>)>,
        params: JobParams,
    ) {
        let Some(cluster) = self.cluster.upgrade() else {
            return;
        };
        if st.reg(reg_id).is_none() {
            return;
        }
        let id = cluster.next_id();
        let version = Version {
            id,
            registration: reg_id,
            script_url: params.script_url,
            module: params.module,
            update_via_cache: params.update_via_cache,
            state: SwState::Parsed,
            script: None,
            imported: Vec::new(),
            running: None,
            skip_waiting: false,
            has_fetch: false,
            job: job.clone(),
        };
        st.versions.insert(id, version);
        if let Some(r) = st.reg_mut(reg_id) {
            r.last_update_check = now_ms();
        }
        if self.ensure_running(st, id).is_none() {
            st.versions.remove(&id);
            if let Some((token, Some(inbox))) = job {
                inbox.push(AgentMessage::Service(ServiceMessage::JobDone {
                    token,
                    result: Err((
                        "TypeError".into(),
                        "The service worker could not be started.".into(),
                    )),
                }));
            }
            self.remove_if_empty(st, reg_id);
        }
    }

    fn finish_job(&self, st: &mut Registry, version: u64, result: Result<bool, (String, String)>) {
        let Some(v) = st.versions.get_mut(&version) else {
            return;
        };
        let Some((token, inbox)) = v.job.take() else {
            return;
        };
        let reg_id = v.registration;
        let snapshot = st.reg(reg_id).map(|r| st.snapshot(r));
        if let Some(inbox) = inbox {
            inbox.push(AgentMessage::Service(ServiceMessage::JobDone {
                token,
                result: result.map(|ok| if ok { snapshot } else { None }),
            }));
        }
    }

    fn remove_if_empty(&self, st: &mut Registry, reg_id: u64) {
        let empty = st
            .reg(reg_id)
            .is_some_and(|r| r.installing.is_none() && r.waiting.is_none() && r.active.is_none());
        if empty {
            let Some(pos) = st.registrations.iter().position(|r| r.id == reg_id) else {
                return;
            };
            let reg = st.registrations.remove(pos);
            if let Some(store) = lock(&self.store).clone() {
                store.delete(&reg.origin, &reg.scope);
            }
            for inbox in st.interested(&reg.origin) {
                inbox.push(AgentMessage::Service(ServiceMessage::Unregistered {
                    registration: reg.id,
                }));
            }
        }
    }

    /// Activate when possible: there is a waiting worker and the active
    /// one (if any) controls no client, or `skipWaiting()` was called.
    fn try_activate(&self, st: &mut Registry, reg_id: u64) {
        let Some(reg) = st.reg(reg_id) else { return };
        let Some(waiting) = reg.waiting else { return };
        if reg.installing == Some(waiting) {
            return;
        }
        let old = reg.active;
        let skip = st.versions.get(&waiting).is_some_and(|v| v.skip_waiting);
        let in_use = old.is_some_and(|a| st.clients.iter().any(|c| c.controller == Some(a)));
        if in_use && !skip {
            return;
        }
        if old.is_some_and(|a| {
            st.pending
                .values()
                .any(|p| matches!(p, Pending::Lifecycle { version, .. } if *version == a))
        }) {
            return;
        }
        if let Some(a) = old {
            st.make_redundant(a);
        }
        if let Some(r) = st.reg_mut(reg_id) {
            r.active = Some(waiting);
            r.waiting = None;
        }
        st.set_state(waiting, SwState::Activating);
        // Clients of the old worker are now controlled by the new one.
        if let Some(a) = old {
            for i in 0..st.clients.len() {
                if st.clients[i].controller == Some(a) {
                    st.set_controller(i, Some(waiting));
                }
            }
        }
        st.notify(reg_id);
        self.dispatch_lifecycle(st, waiting, "activate");
    }

    fn dispatch_lifecycle(&self, st: &mut Registry, version: u64, kind: &str) {
        let Some(cluster) = self.cluster.upgrade() else {
            return;
        };
        let token = cluster.next_id();
        st.pending.insert(
            token,
            Pending::Lifecycle {
                version,
                kind: kind.to_owned(),
            },
        );
        match self.ensure_running(st, version) {
            Some(inbox) => {
                inbox.push(AgentMessage::Service(ServiceMessage::Lifecycle {
                    kind: kind.to_owned(),
                    token,
                }));
                if let Some(me) = lock(&cluster.services).clone() {
                    me.watch(token);
                }
            }
            None => {
                st.pending.remove(&token);
                self.lifecycle_finished(st, version, kind, false);
            }
        }
    }

    fn lifecycle_finished(&self, st: &mut Registry, version: u64, kind: &str, ok: bool) {
        let Some(reg_id) = st.versions.get(&version).map(|v| v.registration) else {
            return;
        };
        match (kind, ok) {
            ("install", true) => {
                st.set_state(version, SwState::Installed);
                if let Some(r) = st.reg_mut(reg_id) {
                    if r.installing == Some(version) {
                        r.installing = None;
                    }
                    if let Some(w) = r.waiting.replace(version)
                        && w != version
                    {
                        st.make_redundant(w);
                    }
                }
                st.notify(reg_id);
                self.try_activate(st, reg_id);
            }
            ("install", false) => {
                if let Some(r) = st.reg_mut(reg_id)
                    && r.installing == Some(version)
                {
                    r.installing = None;
                }
                st.make_redundant(version);
                st.notify(reg_id);
                self.remove_if_empty(st, reg_id);
            }
            ("activate", _) => {
                // A failed activate handler still activates (the spec
                // ignores the result).
                st.set_state(version, SwState::Activated);
                st.notify(reg_id);
                if let Some(store) = lock(&self.store).clone()
                    && let Some(reg) = st.reg(reg_id)
                    && let Some(rec) = st.record(reg)
                {
                    store.save(&reg.origin, rec);
                }
                // A worker that was waiting meanwhile may activate now.
                self.try_activate(st, reg_id);
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------ public API (embedders)

    /// The active version that would handle a navigation to `url` (if its
    /// script has a fetch handler), loading stored registrations first.
    pub fn controller_for_navigation(&self, url: &str) -> Option<u64> {
        let origin = origin_of(url)?;
        let mut st = lock(&self.state);
        self.ensure_loaded(&mut st, &origin);
        let reg = st.matching(url)?;
        let v = st.versions.get(&reg.active?)?;
        (v.has_fetch && matches!(v.state, SwState::Activated | SwState::Activating)).then_some(v.id)
    }

    /// The controller of the client(s) of the agent with inbox `inbox_id`
    /// (its top-level realm), if it has a fetch handler.
    pub fn controller_of_agent(&self, inbox_id: u64) -> Option<u64> {
        let st = lock(&self.state);
        let c = st
            .clients
            .iter()
            .filter(|c| c.inbox_id == inbox_id && !c.nested)
            .min_by_key(|c| c.seq)?;
        let v = st.versions.get(&c.controller?)?;
        (v.has_fetch && v.state != SwState::Redundant).then_some(v.id)
    }

    /// The client id of the top-level realm of the agent with `inbox_id`.
    pub fn client_id_of_agent(&self, inbox_id: u64) -> Option<String> {
        let st = lock(&self.state);
        st.clients
            .iter()
            .filter(|c| c.inbox_id == inbox_id && !c.nested)
            .min_by_key(|c| c.seq)
            .map(|c| c.id.clone())
    }

    /// The client id of the realm of the agent with `inbox_id` whose
    /// document is at `url` (a nested document's realm, say), and its
    /// controller if that has a fetch handler.
    pub fn client_of_agent_url(&self, inbox_id: u64, url: &str) -> Option<(String, Option<u64>)> {
        let st = lock(&self.state);
        let c = st
            .clients
            .iter()
            .filter(|c| c.inbox_id == inbox_id && c.current_url == url)
            .max_by_key(|c| c.seq)?;
        let controller = c
            .controller
            .and_then(|v| st.versions.get(&v))
            .filter(|v| v.has_fetch && v.state != SwState::Redundant)
            .map(|v| v.id);
        Some((c.id.clone(), controller))
    }

    /// Dispatches a `fetch` event to `version`; `callback` gets the answer
    /// (on another thread). Starts the worker if needed; falls back to the
    /// network (`None`) when it cannot run.
    pub fn dispatch_fetch(
        &self,
        version: u64,
        request: NetRequest,
        client: String,
        navigate: bool,
        callback: FetchCallback,
    ) {
        self.dispatch_fetch_with_preload(version, request, client, navigate, false, callback);
    }

    /// Like [`ServiceWorkers::dispatch_fetch`]; with `preload`, the event's
    /// `preloadResponse` waits for [`ServiceWorkers::deliver_preload`] with
    /// the returned token. Returns `None` when the event was not dispatched
    /// (the callback already got `None`).
    pub fn dispatch_fetch_with_preload(
        &self,
        version: u64,
        request: NetRequest,
        client: String,
        navigate: bool,
        preload: bool,
        callback: FetchCallback,
    ) -> Option<u64> {
        let Some(cluster) = self.cluster.upgrade() else {
            callback(None);
            return None;
        };
        let token = cluster.next_id();
        let mut st = lock(&self.state);
        let Some(inbox) = self.ensure_running(&mut st, version) else {
            drop(st);
            callback(None);
            return None;
        };
        st.pending
            .insert(token, Pending::Fetch { version, callback });
        drop(st);
        let resulting_client = if navigate {
            format!("{:016x}-nav", token)
        } else {
            String::new()
        };
        inbox.push(AgentMessage::Service(ServiceMessage::Fetch {
            token,
            request,
            client,
            navigate,
            resulting_client,
            preload,
        }));
        if let Some(me) = lock(&cluster.services).clone() {
            me.watch(token);
        }
        Some(token)
    }

    /// The navigation preload header value of `version`'s registration, if
    /// navigation preload is enabled (the embedder then fetches the
    /// navigation with `Service-Worker-Navigation-Preload: <value>` in
    /// parallel with the fetch event).
    pub fn navigation_preload(&self, version: u64) -> Option<String> {
        let st = lock(&self.state);
        let reg = st.reg(st.versions.get(&version)?.registration)?;
        reg.preload.then(|| reg.preload_header.clone())
    }

    /// The navigation preload response for the fetch event `token` (`None`:
    /// the preload failed; `preloadResponse` resolves with `undefined`).
    pub fn deliver_preload(&self, token: u64, response: Option<NetResponse>) {
        let inbox = {
            let st = lock(&self.state);
            let Some(Pending::Fetch { version, .. }) = st.pending.get(&token) else {
                return;
            };
            st.versions
                .get(version)
                .and_then(|v| v.running.as_ref().map(|(i, _)| i.clone()))
        };
        if let Some(inbox) = inbox {
            inbox.push(AgentMessage::Service(ServiceMessage::Preload {
                token,
                response,
            }));
        }
    }

    /// Soft update (on navigation): checks the registration of `url` for a
    /// new script if the last check is older than [`UPDATE_INTERVAL_MS`].
    pub fn soft_update(&self, url: &str) {
        let mut st = lock(&self.state);
        let Some(reg) = st.matching(url) else { return };
        let due = now_ms() - reg.last_update_check >= UPDATE_INTERVAL_MS;
        let busy = reg.installing.is_some()
            || st
                .versions
                .values()
                .any(|v| v.registration == reg.id && v.state == SwState::Parsed);
        if !due || busy {
            return;
        }
        let (id, origin, scope) = (reg.id, reg.origin.clone(), reg.scope.clone());
        if let Some(store) = lock(&self.store).clone() {
            store.touch(&origin, &scope, now_ms());
        }
        self.start_update(&mut st, id, None);
    }

    /// The snapshot of every registration (tests, tools).
    pub fn registrations(&self) -> Vec<RegSnapshot> {
        let st = lock(&self.state);
        st.registrations.iter().map(|r| st.snapshot(r)).collect()
    }

    /// Stops every running service worker (the embedder shuts down).
    pub fn terminate_all(&self) {
        let mut st = lock(&self.state);
        for v in st.versions.values_mut() {
            if let Some((_, c)) = v.running.take() {
                c.terminate();
            }
        }
    }

    /// An agent went away: its clients are removed (which may let a waiting
    /// worker activate) and its pending fetches fall back.
    pub fn agent_gone(&self, inbox_id: u64) {
        self.clients_gone(|c| c.inbox_id == inbox_id);
    }

    /// Removes the clients `gone` matches (which may let a waiting worker
    /// activate).
    fn clients_gone(&self, gone: impl Fn(&Client) -> bool) {
        let mut st = lock(&self.state);
        let had: Vec<u64> = st
            .clients
            .iter()
            .filter(|c| gone(c))
            .filter_map(|c| c.controller)
            .collect();
        let was_client = st.clients.iter().any(&gone);
        st.clients.retain(|c| !gone(c));
        // Without clients, running service workers stop (they start again
        // on demand); a worker stuck in an endless lifecycle event does not
        // outlive its pages. Workers answering fetches keep running.
        if was_client && !st.clients.iter().any(|c| c.inbox.strong_count() > 0) {
            let busy: HashSet<u64> = st
                .pending
                .values()
                .filter_map(|p| match p {
                    Pending::Fetch { version, .. } => Some(*version),
                    Pending::Lifecycle { .. } => None,
                })
                .collect();
            for v in st.versions.values_mut() {
                if !busy.contains(&v.id)
                    && let Some((_, c)) = v.running.take()
                {
                    c.terminate();
                }
            }
        }
        let regs: Vec<u64> = had
            .iter()
            .filter_map(|v| st.versions.get(v).map(|v| v.registration))
            .collect();
        for r in regs {
            self.try_activate(&mut st, r);
        }
    }
}

// ------------------------------------------------------------ the service worker thread's side

/// The registry and version of a service worker agent.
fn sw_of(agent: &AgentContext) -> Option<(Arc<ServiceWorkers>, u64)> {
    if agent.kind() != AgentKind::Service {
        return None;
    }
    let version = agent.service.borrow().version?;
    let registry = lock(&agent.cluster().services).clone()?;
    Some((registry, version))
}

/// The service worker's script was fetched: identical updates are dropped
/// (the worker is terminated).
pub fn script_loaded(agent: &AgentContext, script: &ScriptResponse) {
    let Some((sw, version)) = sw_of(agent) else {
        return;
    };
    let mut st = lock(&sw.state);
    let Some(v) = st.versions.get(&version) else {
        return;
    };
    if v.state != SwState::Parsed {
        return;
    }
    let reg_id = v.registration;
    // The maximum scope: the script's directory, or the path of its
    // `Service-Worker-Allowed` header (resolved against the script URL;
    // it must stay same-origin).
    let scope = st.reg(reg_id).map(|r| r.scope.clone()).unwrap_or_default();
    if let Err(message) = max_scope_allows(
        &script.url,
        script.service_worker_allowed.as_deref(),
        &scope,
    ) {
        sw.finish_job(&mut st, version, Err(("SecurityError".into(), message)));
        if let Some(v) = st.versions.remove(&version)
            && let Some((_, c)) = v.running
        {
            c.terminate();
        }
        sw.remove_if_empty(&mut st, reg_id);
        return;
    }
    let identical = st
        .reg(reg_id)
        .and_then(|r| {
            [r.installing, r.waiting, r.active]
                .into_iter()
                .flatten()
                .filter(|id| *id != version)
                .filter_map(|id| st.versions.get(&id))
                .next()
        })
        .and_then(|newest| newest.script.as_ref())
        .is_some_and(|s| s.url == script.url && s.body == script.body);
    if identical {
        sw.finish_job(&mut st, version, Ok(true));
        if let Some(v) = st.versions.remove(&version)
            && let Some((_, c)) = v.running
        {
            c.terminate();
        }
        return;
    }
    if let Some(v) = st.versions.get_mut(&version) {
        v.script = Some(script.clone());
    }
}

/// Checks a registration's scope against the maximum scope of its script
/// at `script_url` (with the `Service-Worker-Allowed` header value, if
/// any); `Err` is the `SecurityError` message.
fn max_scope_allows(script_url: &str, allowed: Option<&str>, scope: &str) -> Result<(), String> {
    let script = rustomium_url::Url::parse(script_url)
        .map_err(|_| "Failed to register a ServiceWorker: Invalid script URL.".to_owned())?;
    let max = match allowed.map(str::trim).filter(|a| !a.is_empty()) {
        Some(a) => {
            let u = script.join(a).map_err(|_| {
                format!("Failed to register a ServiceWorker: The Service-Worker-Allowed header value '{a}' is invalid.")
            })?;
            if u.origin() != script.origin() {
                return Err(format!(
                    "Failed to register a ServiceWorker: The Service-Worker-Allowed header value '{a}' is not same-origin with the script."
                ));
            }
            u.pathname().to_owned()
        }
        None => script
            .join("./")
            .map(|u| u.pathname().to_owned())
            .unwrap_or_default(),
    };
    let scope_path = rustomium_url::Url::parse(scope)
        .map(|u| u.pathname().to_owned())
        .unwrap_or_default();
    if scope_path.starts_with(&max) {
        Ok(())
    } else {
        Err(format!(
            "Failed to register a ServiceWorker: The path of the provided scope ('{scope_path}') is not under the max scope allowed ('{max}'). Adjust the scope, move the Service Worker script, or use the Service-Worker-Allowed HTTP header to allow the scope."
        ))
    }
}

/// The service worker's script could not be fetched: the job fails.
pub fn script_failed(agent: &AgentContext, error: &str) {
    let Some((sw, version)) = sw_of(agent) else {
        return;
    };
    let mut st = lock(&sw.state);
    let Some(v) = st.versions.get(&version) else {
        return;
    };
    if v.state != SwState::Parsed {
        return;
    }
    let reg_id = v.registration;
    sw.finish_job(
        &mut st,
        version,
        Err((
            "TypeError".into(),
            format!("Failed to register a ServiceWorker: {error}"),
        )),
    );
    st.versions.remove(&version);
    sw.remove_if_empty(&mut st, reg_id);
}

/// The service worker's script ran: a new version starts installing.
pub fn script_evaluated(vm: &mut Vm) {
    let Some(agent) = super::agent(vm) else {
        return;
    };
    let has_fetch = crate::view::call_hook(vm, "swEvaluated", &[])
        .ok()
        .flatten()
        .is_none_or(|v| v.to_boolean());
    let Some((sw, version)) = sw_of(&agent) else {
        return;
    };
    let mut st = lock(&sw.state);
    let Some(v) = st.versions.get_mut(&version) else {
        return;
    };
    if v.state != SwState::Parsed {
        if v.script.is_some() {
            v.has_fetch = has_fetch;
        }
        return;
    }
    v.has_fetch = has_fetch;
    let reg_id = v.registration;
    let (script_url, module, update_via_cache) =
        (v.script_url.clone(), v.module, v.update_via_cache.clone());
    if let Some(r) = st.reg_mut(reg_id) {
        r.script_url = script_url;
        r.module = module;
        r.update_via_cache = update_via_cache;
        if let Some(old) = r.installing.replace(version)
            && old != version
        {
            st.make_redundant(old);
        }
    }
    st.set_state(version, SwState::Installing);
    sw.finish_job(&mut st, version, Ok(true));
    st.notify(reg_id);
    sw.dispatch_lifecycle(&mut st, version, "install");
}

/// Whether the service worker still has events to finish (it is kept
/// alive meanwhile).
pub fn has_pending_work(agent: &AgentContext) -> bool {
    let Some((sw, version)) = sw_of(agent) else {
        return false;
    };
    let st = lock(&sw.state);
    st.pending.values().any(|p| match p {
        Pending::Lifecycle { version: v, .. } | Pending::Fetch { version: v, .. } => *v == version,
    })
}

/// The service worker thread stops: unanswered fetches fall back to the
/// network and unfinished lifecycle events fail.
pub fn worker_stopped(agent: &AgentContext) {
    let Some((sw, version)) = sw_of(agent) else {
        return;
    };
    let mut st = lock(&sw.state);
    if let Some(v) = st.versions.get_mut(&version)
        && v.running
            .as_ref()
            .is_some_and(|(i, _)| i.id() == agent.inbox.id())
    {
        v.running = None;
    }
    let tokens: Vec<u64> = st
        .pending
        .iter()
        .filter(|(_, p)| match p {
            Pending::Lifecycle { version: v, .. } | Pending::Fetch { version: v, .. } => {
                *v == version
            }
        })
        .map(|(t, _)| *t)
        .collect();
    let mut callbacks = Vec::new();
    let mut lifecycles = Vec::new();
    for t in tokens {
        match st.pending.remove(&t) {
            Some(Pending::Fetch { callback, .. }) => callbacks.push(callback),
            Some(Pending::Lifecycle { version, kind }) => lifecycles.push((version, kind)),
            None => {}
        }
    }
    for (v, k) in lifecycles {
        sw.lifecycle_finished(&mut st, v, &k, false);
    }
    drop(st);
    for cb in callbacks {
        cb(None);
    }
}

/// A script imported by the service worker (`importScripts`), served from
/// the stored copy once installed.
pub(crate) fn cached_script(agent: &AgentContext, url: &str) -> Option<ScriptResponse> {
    let (sw, version) = sw_of(agent)?;
    let st = lock(&sw.state);
    let v = st.versions.get(&version)?;
    v.imported.iter().find(|s| s.url == url).cloned()
}

/// Records a script imported during the service worker's evaluation.
pub(crate) fn record_imported_script(agent: &AgentContext, script: &ScriptResponse) {
    let Some((sw, version)) = sw_of(agent) else {
        return;
    };
    let mut st = lock(&sw.state);
    if let Some(v) = st.versions.get_mut(&version)
        && !v.imported.iter().any(|s| s.url == script.url)
    {
        v.imported.push(script.clone());
    }
}

// ------------------------------------------------------------ per agent state

/// Service worker client state of an agent.
#[derive(Debug, Default)]
pub struct ClientState {
    /// Realms that are clients (with their client ids).
    realms: Vec<(RealmId, String)>,
    /// Pending jobs: token → realm.
    jobs: HashMap<u64, RealmId>,
    /// Service worker agents: their version.
    version: Option<u64>,
}

impl ClientState {
    pub(crate) fn set_version(&mut self, version: u64) {
        self.version = Some(version);
    }
}

fn registry_of(agent: &AgentContext) -> Arc<ServiceWorkers> {
    let r = ServiceWorkers::of(&agent.cluster());
    r.adopt_runtime(agent);
    r
}

fn realm_origin(vm: &Vm) -> String {
    super::realm_origin(vm)
}

/// Whether a client at this origin/URL is a secure context for service
/// workers (potentially trustworthy URL).
fn trustworthy(url: &str) -> bool {
    crate::crypto::url_is_secure(url) == Some(true)
}

// ------------------------------------------------------------ JS values

fn worker_value(vm: &mut Vm, w: &Option<WorkerSnapshot>) -> Value {
    match w {
        None => Value::Null,
        Some(w) => {
            let a = vm.new_array(vec![
                Value::Number(w.id as f64),
                Value::str(&w.script_url),
                Value::str(w.state.name()),
            ]);
            vm.root(&Value::Object(a));
            Value::Object(a)
        }
    }
}

fn reg_value(vm: &mut Vm, r: &RegSnapshot) -> Value {
    let i = worker_value(vm, &r.installing);
    let w = worker_value(vm, &r.waiting);
    let a = worker_value(vm, &r.active);
    let o = vm.new_array(vec![
        Value::Number(r.id as f64),
        Value::str(&r.scope),
        Value::str(&r.update_via_cache),
        i,
        w,
        a,
    ]);
    vm.root(&Value::Object(o));
    Value::Object(o)
}

fn string(vm: &mut Vm, v: &Value) -> JsResult<String> {
    Ok(vm.to_string(v)?.to_rust_string())
}

fn type_error(vm: &mut Vm, msg: &str) -> oxide_js::vm::Throw {
    vm.type_error(msg)
}

fn security_error(vm: &mut Vm, msg: &str) -> oxide_js::vm::Throw {
    crate::rt::dom_exception(vm, "SecurityError", msg)
}

/// The window realm `realm` was discarded (its frame navigated away or
/// was removed): it is no longer a client.
pub(crate) fn discard_client_realm(vm: &Vm, realm: RealmId) -> bool {
    let Some(agent) = super::agent(vm) else {
        return false;
    };
    let id = {
        let mut svc = agent.service.borrow_mut();
        let Some(i) = svc.realms.iter().position(|(r, _)| *r == realm) else {
            return false;
        };
        svc.realms.remove(i).1
    };
    agent.service.borrow_mut().jobs.retain(|_, r| *r != realm);
    let sw = lock(&agent.cluster().services).clone();
    if let Some(sw) = sw {
        sw.clients_gone(|c| c.id == id);
    }
    true
}

/// The document of the window realm `realm` changed its URL without
/// navigating (`pushState`, fragments): its client is still found by it
/// (its creation URL and controller stay).
pub(crate) fn client_url_changed(vm: &Vm, realm: RealmId, url: &str) {
    let Some(agent) = super::agent(vm) else {
        return;
    };
    let Some(id) = agent
        .service
        .borrow()
        .realms
        .iter()
        .find(|(r, _)| *r == realm)
        .map(|(_, id)| id.clone())
    else {
        return;
    };
    let sw = lock(&agent.cluster().services).clone();
    if let Some(sw) = sw {
        let mut st = lock(&sw.state);
        for c in st.clients.iter_mut().filter(|c| c.id == id) {
            c.current_url = url.to_owned();
        }
    }
}

/// The initial `about:blank` document of the window realm `realm` was
/// replaced by a document that reuses its Window: if the realm was a
/// client, it becomes the new document's client (its URL and controller
/// are those of the new document).
pub(crate) fn replace_client_document(vm: &mut Vm, realm: RealmId) {
    if !discard_client_realm(vm, realm) {
        return;
    }
    let saved = vm.realm;
    vm.realm = realm;
    become_client_at_startup(vm);
    vm.realm = saved;
}

/// Registers the current realm as a client (once); returns its id.
fn ensure_client(vm: &mut Vm, agent: &AgentContext, sw: &ServiceWorkers) -> String {
    let realm = vm.realm;
    if let Some((_, id)) = agent
        .service
        .borrow()
        .realms
        .iter()
        .find(|(r, _)| *r == realm)
    {
        return id.clone();
    }
    let url = crate::frames::current_window(vm)
        .and_then(|w| w.document.get())
        .and_then(|d| {
            env(vm)
                .dom
                .borrow()
                .document_data(d)
                .and_then(|dd| dd.url.as_ref().map(|u| u.to_string()))
        })
        .unwrap_or_else(|| env(vm).url.borrow().clone());
    let origin = realm_origin(vm);
    let nested = crate::frames::current_window(vm).is_some_and(|w| w.frame.is_some());
    let id = format!(
        "{:08x}-{:04x}-4{:03x}-8{:03x}-{:012x}",
        agent.inbox.id() as u32,
        (realm & 0xffff),
        agent.inbox.id() >> 32 & 0xfff,
        realm >> 16 & 0xfff,
        agent.inbox.id() ^ ((realm as u64) << 20)
    );
    agent.service.borrow_mut().realms.push((realm, id.clone()));
    let mut st = lock(&sw.state);
    sw.ensure_loaded(&mut st, &origin);
    let controller = if trustworthy(&url) {
        st.matching(&url).and_then(|r| r.active).filter(|v| {
            st.versions
                .get(v)
                .is_some_and(|v| v.state != SwState::Redundant)
        })
    } else {
        None
    };
    st.seq += 1;
    let seq = st.seq;
    st.clients.push(Client {
        id: id.clone(),
        current_url: url.clone(),
        url,
        origin,
        inbox: Arc::downgrade(&agent.inbox),
        inbox_id: agent.inbox.id(),
        controller,
        nested,
        seq,
    });
    id
}

/// Makes the current window realm a service worker client at start-up
/// (its controller is decided now, as at its creation), without loading
/// the workers prelude (see `super::install_workers_prelude`): `http(s)`
/// documents in a secure context.
pub(crate) fn become_client_at_startup(vm: &mut Vm) {
    let Some(agent) = super::agent(vm) else {
        return;
    };
    let origin = realm_origin(vm);
    if !trustworthy(&origin) {
        return;
    }
    let sw = registry_of(&agent);
    ensure_client(vm, &agent, &sw);
}

fn need(vm: &mut Vm) -> JsResult<Rc<AgentContext>> {
    super::need_agent(vm)
}

/// `N.swRegister(scriptURL, scope, type, updateViaCache)`: validates and
/// starts a Register job; returns its token (the result comes as a
/// `sw-job` delivery).
pub(crate) fn n_register(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need(vm)?;
    let sw = registry_of(&agent);
    let script = string(vm, &c.arg(0))?;
    let scope_arg = match c.arg(1) {
        Value::Undefined | Value::Null => None,
        v => Some(string(vm, &v)?),
    };
    let module = string(vm, &c.arg(2))? == "module";
    let update_via_cache = string(vm, &c.arg(3))?;
    let client_origin = realm_origin(vm);
    let client_url = env(vm).url.borrow().clone();
    if !trustworthy(&client_url) {
        return Err(security_error(
            vm,
            "Failed to register a ServiceWorker: The document is not in a secure context.",
        ));
    }
    let bad_path = |u: &rustomium_url::Url| {
        let p = u.pathname().to_ascii_lowercase();
        p.contains("%2f") || p.contains("%5c")
    };
    let Ok(script_url) = rustomium_url::Url::parse(&script) else {
        return Err(type_error(
            vm,
            "Failed to register a ServiceWorker: Invalid script URL.",
        ));
    };
    if !matches!(script_url.scheme(), "http" | "https") {
        return Err(type_error(
            vm,
            "Failed to register a ServiceWorker: The URL protocol of the script is not supported.",
        ));
    }
    if bad_path(&script_url) {
        return Err(type_error(
            vm,
            "Failed to register a ServiceWorker: The script URL path contains an escaped slash.",
        ));
    }
    let scope = match &scope_arg {
        Some(s) => rustomium_url::Url::parse(s).ok(),
        None => script_url.join("./").ok(),
    };
    let Some(scope) = scope else {
        return Err(type_error(
            vm,
            "Failed to register a ServiceWorker: Invalid scope URL.",
        ));
    };
    if !matches!(scope.scheme(), "http" | "https") {
        return Err(type_error(
            vm,
            "Failed to register a ServiceWorker: The URL protocol of the scope is not supported.",
        ));
    }
    if bad_path(&scope) {
        return Err(type_error(
            vm,
            "Failed to register a ServiceWorker: The scope URL path contains an escaped slash.",
        ));
    }
    if script_url.origin().ascii_serialization() != client_origin
        || scope.origin().ascii_serialization() != client_origin
    {
        return Err(security_error(
            vm,
            "Failed to register a ServiceWorker: The origin of the script or scope does not match the current origin.",
        ));
    }
    if crate::csp::worker(vm, &mut script_url.href(), &mut None) {
        return Err(security_error(
            vm,
            "Failed to register a ServiceWorker: The Content Security Policy of the document does not allow the script.",
        ));
    }
    // The maximum scope (the script's directory, or its
    // Service-Worker-Allowed header) is checked when the script arrives.
    let script_href = without_fragment(&script_url.href());
    let scope_href = without_fragment(&scope.href());
    let realm = vm.realm;
    ensure_client(vm, &agent, &sw);
    let Some(cluster) = sw.cluster.upgrade() else {
        return Ok(Value::Undefined);
    };
    let token = cluster.next_id();
    agent.service.borrow_mut().jobs.insert(token, realm);
    let mut st = lock(&sw.state);
    sw.ensure_loaded(&mut st, &client_origin);
    let existing = st
        .registrations
        .iter()
        .find(|r| r.scope == scope_href)
        .map(|r| r.id);
    let reg_id = match existing {
        Some(id) => {
            let same = {
                let r = st.reg(id).expect("found");
                let newest = st.newest(r);
                newest.is_some_and(|v| v.script_url == script_href)
                    && r.module == module
                    && r.update_via_cache == update_via_cache
            };
            if same {
                let snap = st.reg(id).map(|r| st.snapshot(r));
                agent
                    .inbox
                    .push(AgentMessage::Service(ServiceMessage::JobDone {
                        token,
                        result: Ok(snap),
                    }));
                return Ok(Value::Number(token as f64));
            }
            // The registration takes the job's values only when the new
            // version installs (HTML SW "Install", step "update via cache
            // mode"): a job that fails leaves it unchanged.
            let params = JobParams {
                script_url: script_href,
                module,
                update_via_cache,
            };
            sw.start_job(
                &mut st,
                id,
                Some((token, Some(agent.inbox.clone()))),
                params,
            );
            return Ok(Value::Number(token as f64));
        }
        None => {
            let id = cluster.next_id();
            st.registrations.push(Registration {
                id,
                origin: client_origin,
                scope: scope_href,
                script_url: script_href,
                module,
                update_via_cache,
                installing: None,
                waiting: None,
                active: None,
                last_update_check: 0,
                preload: false,
                preload_header: "true".into(),
            });
            id
        }
    };
    sw.start_update(&mut st, reg_id, Some((token, Some(agent.inbox.clone()))));
    Ok(Value::Number(token as f64))
}

/// `N.swCall(op, arg)`: queries and operations of the container, the
/// registration objects and the service worker global.
pub(crate) fn n_call(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need(vm)?;
    let sw = registry_of(&agent);
    let op = string(vm, &c.arg(0))?;
    match op.as_str() {
        "client" => {
            let id = ensure_client(vm, &agent, &sw);
            let st = lock(&sw.state);
            let controller = st
                .clients
                .iter()
                .find(|c| c.id == id)
                .and_then(|c| st.snapshot_version(c.controller));
            drop(st);
            let ctl = worker_value(vm, &controller);
            Ok(Value::Object(vm.new_array(vec![Value::str(&id), ctl])))
        }
        "getRegistration" => {
            let url = string(vm, &c.arg(1))?;
            let origin = realm_origin(vm);
            if origin_of(&url).as_deref() != Some(origin.as_str()) {
                return Err(security_error(
                    vm,
                    "Failed to get a ServiceWorkerRegistration: The origin of the provided documentURL does not match the current origin.",
                ));
            }
            let mut st = lock(&sw.state);
            sw.ensure_loaded(&mut st, &origin);
            let snap = st.matching(&url).map(|r| st.snapshot(r));
            drop(st);
            Ok(match snap {
                Some(s) => reg_value(vm, &s),
                None => Value::Undefined,
            })
        }
        "getRegistrations" => {
            let origin = realm_origin(vm);
            let mut st = lock(&sw.state);
            sw.ensure_loaded(&mut st, &origin);
            let snaps: Vec<RegSnapshot> = st
                .registrations
                .iter()
                .filter(|r| r.origin == origin)
                .map(|r| st.snapshot(r))
                .collect();
            drop(st);
            let list: Vec<Value> = snaps.iter().map(|s| reg_value(vm, s)).collect();
            Ok(Value::Object(vm.new_array(list)))
        }
        "update" => {
            let reg_id = super::id_arg(vm, &c.arg(1))?;
            let Some(cluster) = sw.cluster.upgrade() else {
                return Ok(Value::Undefined);
            };
            let token = cluster.next_id();
            let realm = vm.realm;
            agent.service.borrow_mut().jobs.insert(token, realm);
            let mut st = lock(&sw.state);
            match st.reg(reg_id) {
                None => {
                    agent
                        .inbox
                        .push(AgentMessage::Service(ServiceMessage::JobDone {
                            token,
                            result: Err((
                                "InvalidStateError".into(),
                                "The registration was unregistered.".into(),
                            )),
                        }));
                }
                Some(r) if r.installing.is_some() => {
                    let snap = st.snapshot(r);
                    agent
                        .inbox
                        .push(AgentMessage::Service(ServiceMessage::JobDone {
                            token,
                            result: Ok(Some(snap)),
                        }));
                }
                Some(_) => {
                    sw.start_update(&mut st, reg_id, Some((token, Some(agent.inbox.clone()))))
                }
            }
            Ok(Value::Number(token as f64))
        }
        "unregister" => {
            let reg_id = super::id_arg(vm, &c.arg(1))?;
            let mut st = lock(&sw.state);
            let Some(pos) = st.registrations.iter().position(|r| r.id == reg_id) else {
                return Ok(Value::Bool(false));
            };
            let reg = st.registrations.remove(pos);
            if let Some(store) = lock(&sw.store).clone() {
                store.delete(&reg.origin, &reg.scope);
            }
            // Workers no client uses become redundant now; the controller
            // of existing clients stays until they go away.
            for v in [reg.installing, reg.waiting, reg.active]
                .into_iter()
                .flatten()
            {
                let used = st.clients.iter().any(|c| c.controller == Some(v));
                if !used {
                    st.make_redundant(v);
                }
            }
            let snap = RegSnapshot {
                id: reg.id,
                scope: reg.scope.clone(),
                update_via_cache: reg.update_via_cache.clone(),
                installing: st.snapshot_version(reg.installing),
                waiting: st.snapshot_version(reg.waiting),
                active: st.snapshot_version(reg.active),
            };
            for inbox in st.interested(&reg.origin) {
                inbox.push(AgentMessage::Service(ServiceMessage::Registration(
                    snap.clone(),
                )));
                inbox.push(AgentMessage::Service(ServiceMessage::Unregistered {
                    registration: reg.id,
                }));
            }
            Ok(Value::Bool(true))
        }
        // NavigationPreloadManager: [enabled, header value] of a
        // registration; `enable`/`disable` need an active worker.
        "preloadState" | "preloadEnable" | "preloadDisable" | "preloadHeader" => {
            let reg_id = super::id_arg(vm, &c.arg(1))?;
            let header = match op.as_str() {
                "preloadHeader" => Some(string(vm, &c.arg(2))?),
                _ => None,
            };
            let mut st = lock(&sw.state);
            let Some(r) = st.reg(reg_id) else {
                drop(st);
                return Err(crate::rt::dom_exception(
                    vm,
                    "InvalidStateError",
                    "The registration was unregistered.",
                ));
            };
            let has_active = r.active.is_some();
            if matches!(op.as_str(), "preloadEnable" | "preloadDisable") && !has_active {
                drop(st);
                return Err(crate::rt::dom_exception(
                    vm,
                    "InvalidStateError",
                    "The registration does not have an active worker.",
                ));
            }
            let origin = r.origin.clone();
            if let Some(reg) = st.reg_mut(reg_id) {
                match op.as_str() {
                    "preloadEnable" => reg.preload = true,
                    "preloadDisable" => reg.preload = false,
                    _ => {}
                }
                if let Some(h) = header {
                    reg.preload_header = h;
                }
            }
            let (enabled, value) = st
                .reg(reg_id)
                .map(|r| (r.preload, r.preload_header.clone()))
                .unwrap_or_default();
            if op != "preloadState"
                && let Some(store) = lock(&sw.store).clone()
                && let Some(reg) = st.reg(reg_id)
                && let Some(rec) = st.record(reg)
            {
                store.save(&origin, rec);
            }
            drop(st);
            Ok(Value::Object(
                vm.new_array(vec![Value::Bool(enabled), Value::str(&value)]),
            ))
        }
        // The service worker global's own registration and worker.
        "registration" => {
            let Some((sw, version)) = sw_of(&agent) else {
                return Ok(Value::Null);
            };
            let st = lock(&sw.state);
            let snap = st
                .versions
                .get(&version)
                .and_then(|v| st.reg(v.registration))
                .map(|r| st.snapshot(r));
            let me = st.snapshot_version(Some(version));
            drop(st);
            let r = match snap {
                Some(s) => reg_value(vm, &s),
                None => Value::Null,
            };
            let me = worker_value(vm, &me);
            Ok(Value::Object(vm.new_array(vec![r, me])))
        }
        "skipWaiting" => {
            if let Some((sw, version)) = sw_of(&agent) {
                let mut st = lock(&sw.state);
                if let Some(v) = st.versions.get_mut(&version) {
                    v.skip_waiting = true;
                    let reg = v.registration;
                    sw.try_activate(&mut st, reg);
                }
            }
            Ok(Value::Undefined)
        }
        "claim" => {
            let Some((sw, version)) = sw_of(&agent) else {
                return Ok(Value::Bool(false));
            };
            let mut st = lock(&sw.state);
            let Some(reg_id) = st.versions.get(&version).map(|v| v.registration) else {
                return Ok(Value::Bool(false));
            };
            let active = st.reg(reg_id).and_then(|r| r.active) == Some(version);
            if !active {
                return Err(crate::rt::dom_exception(
                    vm,
                    "InvalidStateError",
                    "Only the active worker can claim clients.",
                ));
            }
            for i in 0..st.clients.len() {
                let url = st.clients[i].url.clone();
                if st.matching(&url).map(|r| r.id) == Some(reg_id) && trustworthy(&url) {
                    st.set_controller(i, Some(version));
                }
            }
            Ok(Value::Bool(true))
        }
        _ => Ok(Value::Undefined),
    }
}

/// `N.swPost(versionId, record, ports)`: `ServiceWorker.postMessage`.
pub(crate) fn n_post(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need(vm)?;
    let sw = registry_of(&agent);
    let version = super::id_arg(vm, &c.arg(0))?;
    let message = super::message_from(vm, &agent, &c.arg(1), &c.arg(2))?;
    let client = if agent.kind() == AgentKind::Window {
        ensure_client(vm, &agent, &sw)
    } else {
        String::new()
    };
    let mut st = lock(&sw.state);
    if let Some(inbox) = sw.ensure_running(&mut st, version) {
        inbox.push(AgentMessage::Service(ServiceMessage::Message {
            message,
            client,
        }));
    }
    Ok(Value::Undefined)
}

fn headers_from(vm: &mut Vm, v: &Value) -> JsResult<Vec<(String, String)>> {
    let mut out = Vec::new();
    let Value::Object(list) = v else {
        return Ok(out);
    };
    let list = *list;
    let recv = Value::Object(list);
    let len = vm.get(list, &PropertyKey::from_static("length"), &recv)?;
    let len = vm.to_number(&len)? as u32;
    let mut i = 0;
    while i + 1 < len {
        let k = vm.get(list, &PropertyKey::from(i), &recv)?;
        let val = vm.get(list, &PropertyKey::from(i + 1), &recv)?;
        out.push((string(vm, &k)?, string(vm, &val)?));
        i += 2;
    }
    Ok(out)
}

/// `N.swRespond(token, response)`: the answer to a fetch event —
/// `[status, statusText, headers, body, url, type, redirected]`, `null`
/// (fall back to the network) or a string (a network error).
pub(crate) fn n_respond(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need(vm)?;
    let token = super::id_arg(vm, &c.arg(0))?;
    let answer = match c.arg(1) {
        Value::Null | Value::Undefined => None,
        Value::String(s) => Some(Err(s.to_rust_string())),
        Value::Object(o) => {
            let recv = Value::Object(o);
            let get = |vm: &mut Vm, i: u32| vm.get(o, &PropertyKey::from(i), &recv);
            let status = get(vm, 0)?;
            let status = vm.to_number(&status)? as u16;
            let status_text = get(vm, 1)?;
            let status_text = string(vm, &status_text)?;
            let headers = get(vm, 2)?;
            let headers = headers_from(vm, &headers)?;
            let body = get(vm, 3)?;
            let body = match body {
                Value::Object(b) => match &vm.obj_for_kind(b).kind {
                    oxide_js::vm::object::ObjectKind::ArrayBuffer(d) => {
                        d.bytes.get().map(<[u8]>::to_vec).unwrap_or_default()
                    }
                    _ => Vec::new(),
                },
                _ => Vec::new(),
            };
            let url = get(vm, 4)?;
            let url = string(vm, &url)?;
            let kind = get(vm, 5)?;
            let kind = string(vm, &kind)?;
            let redirected = get(vm, 6)?.to_boolean();
            let source = if kind == "opaque" {
                let response = get(vm, 7)?;
                let source = crate::view::call_hook(vm, "opaqueSource", &[response])?;
                string(vm, &source.unwrap_or(Value::Undefined))?
            } else {
                String::new()
            };
            Some(Ok(NetResponse {
                status,
                status_text,
                headers,
                body,
                url,
                kind,
                redirected,
                source,
                timing: None,
            }))
        }
        _ => None,
    };
    let sw = registry_of(&agent);
    let cb = {
        let mut st = lock(&sw.state);
        match st.pending.remove(&token) {
            Some(Pending::Fetch { callback, .. }) => Some(callback),
            Some(other) => {
                st.pending.insert(token, other);
                None
            }
            None => None,
        }
    };
    if let Some(cb) = cb {
        cb(answer);
    }
    Ok(Value::Undefined)
}

/// `N.swDone(token, ok)`: a lifecycle event (and its `waitUntil`
/// promises) finished.
pub(crate) fn n_done(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need(vm)?;
    let token = super::id_arg(vm, &c.arg(0))?;
    let ok = c.arg(1).to_boolean();
    let sw = registry_of(&agent);
    let mut st = lock(&sw.state);
    if let Some(Pending::Lifecycle { version, kind }) = st.pending.remove(&token) {
        sw.lifecycle_finished(&mut st, version, &kind, ok);
    }
    Ok(Value::Undefined)
}

fn client_value(vm: &mut Vm, c: &Client) -> Value {
    let a = vm.new_array(vec![
        Value::str(&c.id),
        Value::str(&c.url),
        Value::str("window"),
        Value::str(if c.nested { "nested" } else { "top-level" }),
        Value::Bool(false),
        Value::str("visible"),
    ]);
    vm.root(&Value::Object(a));
    Value::Object(a)
}

/// `N.swClients(op, a, b)`: `clients.matchAll(includeUncontrolled, type)`,
/// `clients.get(id)`, `clients.openWindow(url)`.
pub(crate) fn n_clients(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need(vm)?;
    let Some((sw, version)) = sw_of(&agent) else {
        return Ok(Value::Undefined);
    };
    let op = string(vm, &c.arg(0))?;
    let st = lock(&sw.state);
    let origin = st
        .versions
        .get(&version)
        .and_then(|v| st.reg(v.registration))
        .map(|r| r.origin.clone())
        .unwrap_or_default();
    match op.as_str() {
        "matchAll" => {
            let include_uncontrolled = c.arg(1).to_boolean();
            let ty = string(vm, &c.arg(2))?;
            let mut list: Vec<Client> = st
                .clients
                .iter()
                .filter(|c| c.origin == origin && c.inbox.strong_count() > 0)
                .filter(|c| include_uncontrolled || c.controller == Some(version))
                .filter(|_| ty == "window" || ty == "all")
                .cloned()
                .collect();
            drop(st);
            list.sort_by_key(|c| c.seq);
            let values: Vec<Value> = list.iter().map(|c| client_value(vm, c)).collect();
            Ok(Value::Object(vm.new_array(values)))
        }
        "get" => {
            let id = string(vm, &c.arg(1))?;
            let found = st
                .clients
                .iter()
                .find(|c| c.id == id && c.origin == origin && c.inbox.strong_count() > 0)
                .cloned();
            drop(st);
            Ok(match found {
                Some(c) => client_value(vm, &c),
                None => Value::Undefined,
            })
        }
        "openWindow" => {
            let url = string(vm, &c.arg(1))?;
            let target = st
                .clients
                .iter()
                .filter(|c| c.origin == origin)
                .find_map(|c| c.inbox.upgrade());
            drop(st);
            Ok(Value::Bool(match target {
                Some(inbox) => {
                    inbox.push(AgentMessage::Service(ServiceMessage::OpenWindow { url }))
                }
                None => false,
            }))
        }
        _ => Ok(Value::Undefined),
    }
}

/// `N.swClientPost(clientId, record, ports)`: `Client.postMessage`.
pub(crate) fn n_client_post(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need(vm)?;
    let Some((sw, version)) = sw_of(&agent) else {
        return Ok(Value::Undefined);
    };
    let id = string(vm, &c.arg(0))?;
    let message = super::message_from(vm, &agent, &c.arg(1), &c.arg(2))?;
    let st = lock(&sw.state);
    let source = st.snapshot_version(Some(version));
    let target = st
        .clients
        .iter()
        .find(|c| c.id == id)
        .and_then(|c| c.inbox.upgrade());
    drop(st);
    if let (Some(inbox), Some(source)) = (target, source) {
        inbox.push(AgentMessage::Service(ServiceMessage::ToClient {
            client: id,
            message,
            source,
        }));
    }
    Ok(Value::Undefined)
}

// ------------------------------------------------------------ delivery

fn client_realm(agent: &AgentContext, client: &str) -> Option<RealmId> {
    agent
        .service
        .borrow()
        .realms
        .iter()
        .find(|(_, id)| id == client)
        .map(|(r, _)| *r)
}

fn request_value(vm: &mut Vm, r: &NetRequest) -> Value {
    let mut flat = Vec::with_capacity(r.headers.len() * 2);
    for (k, v) in &r.headers {
        flat.push(Value::str(k));
        flat.push(Value::str(v));
    }
    let headers = Value::Object(vm.new_array(flat));
    vm.root(&headers);
    let body = match &r.body {
        Some(b) => super::clone::new_array_buffer(vm, b.clone()),
        None => Value::Null,
    };
    let a = vm.new_array(vec![
        Value::str(&r.method),
        Value::str(&r.url),
        headers,
        body,
        Value::str(&r.mode),
        Value::str(&r.credentials),
    ]);
    vm.root(&Value::Object(a));
    Value::Object(a)
}

/// Turns a service worker message into a task in the right realm.
pub(crate) fn handle_message(vm: &mut Vm, agent: &Rc<AgentContext>, m: ServiceMessage) {
    let main = super::main_realm(vm);
    let deliver = |vm: &mut Vm, realm: RealmId, args: Vec<Value>| {
        if let Some(hook) = super::deliver_hook(vm, realm) {
            super::queue_task(vm, hook, args);
        }
    };
    match m {
        ServiceMessage::Lifecycle { kind, token } => {
            deliver(
                vm,
                main,
                vec![
                    Value::str("sw-lifecycle"),
                    Value::Number(token as f64),
                    Value::str(&kind),
                ],
            );
        }
        ServiceMessage::Fetch {
            token,
            request,
            client,
            navigate,
            resulting_client,
            preload,
        } => {
            let req = request_value(vm, &request);
            // [resultingClientId, preload expected]
            let extra = vm.new_array(vec![Value::str(&resulting_client), Value::Bool(preload)]);
            deliver(
                vm,
                main,
                vec![
                    Value::str("sw-fetch"),
                    Value::Number(token as f64),
                    req,
                    Value::str(&client),
                    Value::Bool(navigate),
                    Value::Object(extra),
                ],
            );
        }
        ServiceMessage::Preload { token, response } => {
            let r = match response {
                Some(r) => {
                    let headers: Vec<Value> = r
                        .headers
                        .iter()
                        .flat_map(|(k, v)| [Value::str(k), Value::str(v)])
                        .collect();
                    let headers = Value::Object(vm.new_array(headers));
                    let body = super::array_buffer(vm, r.body);
                    Value::Object(vm.new_array(vec![
                        Value::Number(f64::from(r.status)),
                        Value::str(&r.status_text),
                        headers,
                        body,
                        Value::str(&r.url),
                    ]))
                }
                None => Value::Null,
            };
            deliver(
                vm,
                main,
                vec![Value::str("sw-preload"), Value::Number(token as f64), r],
            );
        }
        ServiceMessage::Message { message, client } => {
            let (record, ports) = super::message_args(vm, agent, main, &message);
            let info = {
                let sw = lock(&agent.cluster().services).clone();
                sw.and_then(|sw| {
                    let st = lock(&sw.state);
                    st.clients.iter().find(|c| c.id == client).cloned()
                })
            };
            let source = match &info {
                Some(c) => client_value(vm, c),
                None => Value::Null,
            };
            deliver(
                vm,
                main,
                vec![
                    Value::str("sw-message"),
                    Value::Undefined,
                    record,
                    ports,
                    source,
                ],
            );
        }
        ServiceMessage::ToClient {
            client,
            message,
            source,
        } => {
            let Some(realm) = client_realm(agent, &client) else {
                return;
            };
            let (record, ports) = super::message_args(vm, agent, realm, &message);
            let src = worker_value(vm, &Some(source));
            deliver(
                vm,
                realm,
                vec![
                    Value::str("sw-client-message"),
                    Value::Undefined,
                    record,
                    ports,
                    src,
                ],
            );
        }
        ServiceMessage::Registration(snap) => {
            let mut realms: Vec<RealmId> = agent
                .service
                .borrow()
                .realms
                .iter()
                .map(|(r, _)| *r)
                .collect();
            if agent.kind() == AgentKind::Service {
                realms.push(main);
            }
            realms.dedup();
            for realm in realms {
                let saved = vm.realm;
                vm.realm = realm;
                let v = reg_value(vm, &snap);
                vm.realm = saved;
                deliver(
                    vm,
                    realm,
                    vec![Value::str("sw-registration"), Value::Undefined, v],
                );
            }
        }
        ServiceMessage::Controller { client, controller } => {
            let Some(realm) = client_realm(agent, &client) else {
                return;
            };
            let v = worker_value(vm, &controller);
            deliver(
                vm,
                realm,
                vec![Value::str("sw-controller"), Value::Undefined, v],
            );
        }
        ServiceMessage::JobDone { token, result } => {
            let realm = agent.service.borrow_mut().jobs.remove(&token);
            let Some(realm) = realm else { return };
            let args = match result {
                Ok(Some(snap)) => {
                    let saved = vm.realm;
                    vm.realm = realm;
                    let v = reg_value(vm, &snap);
                    vm.realm = saved;
                    vec![Value::str("sw-job"), Value::Number(token as f64), v]
                }
                Ok(None) => vec![
                    Value::str("sw-job"),
                    Value::Number(token as f64),
                    Value::Null,
                ],
                Err((name, message)) => vec![
                    Value::str("sw-job"),
                    Value::Number(token as f64),
                    Value::Undefined,
                    Value::str(&name),
                    Value::str(&message),
                ],
            };
            deliver(vm, realm, args);
        }
        ServiceMessage::Unregistered { registration } => {
            let realms: Vec<RealmId> = agent
                .service
                .borrow()
                .realms
                .iter()
                .map(|(r, _)| *r)
                .collect();
            for realm in realms {
                deliver(
                    vm,
                    realm,
                    vec![
                        Value::str("sw-unregistered"),
                        Value::Number(registration as f64),
                    ],
                );
            }
        }
        ServiceMessage::OpenWindow { url } => {
            if let Some(h) = crate::view::host_of(vm) {
                h.navigate(crate::view::NavigationRequest::Open {
                    url,
                    submission: None,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_match_by_longest_prefix() {
        let mut st = Registry::default();
        for (id, scope) in [
            (1, "https://a.test/"),
            (2, "https://a.test/app/"),
            (3, "https://a.test/app/x"),
        ] {
            st.registrations.push(Registration {
                id,
                origin: "https://a.test".into(),
                scope: scope.into(),
                script_url: format!("{scope}sw.js"),
                module: false,
                update_via_cache: "imports".into(),
                installing: None,
                waiting: None,
                active: None,
                last_update_check: 0,
                preload: false,
                preload_header: "true".into(),
            });
        }
        assert_eq!(
            st.matching("https://a.test/app/page").map(|r| r.id),
            Some(2)
        );
        assert_eq!(
            st.matching("https://a.test/app/xyz#f").map(|r| r.id),
            Some(3)
        );
        assert_eq!(st.matching("https://a.test/other").map(|r| r.id), Some(1));
        assert_eq!(st.matching("https://b.test/").map(|r| r.id), None);
        assert!(trustworthy("https://a.test/") && trustworthy("http://localhost:8000/"));
        assert!(!trustworthy("http://a.test/"));
    }
}

#[cfg(test)]
mod scope_tests {
    use super::max_scope_allows;

    #[test]
    fn service_worker_allowed_widens_the_maximum_scope() {
        let script = "https://a.test/js/sw.js";
        assert!(max_scope_allows(script, None, "https://a.test/js/app/").is_ok());
        assert!(max_scope_allows(script, None, "https://a.test/").is_err());
        assert!(max_scope_allows(script, Some("/"), "https://a.test/").is_ok());
        assert!(max_scope_allows(script, Some("../allowed"), "https://a.test/allowed/x").is_ok());
        assert!(max_scope_allows(script, Some("../allowed"), "https://a.test/other").is_err());
        assert!(max_scope_allows(script, Some("https://b.test/"), "https://a.test/js/").is_err());
    }
}
