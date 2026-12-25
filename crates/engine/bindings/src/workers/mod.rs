//! Workers and cross-thread messaging — the bindings half (HTML §10 Web
//! workers, §9.4 channel messaging, §9.5 broadcasting; requirement
//! API-006).
//!
//! # Architecture
//!
//! - **Agents.** Every runtime (a window's page or a worker) has an
//!   [`AgentContext`]: its [`Inbox`], the [`Cluster`] it belongs to, the
//!   workers it created and the message ports and broadcast channels its
//!   realms hold. The script runtime (`rustomium-script`) creates the
//!   context with each `Page` ([`attach`]) and provides the [`Spawner`]
//!   that starts worker threads; the embedder provides a
//!   [`WorkerEnvironment`] (fetching worker scripts, the network and
//!   storage on worker threads).
//! - **Threads.** Each worker runs on its own thread with its own
//!   `oxide-js` runtime (runtimes are `!Send`, so the worker thread creates
//!   it) — see `rustomium_script::workers`. Nothing but plain data crosses
//!   threads: messages are [`clone::SerializedMessage`]s.
//! - **Messages.** `postMessage` serializes in JavaScript (`workers.js`,
//!   the structured serialization algorithm with transfer lists) into a
//!   record that [`clone::from_record`] copies into a
//!   [`clone::SerializedValue`]; it is pushed into the target agent's
//!   inbox. The target's event loop calls [`pump`], which turns each
//!   message into a task that calls the receiving realm's `agentDeliver`
//!   hook (deserialization and event dispatch happen there).
//! - **Ports and channels** are tables in the [`Cluster`] (see
//!   [`mod@agent`]); `MessageChannel`, `MessagePort` and `BroadcastChannel`
//!   therefore work across windows, frames and workers of one renderer.
//!   With a broker connection ([`remote`]) broadcast channels, shared
//!   workers and entangled ports also reach the other renderers (tabs) of
//!   the same site.
//! - **Realms.** Worker realms get a slim binding set ([`scope`]); the
//!   prelude of this module is loaded lazily in window realms, and the
//!   compatibility and storage preludes lazily in worker realms
//!   ([`lazy`]).
//! - **Service workers**: see [`service`].

pub mod agent;
pub mod clone;
pub mod lazy;
pub mod remote;
pub mod scope;
pub mod service;
pub mod storage_router;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use oxide_js::vm::{CallCtx, JsResult, PropertyKey, RealmId, Value, Vm};

pub use agent::{
    AgentMessage, Cluster, Inbox, PortId, ServiceMessage, SharedWorkerEntry, Waker, WorkerControl,
    WorkerEvent,
};
pub use clone::{SerializedMessage, SerializedValue};

use crate::state::{Env, Timer, env};
use crate::view::{NetRequest, NetResponse};

/// The script-facing implementation, in JavaScript.
pub const WORKERS_PRELUDE: &str = include_str!("workers.js");

/// What kind of agent a runtime is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentKind {
    /// A window (with its frames).
    #[default]
    Window,
    /// A dedicated worker.
    Dedicated,
    /// A shared worker.
    Shared,
    /// A service worker.
    Service,
    /// An `AudioWorkletGlobalScope` (see [`crate::audioworklet`]).
    AudioWorklet,
}

impl AgentKind {
    fn name(self) -> &'static str {
        match self {
            AgentKind::Window => "window",
            AgentKind::Dedicated => "dedicated",
            AgentKind::Shared => "shared",
            AgentKind::Service => "service",
            AgentKind::AudioWorklet => "audioworklet",
        }
    }
}

/// What a worker script is fetched for (the request destination).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptDestination {
    /// A JSON module.
    Json,
    /// A text module.
    Text,
    /// A dedicated worker's main script.
    Worker,
    /// A shared worker's main script.
    SharedWorker,
    /// A service worker's main script (or an update check).
    ServiceWorker,
    /// `importScripts()` and static/dynamic imports of module workers.
    Script,
    /// An `AudioWorklet` module (`addModule()`, and its imports): a module
    /// script fetched in CORS mode.
    AudioWorklet,
}

/// A request for a worker script.
#[derive(Debug, Clone)]
pub struct ScriptRequest {
    /// What its redirects are checked against (Content Security Policy).
    pub csp: Option<Box<crate::csp::Guard>>,
    /// The absolute URL.
    pub url: String,
    /// The URL of the requesting client (document or worker): its origin
    /// is the request's origin.
    pub client_url: String,
    /// The origin of the requesting client (ASCII serialization).
    pub origin: String,
    /// Module scripts are fetched in CORS mode.
    pub module: bool,
    /// The credentials mode (`omit`, `same-origin`, `include`).
    pub credentials: String,
    /// The destination.
    pub destination: ScriptDestination,
}

/// A fetched worker script.
#[derive(Debug, Clone, Default)]
pub struct ScriptResponse {
    /// The final URL (after redirects).
    pub url: String,
    /// The `Content-Type` (lowercase, without parameters), if any.
    pub content_type: String,
    /// The source text (decoded as UTF-8).
    pub body: String,
    /// The `Service-Worker-Allowed` response header (service worker
    /// scripts: widens the maximum scope).
    pub service_worker_allowed: Option<String>,
    /// The policies of the response (a main script's are the worker's).
    pub policies: crate::policies::Policies,
}

/// Embedder services for workers. Called on worker threads.
pub trait WorkerEnvironment: Send + Sync + std::fmt::Debug {
    /// Fetches a worker script (main script, `importScripts`, module
    /// imports). The embedder enforces its network policy (CORS, mixed
    /// content, site lock). `Err` is a network error.
    fn fetch_script(&self, request: &ScriptRequest) -> Result<ScriptResponse, String>;
    /// Performs a `fetch()` / `XMLHttpRequest` request of the worker whose
    /// script is at `client_url` (blocking; called on a helper thread).
    fn net(&self, client_url: &str, request: NetRequest) -> Result<NetResponse, String>;
    /// Starts a streamed request of the worker whose script is at
    /// `client_url` (see [`crate::ViewHost::net_stream`]). `None` (the
    /// default): the embedder does not stream; the request runs with
    /// [`WorkerEnvironment::net`] on a helper thread and its response is
    /// delivered whole.
    fn net_stream(
        &self,
        _client_url: &str,
        _request: NetRequest,
        _options: crate::netstream::StreamOptions,
        _sink: crate::netstream::StreamSink,
    ) -> Option<Result<Box<dyn crate::netstream::StreamHandle>, String>> {
        None
    }
    /// A storage backend for a runtime on the calling thread (IndexedDB,
    /// Cache API), if storage is available.
    /// Opens a WebSocket for a worker (see
    /// [`crate::ViewHost::websocket_connect`]); the default has none.
    fn websocket_connect(
        &self,
        _request: crate::websocket::SocketRequest,
        _sink: crate::websocket::SocketSink,
    ) -> Result<Box<dyn crate::websocket::SocketHandle>, String> {
        Err("WebSockets are not available here".into())
    }
    fn storage(&self) -> Option<Rc<dyn crate::storage::StorageBackend>> {
        None
    }
    /// The link to the GL service for WebGL contexts of `OffscreenCanvas`es
    /// on the calling worker thread (see
    /// [`crate::ViewHost::webgl_transport`]); the default has none.
    fn webgl_transport(&self) -> Option<Rc<dyn rustomium_webgl::context::Transport>> {
        None
    }
    /// Media jobs (WebCodecs codecs) for a worker (see
    /// [`crate::ViewHost::media_jobs`]); the default has none.
    fn media_jobs(&self) -> Option<std::sync::Arc<dyn crate::mediajobs::MediaJobs>> {
        None
    }
}

/// The environment used when the embedder provides none: worker scripts
/// can only come from `data:` URLs and the network is unavailable.
#[derive(Debug, Default)]
pub struct DataUrlEnvironment;

impl WorkerEnvironment for DataUrlEnvironment {
    fn fetch_script(&self, request: &ScriptRequest) -> Result<ScriptResponse, String> {
        match decode_data_url(&request.url) {
            Some((content_type, body)) => Ok(ScriptResponse {
                url: request.url.clone(),
                content_type,
                body: String::from_utf8_lossy(&body).into_owned(),
                ..ScriptResponse::default()
            }),
            None => Err(format!("cannot load {}", request.url)),
        }
    }

    fn net(&self, _client_url: &str, request: NetRequest) -> Result<NetResponse, String> {
        match decode_data_url(&request.url) {
            Some((content_type, body)) => Ok(NetResponse {
                status: 200,
                status_text: "OK".into(),
                url: request.url,
                headers: vec![("content-type".into(), content_type)],
                kind: "basic".into(),
                body,
                ..NetResponse::default()
            }),
            None => Err("network requests are not available".into()),
        }
    }
}

// ------------------------------------------------------------ object URLs

/// The object URLs `URL.createObjectURL(blob)` minted in this process and
/// not yet revoked (a hash of the URL → how many times it is minted).
///
/// Object URLs are `data:` URLs in this engine (there is no blob URL
/// store), but they are not the same thing to a worker: HTML gives a
/// worker started from a `data:` URL an opaque origin, while a worker
/// started from a `blob:` URL has the blob's origin — its creator's. The
/// registry tells the two apart (process-wide: a realm may start a worker
/// from an object URL another thread minted).
static OBJECT_URLS: std::sync::LazyLock<std::sync::Mutex<HashMap<u64, usize>>> =
    std::sync::LazyLock::new(Default::default);

/// The hashes of all object URLs there ever were (a script may revoke one
/// before the request it started is made).
static EVER_MINTED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<u64>>> =
    std::sync::LazyLock::new(Default::default);

fn object_url_key(url: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut h);
    h.finish()
}

/// Records that `URL.createObjectURL` returned `url` (`minted`), or that
/// `URL.revokeObjectURL(url)` revoked it.
pub fn note_object_url(url: &str, minted: bool) {
    if !url.starts_with("data:") {
        return;
    }
    let key = object_url_key(url);
    let mut urls = OBJECT_URLS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if minted {
        EVER_MINTED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key);
        *urls.entry(key).or_default() += 1;
    } else if let Some(n) = urls.get_mut(&key) {
        *n -= 1;
        if *n == 0 {
            urls.remove(&key);
        }
    }
}

/// Whether `url` is or was an object URL (see [`note_object_url`]): what
/// `blob:` means to a Content Security Policy.
pub(crate) fn was_object_url(url: &str) -> bool {
    url.starts_with("data:")
        && EVER_MINTED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&object_url_key(url))
}

/// Whether `url` is a live object URL (see [`note_object_url`]).
pub fn is_object_url(url: &str) -> bool {
    url.starts_with("data:")
        && OBJECT_URLS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&object_url_key(url))
}

/// The origin of a worker the current realm starts from `url`: the
/// creator's, except for a `data:` URL that is not an object URL, which
/// gives the worker a new opaque origin (HTML "set up a worker environment
/// settings object": "a unique opaque origin if worker global scope's url's
/// scheme is data, and inherited origin otherwise").
fn new_worker_origin(vm: &Vm, url: &str) -> String {
    if url.starts_with("data:") && !is_object_url(url) {
        crate::frames::opaque_origin()
    } else {
        realm_origin(vm)
    }
}

/// Decodes a `data:` URL into (MIME type, bytes) (Fetch §4.5, without
/// MIME parameter handling).
pub fn decode_data_url(url: &str) -> Option<(String, Vec<u8>)> {
    let rest = url
        .get(..5)
        .filter(|p| p.eq_ignore_ascii_case("data:"))
        .map(|_| &url[5..])?;
    let rest = rest.split('#').next().unwrap_or(rest);
    let (meta, data) = rest.split_once(',')?;
    let meta = meta.trim();
    let (mime, base64) = match meta.len().checked_sub(7) {
        Some(i) if meta.is_char_boundary(i) && meta[i..].eq_ignore_ascii_case(";base64") => {
            (&meta[..i], true)
        }
        _ => (meta, false),
    };
    let mut bytes = Vec::with_capacity(data.len());
    let raw = data.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%'
            && i + 2 < raw.len()
            && let (Some(h), Some(l)) = (hex(raw[i + 1]), hex(raw[i + 2]))
        {
            bytes.push(h * 16 + l);
            i += 3;
        } else {
            bytes.push(raw[i]);
            i += 1;
        }
    }
    if base64 {
        bytes = forgiving_base64(&bytes)?;
    }
    let mime = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let mime = if mime.is_empty() {
        "text/plain".to_owned()
    } else {
        mime
    };
    Some((mime, bytes))
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Infra "forgiving-base64 decode".
pub(crate) fn forgiving_base64(input: &[u8]) -> Option<Vec<u8>> {
    let mut s: Vec<u8> = input
        .iter()
        .copied()
        .filter(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\x0C' | b'\r'))
        .collect();
    if s.len().is_multiple_of(4) {
        if s.ends_with(b"==") {
            s.truncate(s.len() - 2);
        } else if s.ends_with(b"=") {
            s.truncate(s.len() - 1);
        }
    }
    if s.len() % 4 == 1 {
        return None;
    }
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => u32::from(c - b'A'),
            b'a'..=b'z' => u32::from(c - b'a') + 26,
            b'0'..=b'9' => u32::from(c - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        })
    };
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0;
    for c in s {
        buf = (buf << 6) | val(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

/// Starts worker threads (implemented by the script runtime).
pub type Spawner = Arc<dyn Fn(WorkerStart) -> Result<(), String> + Send + Sync>;

/// Everything a new worker thread needs.
pub struct WorkerStart {
    /// The worker id in the creating agent (events carry it).
    pub id: u64,
    /// The script URL (absolute).
    pub url: String,
    /// Dedicated, shared or service.
    pub kind: AgentKind,
    /// A module worker (`type: 'module'`).
    pub module: bool,
    /// The worker's name (`self.name`).
    pub name: String,
    /// Credentials mode for module script fetches.
    pub credentials: String,
    /// The worker's origin: its creator's, or a new opaque one for a
    /// `data:` URL that is not an object URL (see [`note_object_url`]).
    pub origin: String,
    /// Whether the worker is a secure context (HTML: its owner's — a
    /// `data:` worker of an `https:` page is one).
    pub secure_context: bool,
    /// The creator's URL (the client of the script fetch).
    pub client_url: String,
    /// The creator's origin: what the main module imports is requested by
    /// the creator, also if the worker has an origin of its own.
    pub creator_origin: String,
    /// Where events for the `Worker` object go (dedicated workers).
    pub parent: Option<Arc<Inbox>>,
    /// The worker's own inbox.
    pub inbox: Arc<Inbox>,
    /// Termination control.
    pub control: Arc<WorkerControl>,
    /// The cluster.
    pub cluster: Arc<Cluster>,
    /// The embedder's services.
    pub environment: Arc<dyn WorkerEnvironment>,
    /// Starts nested workers.
    pub spawner: Spawner,
    /// Echo the worker's console to stderr.
    pub console_to_stderr: bool,
    /// Service workers: the registration scope.
    pub scope: Option<String>,
    /// A script body to use instead of fetching (service worker updates
    /// already fetched it).
    pub script: Option<ScriptResponse>,
    /// The policies of the creator, which a worker whose script comes with
    /// no response (`data:`, `blob:`) has too.
    pub policies: crate::policies::Policies,
    /// What the redirects of the script are checked against (the creator's
    /// `worker-src`).
    pub guard: Option<Box<crate::csp::Guard>>,
    /// Audio worklets: the link to the audio context.
    pub worklet: Option<Arc<crate::audioworklet::WorkletBridge>>,
}

impl std::fmt::Debug for WorkerStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerStart")
            .field("id", &self.id)
            .field("url", &self.url)
            .field("kind", &self.kind)
            .field("module", &self.module)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// A worker created by this agent (the `Worker` object's side).
#[derive(Debug)]
struct WorkerRecord {
    realm: RealmId,
    inbox: Arc<Inbox>,
    control: Arc<WorkerControl>,
}

/// Facts about the worker a runtime runs (worker agents only).
#[derive(Debug, Clone, Default)]
pub struct WorkerInfo {
    /// The worker's id (service workers: the version id).
    pub id: u64,
    /// The script URL.
    pub url: String,
    /// `self.name`.
    pub name: String,
    /// Module worker.
    pub module: bool,
    /// Service workers: the registration scope.
    pub scope: Option<String>,
}

/// The per-runtime worker and messaging state (see the module docs).
pub struct AgentContext {
    /// This agent's inbox.
    pub inbox: Arc<Inbox>,
    cluster: RefCell<Arc<Cluster>>,
    kind: Cell<AgentKind>,
    spawner: RefCell<Option<Spawner>>,
    environment: RefCell<Option<Arc<dyn WorkerEnvironment>>>,
    workers: RefCell<HashMap<u64, WorkerRecord>>,
    ports: RefCell<HashMap<PortId, RealmId>>,
    channels: RefCell<HashMap<u64, RealmId>>,
    /// Dedicated workers: the parent's inbox and our id there.
    parent: RefCell<Option<(Arc<Inbox>, u64)>>,
    info: RefCell<WorkerInfo>,
    closing: Cell<bool>,
    console_to_stderr: Cell<bool>,
    wait_mark: Cell<Option<std::time::Instant>>,
    /// Service worker client state of this agent (see [`service`]).
    pub(crate) service: RefCell<service::ClientState>,
    /// It connected to a shared worker.
    shared_worker: Cell<bool>,
}

impl AgentContext {
    /// What of the agent others wait for or that runs without it.
    pub(crate) fn holds(&self) -> Option<&'static str> {
        if !self.workers.borrow().is_empty() || self.shared_worker.get() {
            Some("a worker")
        } else if !self.channels.borrow().is_empty() {
            Some("a BroadcastChannel")
        } else {
            None
        }
    }
}

impl std::fmt::Debug for AgentContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentContext")
            .field("kind", &self.kind.get())
            .field("inbox", &self.inbox)
            .field("workers", &self.workers.borrow().len())
            .finish_non_exhaustive()
    }
}

impl Drop for AgentContext {
    fn drop(&mut self) {
        // The page (or worker) is gone: its dedicated workers are
        // terminated, its ports closed and its subscriptions ended.
        for (_, w) in self.workers.borrow_mut().drain() {
            w.control.terminate();
        }
        let cluster = self.cluster.borrow().clone();
        cluster.agent_gone(&self.inbox);
        let services = cluster.services.lock().ok().and_then(|s| s.clone());
        if let Some(sw) = services {
            sw.agent_gone(self.inbox.id());
        }
        self.inbox.close();
    }
}

impl AgentContext {
    /// The cluster.
    pub fn cluster(&self) -> Arc<Cluster> {
        self.cluster.borrow().clone()
    }

    /// Moves this agent into another cluster (before any port or channel
    /// was created, e.g. right after the page was created).
    pub fn set_cluster(&self, cluster: Arc<Cluster>) {
        *self.cluster.borrow_mut() = cluster;
    }

    /// The agent kind.
    pub fn kind(&self) -> AgentKind {
        self.kind.get()
    }

    /// Sets the worker spawner.
    pub fn set_spawner(&self, spawner: Option<Spawner>) {
        *self.spawner.borrow_mut() = spawner;
    }

    /// Sets the embedder's worker services.
    pub fn set_environment(&self, environment: Option<Arc<dyn WorkerEnvironment>>) {
        *self.environment.borrow_mut() = environment;
    }

    /// The embedder's worker services (a `data:`-only default).
    pub fn environment(&self) -> Arc<dyn WorkerEnvironment> {
        self.environment
            .borrow()
            .clone()
            .unwrap_or_else(|| Arc::new(DataUrlEnvironment))
    }

    /// The spawner, if set.
    pub fn spawner(&self) -> Option<Spawner> {
        self.spawner.borrow().clone()
    }

    /// Makes this the context of a worker.
    pub fn set_worker(&self, kind: AgentKind, info: WorkerInfo, parent: Option<(Arc<Inbox>, u64)>) {
        self.kind.set(kind);
        if kind == AgentKind::Service {
            self.service.borrow_mut().set_version(info.id);
        }
        *self.info.borrow_mut() = info;
        *self.parent.borrow_mut() = parent;
    }

    /// The worker facts (worker agents).
    pub fn worker_info(&self) -> WorkerInfo {
        self.info.borrow().clone()
    }

    /// Whether `close()` was called in this worker.
    pub fn is_closing(&self) -> bool {
        self.closing.get()
    }

    /// Echo forwarded console output to stderr.
    pub fn set_console_to_stderr(&self, on: bool) {
        self.console_to_stderr.set(on);
    }

    /// Notes when an embedder on virtual time stopped waiting for workers
    /// (see `rustomium_script::Page::run_virtual`).
    pub fn set_wait_mark(&self) {
        self.wait_mark.set(Some(std::time::Instant::now()));
    }

    /// Takes the mark set with [`AgentContext::set_wait_mark`].
    pub fn take_wait_mark(&self) -> Option<std::time::Instant> {
        self.wait_mark.take()
    }

    /// Number of workers this agent created that are still registered.
    pub fn worker_count(&self) -> usize {
        self.workers.borrow().len()
    }

    /// Terminates every worker this agent created (page unload).
    pub fn terminate_workers(&self) {
        for (_, w) in self.workers.borrow_mut().drain() {
            w.control.terminate();
        }
    }

    /// Terminates the dedicated workers created in window realm `realm`
    /// (its document was destroyed: the workers lost their owner).
    fn terminate_realm_workers(&self, realm: RealmId) {
        self.workers.borrow_mut().retain(|_, w| {
            if w.realm == realm {
                w.control.terminate();
            }
            w.realm != realm
        });
    }

    /// Dedicated workers: reports an event to the parent's `Worker` object.
    pub fn report_to_parent(&self, event: WorkerEvent) -> bool {
        match &*self.parent.borrow() {
            Some((inbox, id)) => inbox.push(AgentMessage::Worker { worker: *id, event }),
            None => false,
        }
    }

    /// Says that this worker's script could not be loaded: to its parent, or
    /// to the clients of a shared worker.
    pub fn report_load_failed(&self) {
        if self.report_to_parent(WorkerEvent::LoadFailed) || self.kind() != AgentKind::Shared {
            return;
        }
        let cluster = self.cluster();
        for m in self.inbox.drain() {
            if let AgentMessage::Connect { port } = m {
                let message = SerializedMessage {
                    value: SerializedValue::WorkerFailed,
                    ports: Vec::new(),
                };
                cluster.port_post(port, message);
            }
        }
    }

    /// Dedicated workers: forwards console output to the parent.
    pub fn console_to_parent(&self, level: &'static str, text: String) -> bool {
        match &*self.parent.borrow() {
            Some((inbox, _)) => inbox.push(AgentMessage::Console { level, text }),
            None => false,
        }
    }
}

/// The window realm `realm` was discarded (its frame navigated away or was
/// removed): the dedicated workers its scripts created are terminated.
/// Nothing else ends them: an idle worker runs until `terminate()`, its own
/// `close()` or the end of the page, and it holds one of the page's worker
/// slots ([`agent::DEFAULT_MAX_WORKERS`]) until then.
///
/// <https://html.spec.whatwg.org/multipage/workers.html#the-worker's-lifetime>
pub(crate) fn discard_realm(vm: &Vm, realm: RealmId) {
    if let Some(agent) = agent(vm) {
        agent.terminate_realm_workers(realm);
    }
}

type Agents = Vec<(Weak<Env>, Weak<AgentContext>)>;

thread_local! {
    static THREAD_WAKER: RefCell<Option<Waker>> = const { RefCell::new(None) };
}

/// Sets the function that wakes the event loop of the calling thread (a
/// worker thread sets its inbox's notification), for embedder services that
/// deliver results asynchronously (e.g. storage events).
pub fn set_current_thread_waker(waker: Option<Waker>) {
    THREAD_WAKER.with(|w| *w.borrow_mut() = waker);
}

thread_local! {
    static THREAD_SECURE_CONTEXT: Cell<Option<bool>> = const { Cell::new(None) };
}

/// Sets whether the runtime of the calling (worker) thread is a secure
/// context ([`WorkerStart::secure_context`]); call before the runtime is
/// created. A worker's secure context is its owner's (HTML "secure
/// context"), not its URL's: a `data:` worker of an `https:` page is one.
pub fn set_current_thread_secure_context(secure: Option<bool>) {
    THREAD_SECURE_CONTEXT.with(|s| s.set(secure));
}

/// The secure context set with [`set_current_thread_secure_context`].
pub fn current_thread_secure_context() -> Option<bool> {
    THREAD_SECURE_CONTEXT.with(Cell::get)
}

/// The calling thread's event loop waker, if set.
pub fn current_thread_waker() -> Option<Waker> {
    THREAD_WAKER.with(|w| w.borrow().clone())
}

thread_local! {
    static AGENTS: RefCell<Agents> = const { RefCell::new(Vec::new()) };
}

/// Creates the agent context of the runtime with binding state `env` (in a
/// new cluster). The caller keeps the returned `Rc` for the runtime's
/// lifetime; dropping it ends the agent (terminating its workers).
pub fn attach(env: &Rc<Env>) -> Rc<AgentContext> {
    let cluster = Cluster::new_shared();
    let inbox = cluster.new_inbox();
    attach_with(env, cluster, inbox)
}

/// Like [`attach`], with a given cluster and inbox (a worker's inbox is
/// created by its parent so that messages can be queued before the worker
/// thread runs). Replaces an earlier context of the same runtime.
pub fn attach_with(env: &Rc<Env>, cluster: Arc<Cluster>, inbox: Arc<Inbox>) -> Rc<AgentContext> {
    let ctx = Rc::new(AgentContext {
        inbox,
        cluster: RefCell::new(cluster),
        kind: Cell::new(AgentKind::Window),
        spawner: RefCell::new(None),
        environment: RefCell::new(None),
        workers: RefCell::new(HashMap::new()),
        ports: RefCell::new(HashMap::new()),
        channels: RefCell::new(HashMap::new()),
        parent: RefCell::new(None),
        info: RefCell::new(WorkerInfo::default()),
        closing: Cell::new(false),
        console_to_stderr: Cell::new(false),
        wait_mark: Cell::new(None),
        service: RefCell::new(service::ClientState::default()),
        shared_worker: Cell::new(false),
    });
    AGENTS.with(|a| {
        let mut a = a.borrow_mut();
        a.retain(|(e, c)| {
            e.strong_count() > 0
                && c.strong_count() > 0
                && !std::ptr::eq(e.as_ptr(), Rc::as_ptr(env))
        });
        a.push((Rc::downgrade(env), Rc::downgrade(&ctx)));
    });
    ctx
}

/// The agent context of `vm`'s runtime, if one is attached.
pub fn agent(vm: &Vm) -> Option<Rc<AgentContext>> {
    let env = vm.embedder::<Env>()?;
    agent_of_env(&env)
}

/// The agent of the runtime whose environment is `env`.
pub(crate) fn agent_of_env(env: &Env) -> Option<Rc<AgentContext>> {
    AGENTS.with(|a| {
        a.borrow()
            .iter()
            .filter(|(e, _)| std::ptr::eq(e.as_ptr(), std::ptr::from_ref(env)))
            .find_map(|(_, c)| c.upgrade())
    })
}

thread_local! {
    /// Contexts created on demand for runtimes without one (embedders that
    /// use the bindings without `rustomium-script`): message channels and
    /// broadcast channels still work within the runtime.
    static IMPLICIT: RefCell<Vec<(Weak<Env>, Rc<AgentContext>)>> = const { RefCell::new(Vec::new()) };
}

fn need_agent(vm: &mut Vm) -> JsResult<Rc<AgentContext>> {
    if let Some(a) = agent(vm) {
        return Ok(a);
    }
    let Some(env) = vm.embedder::<Env>() else {
        return Err(crate::rt::dom_exception(
            vm,
            "NotSupportedError",
            "Workers and message channels are not available here.",
        ));
    };
    let ctx = attach(&env);
    IMPLICIT.with(|i| {
        let mut i = i.borrow_mut();
        i.retain(|(e, _)| e.strong_count() > 0);
        i.push((Rc::downgrade(&env), ctx.clone()));
    });
    Ok(ctx)
}

// ------------------------------------------------------------ helpers

fn string(vm: &mut Vm, v: &Value) -> JsResult<String> {
    Ok(vm.to_string(v)?.to_rust_string())
}

fn number(vm: &mut Vm, v: &Value) -> JsResult<f64> {
    vm.to_number(v)
}

fn id_arg(vm: &mut Vm, v: &Value) -> JsResult<u64> {
    let n = number(vm, v)?;
    Ok(if n.is_finite() && n >= 0.0 {
        n as u64
    } else {
        0
    })
}

/// The origin of the current realm (ASCII serialization; opaque origins
/// are unique `null#n` strings).
fn realm_origin(vm: &Vm) -> String {
    crate::frames::current_window(vm)
        .map(|w| w.origin.borrow().clone())
        .unwrap_or_else(crate::frames::opaque_origin)
}

/// The main realm of the runtime (a worker's only realm).
fn main_realm(vm: &Vm) -> RealmId {
    env(vm)
        .windows
        .borrow()
        .first()
        .map_or(vm.realm, |w| w.realm)
}

/// A new `ArrayBuffer` holding `bytes` in the current realm.
fn array_buffer(vm: &mut Vm, bytes: Vec<u8>) -> Value {
    use oxide_js::vm::object::{ArrayBufferData, ObjectKind};
    let proto = vm.current_realm().intrinsics.array_buffer_prototype;
    Value::Object(vm.new_object_with(
        Some(proto),
        ObjectKind::ArrayBuffer(Box::new(ArrayBufferData {
            bytes: Some(bytes).into(),
            max_len: None,
            shared: false,
            detach_key: Value::Undefined,
        })),
    ))
}

/// Queues `callback(args)` as a task (a timer due now).
pub(crate) fn queue_task(vm: &mut Vm, callback: Value, args: Vec<Value>) {
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    st.next_timer_id = st.next_timer_id.wrapping_add(1).max(1);
    st.timer_seq += 1;
    let (id, seq, due) = (st.next_timer_id, st.timer_seq, st.now);
    st.timers.push(Timer {
        id,
        due,
        seq,
        callback,
        args,
        repeat: None,
        nesting: 0,
        throttle: false,
        realm: Some(vm.realm),
        priority: crate::scheduler::PRIORITY_NORMAL,
    });
}

const DELIVER_HOOK: &str = "agentDeliver";

fn deliver_hook(vm: &Vm, realm: RealmId) -> Option<Value> {
    crate::frames::realm_hook(vm, realm, DELIVER_HOOK)
}

/// Reads the port id list argument and ships the ports (they must be owned
/// by this agent).
fn ship_ports(vm: &mut Vm, agent: &AgentContext, v: &Value) -> JsResult<Vec<PortId>> {
    let mut out = Vec::new();
    let Value::Object(list) = v else {
        return Ok(out);
    };
    let list = *list;
    let recv = Value::Object(list);
    let len = vm.get(list, &PropertyKey::from_static("length"), &recv)?;
    let len = number(vm, &len)?;
    let len = if len.is_finite() && len > 0.0 {
        len as u32
    } else {
        0
    };
    let cluster = agent.cluster();
    for i in 0..len {
        let p = vm.get(list, &PropertyKey::from(i), &recv)?;
        let id = PortId(id_arg(vm, &p)?);
        if out.contains(&id)
            || !agent.ports.borrow().contains_key(&id)
            || !cluster.owns_port(id, &agent.inbox)
        {
            return Err(crate::rt::dom_exception(
                vm,
                "DataCloneError",
                "A MessagePort could not be cloned because it was not transferred or is not usable.",
            ));
        }
        out.push(id);
    }
    for id in &out {
        agent.ports.borrow_mut().remove(id);
        cluster.port_ship(*id);
    }
    Ok(out)
}

fn message_from(
    vm: &mut Vm,
    agent: &AgentContext,
    record: &Value,
    ports: &Value,
) -> JsResult<SerializedMessage> {
    let value = clone::from_record(vm, record)?;
    let ports = ship_ports(vm, agent, ports)?;
    Ok(SerializedMessage { value, ports })
}

/// Builds the delivery arguments of `message` in `realm`: the record and
/// the port ids (claimed for this agent in `realm`).
pub(crate) fn message_args(
    vm: &mut Vm,
    agent: &AgentContext,
    realm: RealmId,
    message: &SerializedMessage,
) -> (Value, Value) {
    let saved = vm.realm;
    vm.realm = realm;
    let record = clone::to_record(vm, &message.value);
    let cluster = agent.cluster();
    let mut ids = Vec::with_capacity(message.ports.len());
    for p in &message.ports {
        cluster.port_claim(*p, &agent.inbox);
        agent.ports.borrow_mut().insert(*p, realm);
        ids.push(Value::Number(p.0 as f64));
    }
    let ports = Value::Object(vm.new_array(ids));
    vm.root(&ports);
    vm.realm = saved;
    (record, ports)
}

// ------------------------------------------------------------ natives

/// `N.kind()`: `window`, `dedicated`, `shared` or `service`.
fn n_kind(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::str(agent(vm).map_or("window", |a| a.kind().name())))
}

/// `N.info()`: `[url, name, module, scope]` of this worker.
fn n_info(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let info = agent(vm).map(|a| a.worker_info()).unwrap_or_default();
    let scope = info.scope.as_deref().map_or(Value::Null, Value::str);
    let a = vm.new_array(vec![
        Value::str(&info.url),
        Value::str(&info.name),
        Value::Bool(info.module),
        scope,
    ]);
    Ok(Value::Object(a))
}

/// `N.workerUrl()`: the URL of this worker (after redirects).
fn n_worker_url(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::str(&env(vm).url.borrow()))
}

/// `N.setDeliver(fn)`: the current realm's delivery hook.
fn n_set_deliver(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let realm = vm.realm;
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    st.realm_hooks
        .retain(|(r, n, _)| !(*r == realm && n == DELIVER_HOOK));
    st.realm_hooks
        .push((realm, DELIVER_HOOK.to_owned(), c.arg(0)));
    Ok(Value::Undefined)
}

/// `N.origin()`: the current realm's origin (serialized as scripts see
/// it).
fn n_origin(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let o = realm_origin(vm);
    Ok(Value::str(crate::frames::display_origin(&o)))
}

/// `N.spawn(url, type, name, credentials)`: starts a dedicated worker for
/// the `Worker` object being constructed; returns its id.
fn n_spawn(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need_agent(vm)?;
    let url = string(vm, &c.arg(0))?;
    let module = string(vm, &c.arg(1))? == "module";
    let name = string(vm, &c.arg(2))?;
    let credentials = string(vm, &c.arg(3))?;
    let id = spawn_worker(
        vm,
        &agent,
        AgentKind::Dedicated,
        url,
        module,
        name,
        credentials,
    )?;
    Ok(Value::Number(id as f64))
}

/// The policies a worker the current realm starts gets if its script comes
/// without a response.
fn inherited_policies(vm: &Vm) -> crate::policies::Policies {
    let env = env(vm);
    let owner = crate::integrity::owner_of_realm(&env, vm.realm);
    crate::policies::inherited(&env, owner)
}

fn spawn_worker(
    vm: &mut Vm,
    agent: &Rc<AgentContext>,
    kind: AgentKind,
    url: String,
    module: bool,
    name: String,
    credentials: String,
) -> JsResult<u64> {
    let cluster = agent.cluster();
    let id = cluster.next_id();
    let inbox = cluster.new_inbox();
    let control = WorkerControl::new(&inbox);
    let realm = vm.realm;
    let origin = new_worker_origin(vm, &url);
    let secure_context = crate::crypto::is_secure_context(vm, realm);
    let mut url = url;
    let mut guard = None;
    if crate::csp::worker(vm, &mut url, &mut guard) {
        if kind == AgentKind::Dedicated {
            agent.workers.borrow_mut().insert(
                id,
                WorkerRecord {
                    realm,
                    inbox,
                    control,
                },
            );
            agent.inbox.push(AgentMessage::Worker {
                worker: id,
                event: WorkerEvent::LoadFailed,
            });
        }
        return Ok(id);
    }
    let inherited = inherited_policies(vm);
    let start = WorkerStart {
        id,
        url,
        kind,
        module,
        name,
        credentials,
        origin,
        secure_context,
        client_url: env(vm).url.borrow().clone(),
        creator_origin: realm_origin(vm),
        policies: inherited,
        guard,
        parent: (kind == AgentKind::Dedicated).then(|| agent.inbox.clone()),
        inbox: inbox.clone(),
        control: control.clone(),
        cluster: cluster.clone(),
        environment: agent.environment(),
        spawner: match agent.spawner() {
            Some(s) => s,
            None => {
                return Err(crate::rt::dom_exception(
                    vm,
                    "NotSupportedError",
                    "Workers are not supported here.",
                ));
            }
        },
        console_to_stderr: agent.console_to_stderr.get()
            || env(vm).state.borrow().console_to_stderr,
        scope: None,
        script: None,
        worklet: None,
    };
    if kind == AgentKind::Dedicated {
        agent.workers.borrow_mut().insert(
            id,
            WorkerRecord {
                realm,
                inbox: inbox.clone(),
                control: control.clone(),
            },
        );
    }
    if !cluster.reserve_worker() {
        crate::dom::window::console_message(
            vm,
            "error",
            "Too many workers are running in this page; the worker was not started.",
        );
        if kind == AgentKind::Dedicated {
            agent.inbox.push(AgentMessage::Worker {
                worker: id,
                event: WorkerEvent::LoadFailed,
            });
        }
        return Ok(id);
    }
    let spawner = start.spawner.clone();
    if let Err(e) = spawner(start) {
        cluster.release_worker();
        crate::dom::window::console_message(
            vm,
            "error",
            &format!("The worker could not be started: {e}"),
        );
        if kind == AgentKind::Dedicated {
            agent.inbox.push(AgentMessage::Worker {
                worker: id,
                event: WorkerEvent::LoadFailed,
            });
        }
    }
    Ok(id)
}

/// Starts the AudioWorkletGlobalScope of an audio context of this agent
/// (a worklet agent on its own thread, see [`crate::audioworklet`]).
/// Returns its bridge, or `None` if no thread could be started.
pub(crate) fn spawn_audio_worklet(
    vm: &mut Vm,
    spec: &crate::audioworklet::WorkletSpec,
) -> Option<Arc<crate::audioworklet::WorkletBridge>> {
    let agent = agent(vm)?;
    let spawner = agent.spawner()?;
    let cluster = agent.cluster();
    let id = cluster.next_id();
    let inbox = cluster.new_inbox();
    let control = WorkerControl::new(&inbox);
    let bridge = Arc::new(crate::audioworklet::WorkletBridge::new(
        spec,
        inbox.clone(),
        agent.inbox.clone(),
        cluster.clone(),
        control.clone(),
    ));
    let url = env(vm).url.borrow().clone();
    let start = WorkerStart {
        id,
        url: url.clone(),
        kind: AgentKind::AudioWorklet,
        module: true,
        name: String::new(),
        credentials: "same-origin".into(),
        origin: realm_origin(vm),
        secure_context: crate::crypto::is_secure_context(vm, vm.realm),
        client_url: url,
        creator_origin: realm_origin(vm),
        policies: inherited_policies(vm),
        guard: None,
        parent: Some(agent.inbox.clone()),
        inbox,
        control,
        cluster: cluster.clone(),
        environment: agent.environment(),
        spawner: spawner.clone(),
        console_to_stderr: agent.console_to_stderr.get()
            || env(vm).state.borrow().console_to_stderr,
        scope: None,
        script: None,
        worklet: Some(bridge.clone()),
    };
    if !cluster.reserve_worker() {
        return None;
    }
    if spawner(start).is_err() {
        cluster.release_worker();
        return None;
    }
    Some(bridge)
}

/// A new entangled pair of ports: the first owned by this agent in the
/// current realm, the second shipped (it moves with a message).
pub(crate) fn port_pair(vm: &mut Vm) -> Option<(PortId, PortId)> {
    let agent = agent(vm)?;
    let cluster = agent.cluster();
    let (mine, theirs) = cluster.new_channel(&agent.inbox);
    agent.ports.borrow_mut().insert(mine, vm.realm);
    cluster.port_ship(theirs);
    Some((mine, theirs))
}

/// Serializes a value for another agent from a record of `workers.js`'s
/// serializer and the ids of the transferred ports.
pub(crate) fn serialize_message(
    vm: &mut Vm,
    record: &Value,
    ports: &Value,
) -> JsResult<SerializedMessage> {
    let agent = need_agent(vm)?;
    message_from(vm, &agent, record, ports)
}

/// `N.shared(url, name, type, credentials)`: connects to (or starts) the
/// shared worker; returns the id of the creator's end of the new channel.
/// A worker that does not run in this renderer is asked for through the
/// broker when the cluster has one (see [`remote`]).
fn n_shared(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need_agent(vm)?;
    let url = string(vm, &c.arg(0))?;
    let name = string(vm, &c.arg(1))?;
    let module = string(vm, &c.arg(2))? == "module";
    let credentials = string(vm, &c.arg(3))?;
    let cluster = agent.cluster();
    let origin = realm_origin(vm);
    let Some(spawner) = agent.spawner() else {
        return Err(crate::rt::dom_exception(
            vm,
            "NotSupportedError",
            "Workers are not supported here.",
        ));
    };
    agent.shared_worker.set(true);
    let (mine, theirs) = cluster.new_channel(&agent.inbox);
    agent.ports.borrow_mut().insert(mine, vm.realm);
    cluster.port_ship(theirs);
    // (Its constructor asked `N.workerAllowed` first.)
    let guard = crate::csp::worker_guard(vm);
    let pending = remote::PendingShared {
        policies: inherited_policies(vm),
        guard,
        origin: origin.clone(),
        url: url.clone(),
        name: name.clone(),
        module,
        credentials,
        client_url: env(vm).url.borrow().clone(),
        port: theirs,
        owner: agent.inbox.id(),
        console_to_stderr: agent.console_to_stderr.get()
            || env(vm).state.borrow().console_to_stderr,
        runtime: remote::HostRuntime {
            spawner,
            environment: agent.environment(),
        },
    };
    let local = cluster.find_shared(&origin, &url, &name).is_some();
    if !local && cluster.relays(&origin) {
        cluster.shared_connect_remote(pending);
    } else if let Err(e) = start_and_connect(&cluster, pending) {
        agent.ports.borrow_mut().remove(&mine);
        cluster.port_close(mine);
        cluster.port_close(theirs);
        return Err(crate::rt::dom_exception(vm, e.0, &e.1));
    }
    Ok(Value::Number(mine.0 as f64))
}

/// Connects the client port of `p` to the running shared worker, starting
/// it first if needed. Returns the worker's inbox id, or the exception
/// (name, message) for the constructor.
fn start_and_connect(
    cluster: &Arc<Cluster>,
    p: remote::PendingShared,
) -> Result<u64, (&'static str, String)> {
    let entry = match cluster.find_shared(&p.origin, &p.url, &p.name) {
        Some(e) => e,
        None => {
            let inbox = cluster.new_inbox();
            let control = WorkerControl::new(&inbox);
            let start = WorkerStart {
                id: cluster.next_id(),
                url: p.url.clone(),
                kind: AgentKind::Shared,
                module: p.module,
                name: p.name.clone(),
                credentials: p.credentials.clone(),
                // Matched by its constructor's origin (`p.origin`), but a
                // data: worker runs with an opaque origin of its own.
                origin: if p.url.starts_with("data:") && !is_object_url(&p.url) {
                    crate::frames::opaque_origin()
                } else {
                    p.origin.clone()
                },
                // A shared worker's URL is of its constructor's origin; a
                // data: one is as secure as the page that asked for it.
                secure_context: crate::crypto::url_is_secure(&p.url)
                    .filter(|_| !p.url.starts_with("data:"))
                    .or_else(|| crate::crypto::url_is_secure(&p.client_url))
                    .unwrap_or(true),
                client_url: p.client_url.clone(),
                creator_origin: p.origin.clone(),
                policies: p.policies.clone(),
                guard: p.guard.clone(),
                parent: None,
                inbox: inbox.clone(),
                control: control.clone(),
                cluster: cluster.clone(),
                environment: p.runtime.environment.clone(),
                spawner: p.runtime.spawner.clone(),
                console_to_stderr: p.console_to_stderr,
                scope: None,
                script: None,
                worklet: None,
            };
            if !cluster.reserve_worker() {
                return Err(("QuotaExceededError", "Too many workers are running.".into()));
            }
            let spawner = start.spawner.clone();
            if let Err(e) = spawner(start) {
                cluster.release_worker();
                return Err((
                    "NotSupportedError",
                    format!("The shared worker could not be started: {e}"),
                ));
            }
            let entry = SharedWorkerEntry {
                origin: p.origin.clone(),
                url: p.url.clone(),
                name: p.name.clone(),
                inbox,
                control,
                owners: Vec::new(),
            };
            cluster.add_shared(entry.clone());
            if cluster.relays(&p.origin) {
                // The broker learns (again) that this renderer hosts it.
                cluster.mark_hosted(&entry);
                cluster.emit_one(remote::RelayOut::SharedHosted {
                    origin: p.origin.clone(),
                    url: p.url.clone(),
                    name: p.name.clone(),
                });
            }
            entry
        }
    };
    cluster.add_shared_owner(entry.inbox.id(), p.owner);
    if !entry.inbox.push(AgentMessage::Connect { port: p.port }) {
        // It stopped meanwhile: another one takes its place.
        cluster.worker_exited(&entry.inbox);
        return start_and_connect(cluster, p);
    }
    Ok(entry.inbox.id())
}

/// The broker made this renderer the host of a shared worker, or a client
/// in another renderer connects to one it hosts: connect the client's port
/// (see [`Cluster::relay_in`]). Returns the worker's inbox id.
pub(crate) fn connect_hosted(cluster: &Arc<Cluster>, p: remote::PendingShared) -> Option<u64> {
    start_and_connect(cluster, p).ok()
}

/// `N.workerPost(id, record, ports)`: a message to a dedicated worker.
fn n_worker_post(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need_agent(vm)?;
    let id = id_arg(vm, &c.arg(0))?;
    let message = message_from(vm, &agent, &c.arg(1), &c.arg(2))?;
    let target = agent.workers.borrow().get(&id).map(|w| w.inbox.clone());
    if let Some(inbox) = target {
        inbox.push(AgentMessage::Global(message));
    }
    Ok(Value::Undefined)
}

/// `N.terminate(id)`.
fn n_terminate(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need_agent(vm)?;
    let id = id_arg(vm, &c.arg(0))?;
    let w = agent.workers.borrow_mut().remove(&id);
    if let Some(w) = w {
        w.control.terminate();
    }
    Ok(Value::Undefined)
}

/// `N.parentPost(record, ports)`: a dedicated worker's `postMessage`.
fn n_parent_post(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need_agent(vm)?;
    let message = message_from(vm, &agent, &c.arg(0), &c.arg(1))?;
    if !agent.is_closing() {
        agent.report_to_parent(WorkerEvent::Message(message));
    }
    Ok(Value::Undefined)
}

/// `N.close()`: `self.close()` in a worker.
fn n_close(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(a) = agent(vm) {
        a.closing.set(true);
        a.inbox.notify();
    }
    Ok(Value::Undefined)
}

/// `N.channel()`: a new entangled pair `[port1, port2]`.
fn n_channel(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need_agent(vm)?;
    let (a, b) = agent.cluster().new_channel(&agent.inbox);
    let realm = vm.realm;
    agent.ports.borrow_mut().insert(a, realm);
    agent.ports.borrow_mut().insert(b, realm);
    Ok(Value::Object(vm.new_array(vec![
        Value::Number(a.0 as f64),
        Value::Number(b.0 as f64),
    ])))
}

/// `N.portPost(id, record, ports)`.
fn n_port_post(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need_agent(vm)?;
    let id = PortId(id_arg(vm, &c.arg(0))?);
    let message = message_from(vm, &agent, &c.arg(1), &c.arg(2))?;
    agent.cluster().port_post(id, message);
    Ok(Value::Undefined)
}

/// `N.remotePost(win, record, portIds, targetOrigin)`: `postMessage` to a
/// window in another renderer process (out-of-process iframes, D-26):
/// the value travels encoded and the transferred ports move to links.
fn n_remote_post(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need_agent(vm)?;
    let Some(target) = crate::oopif::remote_id(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let target_origin = vm.to_string(&c.arg(3))?.to_rust_string();
    let target_origin = crate::oopif::check_target_origin(vm, &target_origin)?;
    let message = message_from(vm, &agent, &c.arg(1), &c.arg(2))?;
    let links = agent.cluster().export_ports(&message.ports);
    let payload = clone::encode(&message.value);
    crate::oopif::post(vm, target, payload, links, target_origin);
    Ok(Value::Undefined)
}

/// Delivers a window message from another renderer process to the window
/// of `realm` (see [`crate::oopif::deliver`]): `ports` were imported from
/// the message's links. Returns `false` if nothing could take it (no
/// agent, or the prelude is not loaded), after closing the ports.
pub(crate) fn deliver_remote_message(
    vm: &mut Vm,
    realm: RealmId,
    value: clone::SerializedValue,
    ports: Vec<PortId>,
    origin: &str,
    source: Value,
) -> bool {
    let Some(agent) = agent(vm) else {
        return false;
    };
    let saved = vm.realm;
    vm.realm = realm;
    // The messaging prelude handles the event (and the ports).
    lazy::load(vm, lazy::Lazy::Workers);
    vm.realm = saved;
    let Some(hook) = deliver_hook(vm, realm) else {
        agent.cluster().close_imported(&ports);
        return false;
    };
    let message = SerializedMessage { value, ports };
    let (record, ports) = message_args(vm, &agent, realm, &message);
    let saved = vm.realm;
    vm.realm = realm;
    queue_task(
        vm,
        hook,
        vec![
            Value::str("remote-message"),
            Value::Number(0.0),
            record,
            ports,
            Value::str(origin),
            source,
        ],
    );
    vm.realm = saved;
    true
}

/// `N.portStart(id)`: enables the port message queue.
fn n_port_start(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need_agent(vm)?;
    let id = PortId(id_arg(vm, &c.arg(0))?);
    if agent.ports.borrow().contains_key(&id) {
        agent.cluster().port_start(id);
    }
    Ok(Value::Undefined)
}

/// `N.portClose(id)`.
fn n_port_close(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need_agent(vm)?;
    let id = PortId(id_arg(vm, &c.arg(0))?);
    if agent.ports.borrow_mut().remove(&id).is_some() {
        agent.cluster().port_close(id);
    }
    Ok(Value::Undefined)
}

/// `N.portEntangled(id)`: whether the port still has a peer.
fn n_port_entangled(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need_agent(vm)?;
    let id = PortId(id_arg(vm, &c.arg(0))?);
    Ok(Value::Bool(agent.cluster().port_entangled(id)))
}

/// `N.bcOpen(name)`: subscribes to a broadcast channel; returns the
/// subscription id.
fn n_bc_open(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need_agent(vm)?;
    let name = string(vm, &c.arg(0))?;
    let origin = realm_origin(vm);
    let id = agent.cluster().subscribe(&origin, &name, &agent.inbox);
    agent.channels.borrow_mut().insert(id, vm.realm);
    Ok(Value::Number(id as f64))
}

/// `N.bcPost(id, record)`.
fn n_bc_post(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need_agent(vm)?;
    let id = id_arg(vm, &c.arg(0))?;
    let value = clone::from_record(vm, &c.arg(1))?;
    agent.cluster().broadcast(
        id,
        &SerializedMessage {
            value,
            ports: Vec::new(),
        },
    );
    Ok(Value::Undefined)
}

/// `N.bcClose(id)`.
fn n_bc_close(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need_agent(vm)?;
    let id = id_arg(vm, &c.arg(0))?;
    agent.channels.borrow_mut().remove(&id);
    agent.cluster().unsubscribe(id);
    Ok(Value::Undefined)
}

/// `N.importScript(url)`: fetches a classic script for `importScripts()`
/// and evaluates it in the worker's global scope (exceptions propagate).
fn n_import_script(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let agent = need_agent(vm)?;
    let url = string(vm, &c.arg(0))?;
    if crate::integrity::blocks(
        &env(vm),
        None,
        crate::integrity::Destination::Script,
        &url,
        false,
        "",
    ) {
        return Err(crate::rt::dom_exception(
            vm,
            "NetworkError",
            &format!(
                "Failed to execute 'importScripts': The script at '{url}' was blocked by the \
                 Integrity-Policy of the worker."
            ),
        ));
    }
    let mut url = url;
    let mut guard = None;
    if crate::csp::imported_script(vm, &mut url, &mut guard) {
        return Err(crate::rt::dom_exception(
            vm,
            "NetworkError",
            &format!(
                "Failed to execute 'importScripts': The script at '{url}' was blocked by the \
                 Content Security Policy of the worker."
            ),
        ));
    }
    let client_url = env(vm).url.borrow().clone();
    let request = ScriptRequest {
        csp: guard,
        url: url.clone(),
        client_url,
        origin: realm_origin(vm),
        module: false,
        credentials: "same-origin".into(),
        destination: ScriptDestination::Script,
    };
    let response = match service::cached_script(&agent, &url) {
        Some(r) => Ok(r),
        None => agent.environment().fetch_script(&request),
    };
    let response = match response {
        Ok(r) if is_javascript_mime(&r.content_type) || r.content_type.is_empty() => r,
        Ok(r) => {
            return Err(crate::rt::dom_exception(
                vm,
                "NetworkError",
                &format!(
                    "Failed to execute 'importScripts': The script at '{url}' has an unsupported MIME type ('{}').",
                    r.content_type
                ),
            ));
        }
        Err(e) => {
            return Err(crate::rt::dom_exception(
                vm,
                "NetworkError",
                &format!(
                    "Failed to execute 'importScripts': The script at '{url}' failed to load ({e})."
                ),
            ));
        }
    };
    service::record_imported_script(&agent, &response);
    // https://html.spec.whatwg.org/#muted-errors
    let origin = realm_origin(vm);
    let muted = response.url.starts_with("http")
        && crate::frames::origin_of_url(&response.url, None) != origin;
    crate::rejections::set_muted(&env(vm), &response.url, muted);
    let saved = std::mem::replace(&mut vm.script_path, response.url.clone());
    let realm = vm.realm;
    let r = vm.eval_script_in(&response.body, realm);
    vm.script_path = saved;
    match r {
        Ok(_) => Ok(Value::Undefined),
        // (The worker may not learn what is in a script of another origin.)
        Err(
            oxide_js::vm::eval::ScriptError::Syntax(_)
            | oxide_js::vm::eval::ScriptError::Throw(oxide_js::vm::Throw::Value(_)),
        ) if muted => Err(crate::rt::dom_exception(
            vm,
            "NetworkError",
            &format!("Failed to execute 'importScripts': The script at '{url}' threw an error."),
        )),
        Err(oxide_js::vm::eval::ScriptError::Syntax(m)) => {
            Err(vm.throw_error(oxide_js::vm::ErrorType::Syntax, &m))
        }
        Err(oxide_js::vm::eval::ScriptError::Throw(t)) => Err(t),
    }
}

/// Whether `mime` is a JavaScript MIME type essence (MIME Sniffing §4.6).
pub fn is_javascript_mime(mime: &str) -> bool {
    let m = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(
        m.as_str(),
        "application/ecmascript"
            | "application/javascript"
            | "application/x-ecmascript"
            | "application/x-javascript"
            | "text/ecmascript"
            | "text/javascript"
            | "text/javascript1.0"
            | "text/javascript1.1"
            | "text/javascript1.2"
            | "text/javascript1.3"
            | "text/javascript1.4"
            | "text/javascript1.5"
            | "text/jscript"
            | "text/livescript"
            | "text/x-ecmascript"
            | "text/x-javascript"
    )
}

/// `N.wasmModule(bytes)`: the `WebAssembly.Module` of an `ArrayBuffer` a
/// module was serialized to (structured cloning compiles nothing new, so
/// the Content Security Policy is not asked).
fn n_wasm_module(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let bytes = crate::view::bytes_of(vm, &c.arg(0))?.unwrap_or_default();
    Ok(Value::Object(
        oxide_js::raw::wasm::jsapi::new_module_object(vm, &bytes)?,
    ))
}

/// `N.wasmModuleBytes(value)`: the bytes of a `WebAssembly.Module` (an
/// `ArrayBuffer`), or `undefined` for other values (structured cloning).
fn n_wasm_module_bytes(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(o) = c.arg(0).as_object() else {
        return Ok(Value::Undefined);
    };
    match oxide_js::raw::wasm::jsapi::module_of_object(vm, o) {
        Some(m) => Ok(clone::new_array_buffer(vm, m.bytes.to_vec())),
        None => Ok(Value::Undefined),
    }
}

/// `N.cloneRecord(record)`: a deep copy of a serialization record (its
/// strings and buffers copied), for `structuredClone` within one realm.
fn n_clone_record(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let value = clone::from_record(vm, &c.arg(0))?;
    Ok(clone::to_record(vm, &value))
}

/// `N.workerCount()`: number of live workers in the cluster (tests).
fn n_worker_count(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Number(
        agent(vm).map_or(0.0, |a| a.cluster().live_workers() as f64),
    ))
}

/// `N.loadedGlobal(name)`: the value of global `name` if it is a data
/// property, else undefined, without loading a lazily loaded prelude (a
/// descriptor lookup of a stub would: see `lazy`).
fn n_loaded_global(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let name = vm.to_string(&c.arg(0))?;
    let global = vm.current_realm().global;
    Ok(vm
        .ordinary_get_own(global, &PropertyKey::String(name))
        .and_then(|d| d.value)
        .unwrap_or(Value::Undefined))
}

/// `N.esGlobals()`: the names of the ECMAScript global properties (the
/// globals a worker keeps besides its Web APIs).
fn n_es_globals(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let names: Vec<Value> = es_global_names().iter().map(|n| Value::str(n)).collect();
    Ok(Value::Object(vm.new_array(names)))
}

/// The own property names of a fresh global object (computed once).
fn es_global_names() -> &'static [String] {
    static NAMES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        let mut rt = oxide_js::Runtime::new_bare();
        let vm = rt.vm_mut();
        let g = vm.current_realm().global;
        vm.ordinary_own_keys(g)
            .iter()
            .filter(|k| !k.is_symbol())
            .map(|k| k.to_js_string().to_rust_string())
            .collect()
    })
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("kind", 0, n_kind),
    ("loadedGlobal", 1, n_loaded_global),
    ("info", 0, n_info),
    ("workerUrl", 0, n_worker_url),
    ("setDeliver", 1, n_set_deliver),
    ("origin", 0, n_origin),
    ("spawn", 4, n_spawn),
    ("connectShared", 4, n_shared),
    ("workerPost", 3, n_worker_post),
    ("terminate", 1, n_terminate),
    ("parentPost", 2, n_parent_post),
    ("close", 0, n_close),
    ("channel", 0, n_channel),
    ("portPost", 3, n_port_post),
    ("remotePost", 4, n_remote_post),
    ("portStart", 1, n_port_start),
    ("portClose", 1, n_port_close),
    ("portEntangled", 1, n_port_entangled),
    ("bcOpen", 1, n_bc_open),
    ("bcPost", 2, n_bc_post),
    ("bcClose", 1, n_bc_close),
    ("importScript", 1, n_import_script),
    ("workerCount", 0, n_worker_count),
    ("esGlobals", 0, n_es_globals),
    ("load", 1, lazy::n_load),
    ("cloneRecord", 1, n_clone_record),
    ("errorStack", 1, clone::n_error_stack),
    ("setErrorStack", 2, clone::n_set_error_stack),
    ("isDOMException", 1, clone::n_is_dom_exception),
    ("trustedString", 3, crate::trusted_types::n_trusted_string),
    ("queueTask", 1, crate::storage::n_queue_task),
    ("workerAllowed", 1, crate::csp::n_worker_allowed),
    ("wasmModule", 1, n_wasm_module),
    ("wasmModuleBytes", 1, n_wasm_module_bytes),
    ("trusted", 1, crate::view::n_trusted),
    ("dispatch", 2, crate::view::n_dispatch),
    ("setHook", 2, crate::view::n_set_hook),
    ("swRegister", 4, service::n_register),
    ("swCall", 2, service::n_call),
    ("swPost", 3, service::n_post),
    ("swRespond", 3, service::n_respond),
    ("swDone", 2, service::n_done),
    ("swClients", 2, service::n_clients),
    ("swClientPost", 3, service::n_client_post),
];

/// Window realms: installs [`WORKERS_PRELUDE`] lazily (see [`lazy`]). The
/// prelude costs a few milliseconds to compile, and most pages never use
/// workers, message channels or service workers; it runs on the first use
/// of one of its globals or of `navigator.serviceWorker`. A secure
/// document is a service worker client from the start all the same (its
/// controller is decided when it is created).
pub(crate) fn install_workers_prelude(vm: &mut Vm) {
    lazy::install(vm, lazy::Lazy::Workers);
    // After start-up (the page's agent is attached by then).
    let check = vm.new_native(PropertyKey::from("swCheck"), 0, n_sw_check, false);
    vm.enqueue_job(oxide_js::vm::vm::Job::Callback {
        f: Value::Object(check),
        args: Vec::new(),
    });
}

/// The globals [`WORKERS_PRELUDE`] defines in window realms.
pub const WINDOW_GLOBALS: &[&str] = &[
    "MessagePort",
    "MessageChannel",
    "BroadcastChannel",
    "Worker",
    "SharedWorker",
    "ServiceWorker",
    "ServiceWorkerRegistration",
    "ServiceWorkerContainer",
    "NavigationPreloadManager",
];

/// Runs [`WORKERS_PRELUDE`] in the current realm now.
pub(crate) fn install_full_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:workers", WORKERS_PRELUDE, NATIVES);
}

/// The start-up step of a window realm: it becomes a service worker
/// client (see [`install_workers_prelude`]).
fn n_sw_check(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    service::become_client_at_startup(vm);
    Ok(Value::Undefined)
}

// ------------------------------------------------------------ the event loop side

/// Turns the messages in this runtime's inbox into tasks (call from the
/// event loop, like `storage::pump`). Returns whether any message was
/// handled.
pub fn pump(vm: &mut Vm) -> bool {
    let Some(agent) = agent(vm) else {
        return false;
    };
    let messages = agent.inbox.drain();
    let any = !messages.is_empty();
    for m in messages {
        handle_message(vm, &agent, m);
    }
    any
}

fn handle_message(vm: &mut Vm, agent: &Rc<AgentContext>, m: AgentMessage) {
    match m {
        AgentMessage::Wake => {}
        AgentMessage::Console { level, text } => {
            crate::dom::window::console_message(vm, level, &text);
        }
        AgentMessage::Worker { worker, event } => {
            let realm = agent.workers.borrow().get(&worker).map(|w| w.realm);
            let Some(realm) = realm else { return };
            let Some(hook) = deliver_hook(vm, realm) else {
                return;
            };
            let id = Value::Number(worker as f64);
            let args = match event {
                WorkerEvent::Message(message) => {
                    let (record, ports) = message_args(vm, agent, realm, &message);
                    vec![Value::str("worker-message"), id, record, ports]
                }
                WorkerEvent::MessageError => vec![Value::str("worker-messageerror"), id],
                WorkerEvent::Error {
                    message,
                    filename,
                    lineno,
                    colno,
                } => vec![
                    Value::str("worker-error"),
                    id,
                    Value::str(&message),
                    Value::str(&filename),
                    Value::Number(f64::from(lineno)),
                    Value::Number(f64::from(colno)),
                ],
                WorkerEvent::LoadFailed => vec![Value::str("worker-loadfailed"), id],
            };
            queue_task(vm, hook, args);
        }
        AgentMessage::Global(message) => {
            if agent.is_closing() {
                return;
            }
            let realm = main_realm(vm);
            let Some(hook) = deliver_hook(vm, realm) else {
                return;
            };
            let (record, ports) = message_args(vm, agent, realm, &message);
            queue_task(
                vm,
                hook,
                vec![
                    Value::str("global-message"),
                    Value::Undefined,
                    record,
                    ports,
                ],
            );
        }
        AgentMessage::Port { port, message } => {
            let realm = agent.ports.borrow().get(&port).copied();
            let Some(realm) = realm else {
                // Transferred away (or closed) since: route to the owner.
                let cluster = agent.cluster();
                if !cluster.owns_port(port, &agent.inbox) {
                    cluster.port_requeue(port, message);
                }
                return;
            };
            let Some(hook) = deliver_hook(vm, realm) else {
                return;
            };
            if message.value == SerializedValue::WorkerFailed {
                let id = Value::Number(port.0 as f64);
                queue_task(vm, hook, vec![Value::str("shared-loadfailed"), id]);
                return;
            }
            let (record, ports) = message_args(vm, agent, realm, &message);
            queue_task(
                vm,
                hook,
                vec![
                    Value::str("port-message"),
                    Value::Number(port.0 as f64),
                    record,
                    ports,
                ],
            );
        }
        AgentMessage::Broadcast {
            channel,
            origin,
            message,
        } => {
            let realm = agent.channels.borrow().get(&channel).copied();
            let Some(realm) = realm else { return };
            let Some(hook) = deliver_hook(vm, realm) else {
                return;
            };
            let (record, _) = message_args(vm, agent, realm, &message);
            queue_task(
                vm,
                hook,
                vec![
                    Value::str("broadcast"),
                    Value::Number(channel as f64),
                    record,
                    Value::str(crate::frames::display_origin(&origin)),
                ],
            );
        }
        AgentMessage::Connect { port } => {
            let realm = main_realm(vm);
            let Some(hook) = deliver_hook(vm, realm) else {
                return;
            };
            agent.cluster().port_claim(port, &agent.inbox);
            agent.ports.borrow_mut().insert(port, realm);
            queue_task(
                vm,
                hook,
                vec![Value::str("connect"), Value::Number(port.0 as f64)],
            );
        }
        AgentMessage::Service(s) => service::handle_message(vm, agent, s),
        AgentMessage::WebSocket { socket, event } => crate::websocket::deliver(vm, socket, event),
        AgentMessage::NetStream { stream, event } => {
            crate::netstream::deliver(vm, stream, event);
            let _ = crate::loadtiming::flush(vm);
        }
        AgentMessage::Rtc { peer, event } => crate::webrtc::deliver(vm, peer, event),
        AgentMessage::WebAudio { context, event } => crate::webaudio::deliver(vm, context, event),
        AgentMessage::MediaJob { job, event } => crate::mediajobs::deliver(vm, job, event),
    }
}

/// Called when an exception was not handled at a worker's global scope:
/// a dedicated worker reports it to its `Worker` object (where an `error`
/// event fires). Returns whether it was forwarded (then the worker's own
/// console stays quiet).
pub fn forward_uncaught(vm: &Vm, message: &str, filename: &str, lineno: u32, colno: u32) -> bool {
    let Some(agent) = agent(vm) else {
        return false;
    };
    if agent.kind() != AgentKind::Dedicated {
        return false;
    }
    agent.report_to_parent(WorkerEvent::Error {
        message: format!("Uncaught {message}"),
        filename: filename.to_owned(),
        lineno,
        colno,
    })
}

/// Calls the prelude hook that turns the runtime's window realm into a
/// worker global scope (removing the DOM and window-only APIs, adding
/// `WorkerGlobalScope` members). Call right after the runtime was created.
pub fn become_worker_scope(vm: &mut Vm, kind: AgentKind) -> JsResult<()> {
    // The window's `[LegacyUnforgeable]` members (`window`, `document`,
    // `location`, `top`) are not configurable; make every non-ECMAScript
    // one configurable so that the scope can remove or replace it.
    let global = vm.current_realm().global;
    let es = es_global_names();
    for key in vm.ordinary_own_keys(global) {
        if key.is_symbol() {
            continue;
        }
        let name = key.to_js_string().to_rust_string();
        if es.contains(&name) {
            continue;
        }
        let Some(d) = vm.ordinary_get_own(global, &key) else {
            continue;
        };
        if d.configurable != Some(false) {
            continue;
        }
        // Same value (the scope may still read it), now configurable.
        if d.is_accessor() {
            let obj = |v: Option<Value>| match v {
                Some(Value::Object(o)) => Some(o),
                _ => None,
            };
            let (get, set) = (obj(d.get), obj(d.set));
            vm.define_accessor(global, key, get, set, crate::rt::attrs::CONFIGURABLE);
        } else {
            let v = d.value.unwrap_or(Value::Undefined);
            vm.define_value(global, key, v, crate::rt::attrs::WC);
        }
    }
    crate::view::call_hook(vm, "workerScope", &[Value::str(kind.name())]).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_urls_decode() {
        assert_eq!(
            decode_data_url("data:text/javascript,postMessage(1)%3B"),
            Some(("text/javascript".into(), b"postMessage(1);".to_vec()))
        );
        assert_eq!(
            decode_data_url("data:application/javascript;base64,cG9zdE1lc3NhZ2UoMik="),
            Some(("application/javascript".into(), b"postMessage(2)".to_vec()))
        );
        assert_eq!(
            decode_data_url("data:,x").map(|d| d.0),
            Some("text/plain".into())
        );
        assert_eq!(decode_data_url("https://x/"), None);
        assert!(is_javascript_mime("text/javascript; charset=utf-8"));
        assert!(!is_javascript_mime("text/html"));
    }
}
