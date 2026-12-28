//! Workers in the renderer (requirement API-006).
//!
//! The renderer gives the pages it hosts:
//!
//! - **one agent cluster** ([`Cluster`]): every page and worker of this
//!   renderer can exchange message ports and reach each other's broadcast
//!   channels and shared workers (same origin only — the cluster keys
//!   channels and shared workers by origin). Other renderers of the same
//!   site (other tabs) are reached through the browser's broker once it
//!   announces itself ([`BrokerEvent::Connect`]): broadcasts, shared
//!   worker connections and entangled ports cross processes as
//!   [`BrokerRequest`] / [`BrokerEvent`] messages (see
//!   `rustomium_bindings::workers::remote`).
//! - **a worker environment** ([`RendererWorkerEnvironment`]): worker
//!   threads fetch their scripts and run `fetch()`/XHR through this
//!   renderer's site-locked network connection with the worker's origin, so
//!   the network service enforces CORS and the site lock exactly as for
//!   the page; the request policy is the page's (`netapi`).
//! - **storage routing** ([`StorageRouter`]): the renderer has one storage
//!   connection, whose IndexedDB events arrive on one queue. The router hands
//!   each runtime (the page, each worker) its own backend and sends every
//!   event to the runtime that made the request (by request, connection
//!   and transaction id); `storage` events go to all. The storage service
//!   applies the same site lock to worker requests.
//! - **wake-ups**: a message for the page (from a worker, a port or a
//!   channel) wakes the renderer loop, which runs the page's event loop.
//!
//! Workers are bounded per renderer ([`MAX_WORKERS`]); each has the step
//! and heap budgets of `rustomium_script::workers`, and a page's workers are
//! terminated when the page goes away (navigation, tab close).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};

use rustomium_bindings::workers::{
    Cluster, ScriptDestination, ScriptRequest, ScriptResponse, WorkerEnvironment,
};
use rustomium_net::{CredentialsMode, Destination, FetchRequest, NetClient, Purpose, RequestMode};
use rustomium_script::{NetRequest, NetResponse, Page};
use rustomium_storage::protocol::Call;
use rustomium_storage::{StorageBackend, StorageClient};
use rustomium_url::Url;

use crate::loader::Event;

/// Concurrently running workers per renderer.
pub(crate) const MAX_WORKERS: usize = 32;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ------------------------------------------------------------ storage routing

use rustomium_bindings::workers::storage_router::{ConsumerWaker, StorageRouter};

/// A router over the renderer's storage connection (its events wake the
/// runtimes they belong to).
fn storage_router(client: StorageClient) -> Arc<StorageRouter> {
    let backend: Arc<dyn StorageBackend + Send + Sync> = Arc::new(client.clone());
    let router = StorageRouter::new(backend);
    let weak = Arc::downgrade(&router);
    client.set_waker(Some(Arc::new(move || {
        if let Some(r) = weak.upgrade() {
            r.distribute();
        }
    })));
    router
}

// ------------------------------------------------------------ the environment

/// Worker services over the renderer's network and storage connections.
#[derive(Debug)]
pub(crate) struct RendererWorkerEnvironment {
    net: NetClient,
    storage: Option<Arc<StorageRouter>>,
    jobs: Arc<crate::renderer::JobBroker>,
}

/// Whether a client at `client` may load the worker script at `url`
/// (the page's script policy).
fn script_allowed(client: &Url, url: &Url) -> bool {
    match url.scheme() {
        "http" | "https" => !(client.scheme() == "https" && url.scheme() == "http"),
        "file" => client.scheme() == "file",
        s if rustomium_net::is_custom_scheme(s) => client.scheme() == s,
        _ => false,
    }
}

fn essence(content_type: Option<&str>) -> String {
    content_type
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

impl WorkerEnvironment for RendererWorkerEnvironment {
    // Each worker thread has its own GL link (and context limit).
    fn webgl_transport(&self) -> Option<std::rc::Rc<dyn rustomium_webgl::context::Transport>> {
        crate::webgl::transport()
    }

    fn media_jobs(&self) -> Option<Arc<dyn rustomium_bindings::mediajobs::MediaJobs>> {
        Some(self.jobs.clone())
    }

    fn websocket_connect(
        &self,
        request: rustomium_bindings::websocket::SocketRequest,
        sink: rustomium_bindings::websocket::SocketSink,
    ) -> Result<Box<dyn rustomium_bindings::websocket::SocketHandle>, String> {
        crate::websocket::connect(&self.net, request, sink)
    }

    fn fetch_script(&self, request: &ScriptRequest) -> Result<ScriptResponse, String> {
        if let Some((content_type, body)) =
            rustomium_bindings::workers::decode_data_url(&request.url)
        {
            return Ok(ScriptResponse {
                url: request.url.clone(),
                content_type,
                body: String::from_utf8_lossy(&body).into_owned(),
                ..ScriptResponse::default()
            });
        }
        let client =
            Url::parse(&request.client_url).map_err(|_| "invalid client URL".to_owned())?;
        let url = Url::parse(&request.url).map_err(|_| format!("invalid URL {}", request.url))?;
        if !script_allowed(&client, &url) {
            return Err(format!("loading {} is not allowed", request.url));
        }
        let fetch = match url.scheme() {
            "file" => crate::renderer::local_subresource_request(&client, &url)
                .ok_or_else(|| "file: scripts need a file: client".to_owned())?,
            s if rustomium_net::is_custom_scheme(s) => {
                crate::renderer::custom_scheme_request(&client, &url)
                    .ok_or_else(|| format!("{s}: scripts need a {s}: client"))?
            }
            _ => {
                let mut r =
                    FetchRequest::get(url.href()).with_destination(match request.destination {
                        ScriptDestination::Json => Destination::Json,
                        ScriptDestination::Text => Destination::Text,
                        _ => Destination::Script,
                    });
                r.origin = Some(request.origin.clone());
                // Worker main scripts are same-origin requests; module
                // imports use CORS; importScripts() is no-cors.
                r.mode = match request.destination {
                    ScriptDestination::Script if !request.module => RequestMode::NoCors,
                    ScriptDestination::Script
                    | ScriptDestination::Json
                    | ScriptDestination::Text
                    | ScriptDestination::AudioWorklet => RequestMode::Cors,
                    _ => RequestMode::SameOrigin,
                };
                r.purpose = match request.destination {
                    ScriptDestination::Worker => Some(Purpose::Worker),
                    ScriptDestination::SharedWorker => Some(Purpose::SharedWorker),
                    ScriptDestination::ServiceWorker => Some(Purpose::ServiceWorker),
                    ScriptDestination::AudioWorklet => Some(Purpose::AudioWorklet),
                    _ => None,
                };
                r.credentials = match request.credentials.as_str() {
                    "omit" => CredentialsMode::Omit,
                    "include" => CredentialsMode::Include,
                    _ => CredentialsMode::SameOrigin,
                };
                if request.destination == ScriptDestination::ServiceWorker {
                    r = r.with_header("service-worker", "script");
                }
                r
            }
        };
        let fetch = fetch.with_csp(request.csp.clone());
        let response = self.net.fetch(fetch).map_err(|e| e.to_string())?;
        if !response.ok() {
            return Err(format!("HTTP {}", response.status));
        }
        let content_type = essence(response.headers.get("content-type").as_deref());
        let service_worker_allowed = (request.destination == ScriptDestination::ServiceWorker)
            .then(|| response.headers.get("service-worker-allowed"))
            .flatten()
            .map(|v| v.to_string());
        Ok(ScriptResponse {
            url: if response.url.is_empty() {
                url.href()
            } else {
                response.url.clone()
            },
            content_type,
            policies: policies_of(&response),
            body: response.text(),
            service_worker_allowed,
        })
    }

    fn net(&self, client_url: &str, request: NetRequest) -> Result<NetResponse, String> {
        if let Some((content_type, body)) =
            rustomium_bindings::workers::decode_data_url(&request.url)
        {
            rustomium_bindings::integrity::check_unsigned(&request.integrity, &request.url)?;
            return Ok(NetResponse {
                status: 200,
                status_text: "OK".into(),
                url: request.url,
                headers: vec![("content-type".into(), content_type)],
                kind: "basic".into(),
                body,
                ..NetResponse::default()
            });
        }
        let client = Url::parse(client_url).map_err(|_| "invalid client URL".to_owned())?;
        let prepared = crate::netapi::prepare(&client, &request)?;
        if let Some(r) = crate::netapi::data_response(&prepared) {
            return r;
        }
        let response = self
            .net
            .fetch(prepared.request.clone())
            .map_err(|e| e.to_string())?;
        crate::netapi::finish(&prepared, response)
    }

    fn net_stream(
        &self,
        client_url: &str,
        request: NetRequest,
        options: rustomium_bindings::netstream::StreamOptions,
        sink: rustomium_bindings::netstream::StreamSink,
    ) -> Option<Result<Box<dyn rustomium_bindings::netstream::StreamHandle>, String>> {
        if let Some((content_type, body)) =
            rustomium_bindings::workers::decode_data_url(&request.url)
        {
            if let Err(e) =
                rustomium_bindings::integrity::check_unsigned(&request.integrity, &request.url)
            {
                return Some(Err(e));
            }
            rustomium_bindings::netstream::send_whole(
                &sink,
                NetResponse {
                    status: 200,
                    status_text: "OK".into(),
                    url: request.url,
                    headers: vec![("content-type".into(), content_type)],
                    kind: "basic".into(),
                    body,
                    ..NetResponse::default()
                },
            );
            return Some(Ok(Box::new(rustomium_bindings::netstream::Finished)));
        }
        let Ok(client) = Url::parse(client_url) else {
            return Some(Err("invalid client URL".to_owned()));
        };
        Some(crate::netstream::start(
            &self.net, &client, &request, options, sink, false,
        ))
    }

    fn storage(&self) -> Option<Rc<dyn StorageBackend>> {
        // Called on the worker thread: its events wake that worker.
        let router = self.storage.as_ref()?;
        let waker = worker_storage_waker();
        let backend: Rc<dyn StorageBackend> = Rc::new(router.consumer(waker));
        Some(backend)
    }
}

/// The storage waker for the calling worker thread: wakes its event loop by
/// notifying its inbox (set by the bindings when the worker starts).
fn worker_storage_waker() -> ConsumerWaker {
    rustomium_bindings::workers::current_thread_waker().unwrap_or_else(|| Arc::new(|| {}))
}

// ------------------------------------------------------------ per renderer

/// The renderer's worker state (renderer main thread).
pub(crate) struct RendererWorkers {
    cluster: Arc<Cluster>,
    environment: Arc<RendererWorkerEnvironment>,
    router: Option<Arc<StorageRouter>>,
    events: Mutex<mpsc::Sender<Event>>,
    interception: Arc<Interception>,
}

thread_local! {
    static WORKERS: RefCell<Option<Rc<RendererWorkers>>> = const { RefCell::new(None) };
}

/// Sets up workers for this renderer (call once on the renderer thread,
/// after the storage waker was installed: the router replaces it).
pub(crate) fn init(net: NetClient, storage: Option<StorageClient>, events: mpsc::Sender<Event>) {
    let router = storage.clone().map(storage_router);
    let cluster = Arc::new(Cluster::with_max_workers(MAX_WORKERS));
    // Media jobs of the page and its workers go through the renderer
    // thread (its media link).
    let jobs = Arc::new(crate::renderer::JobBroker::new(events.clone()));
    crate::renderer::install_job_broker(jobs.clone());
    let environment = Arc::new(RendererWorkerEnvironment {
        net,
        storage: router.clone(),
        jobs,
    });
    // Service workers run in this renderer, persist in the profile's site
    // storage and fetch with the renderer's connections.
    let registry = ServiceWorkers::of(&cluster);
    let env: Arc<dyn WorkerEnvironment> = environment.clone();
    registry.set_runtime(rustomium_script::workers::spawner(), env);
    if let Some(s) = storage {
        let store: Arc<dyn RegistrationStore> = Arc::new(StorageStore(s));
        registry.set_store(Some(store));
    }
    let workers = RendererWorkers {
        cluster,
        environment,
        router,
        events: Mutex::new(events),
        interception: Arc::new(Interception {
            registry,
            current: Mutex::new(None),
        }),
    };
    WORKERS.with(|w| *w.borrow_mut() = Some(Rc::new(workers)));
}

/// The page's loads moved from generation `old` to `new` (a Stop): its
/// later subresources still go through its controlling service worker.
pub(crate) fn loads_restamped(old: u64, new: u64) {
    let Some(workers) = WORKERS.with(|w| w.borrow().clone()) else {
        return;
    };
    if let Some(current) = lock(&workers.interception.current).as_mut()
        && current.0 == old
    {
        current.0 = new;
    }
}

/// `page`, set up before, is the renderer's page again: what it loads runs
/// under `generation`.
pub(crate) fn page_restored(page: &Page, generation: u64, url: &str) {
    if let Some(workers) = WORKERS.with(|w| w.borrow().clone()) {
        *lock(&workers.interception.current) =
            Some((generation, page.agent().inbox.id(), url.to_owned()));
    }
}

/// Connects a new page to the renderer's workers: its cluster, worker
/// environment, wake-ups and (routed) storage.
pub(crate) fn setup_page(page: &mut Page, generation: u64, url: &Url) {
    let Some(workers) = WORKERS.with(|w| w.borrow().clone()) else {
        return;
    };
    page.set_agent_cluster(workers.cluster.clone());
    // The page's subresources go through its controlling service worker.
    *lock(&workers.interception.current) = Some((generation, page.agent().inbox.id(), url.href()));
    let env: Arc<dyn WorkerEnvironment> = workers.environment.clone();
    page.set_worker_environment(Some(env));
    let events = Mutex::new(lock(&workers.events).clone());
    let wake: ConsumerWaker = Arc::new(move || {
        // A message (or storage event) for the page: run its event loop.
        let _ = lock(&events).send(Event::Storage);
    });
    page.set_agent_waker(Some(wake.clone()));
    if let Some(router) = &workers.router {
        let backend: Rc<dyn StorageBackend> = Rc::new(router.consumer(wake));
        rustomium_bindings::storage::set_backend(page.env(), Some(backend));
    }
}

// ------------------------------------------------------------ service workers

use rustomium_bindings::workers::service::{RegistrationStore, ServiceWorkers};
use rustomium_storage::service_workers::{SwOp, SwRecord};

/// Service worker registrations in the profile's site storage (through
/// the renderer's site-locked storage connection).
#[derive(Debug)]
struct StorageStore(StorageClient);

impl RegistrationStore for StorageStore {
    fn load(&self, origin: &str) -> Vec<SwRecord> {
        let reply = self.0.call(Call::ServiceWorkers {
            origin: origin.to_owned(),
            op: SwOp::List,
        });
        rustomium_storage::service_workers::records(&reply)
    }

    fn save(&self, origin: &str, record: SwRecord) {
        let _ = self.0.call(Call::ServiceWorkers {
            origin: origin.to_owned(),
            op: SwOp::Put(Box::new(record)),
        });
    }

    fn delete(&self, origin: &str, scope: &str) {
        let _ = self.0.call(Call::ServiceWorkers {
            origin: origin.to_owned(),
            op: SwOp::Delete {
                scope: scope.to_owned(),
            },
        });
    }

    fn touch(&self, origin: &str, scope: &str, when_ms: i64) {
        let _ = self.0.call(Call::ServiceWorkers {
            origin: origin.to_owned(),
            op: SwOp::Touch {
                scope: scope.to_owned(),
                last_update_check: when_ms,
            },
        });
    }
}

/// Which page the loader's requests belong to (for interception by its
/// controlling service worker).
#[derive(Debug)]
pub(crate) struct Interception {
    registry: Arc<ServiceWorkers>,
    /// (generation, page agent inbox id, document URL).
    current: Mutex<Option<(u64, u64, String)>>,
}

impl Interception {
    /// The controlling version and client id of the page of `generation`.
    fn controller(&self, generation: u64) -> Option<(u64, String)> {
        let (g, inbox, url) = lock(&self.current).clone()?;
        if g != generation {
            return None;
        }
        match self.registry.client_id_of_agent(inbox) {
            Some(client) => self
                .registry
                .controller_of_agent(inbox)
                .map(|v| (v, client)),
            // Not registered as a client yet (early subresources): the
            // registration of its URL decides.
            None => self
                .registry
                .controller_for_navigation(&url)
                .map(|v| (v, String::new())),
        }
    }
}

impl Interception {
    /// The controlling version and client id of the document at `client` in
    /// the current page: the page's, or a frame's.
    fn controller_of(&self, client: &str) -> Option<(u64, String)> {
        let (generation, inbox, page) = lock(&self.current).clone()?;
        if client == page {
            return self.controller(generation);
        }
        match self.registry.client_of_agent_url(inbox, client) {
            Some((id, controller)) => controller.map(|v| (v, id)),
            None => self
                .registry
                .controller_for_navigation(client)
                .map(|v| (v, String::new())),
        }
    }
}

/// The interception state for the loader's tasks (renderer thread).
pub(crate) fn interception() -> Option<Arc<Interception>> {
    WORKERS.with(|w| w.borrow().as_ref().map(|w| w.interception.clone()))
}

fn mode_name(mode: RequestMode) -> &'static str {
    match mode {
        RequestMode::Navigate => "navigate",
        RequestMode::SameOrigin => "same-origin",
        RequestMode::NoCors => "no-cors",
        RequestMode::Cors => "cors",
    }
}

fn credentials_name(c: CredentialsMode) -> &'static str {
    match c {
        CredentialsMode::Omit => "omit",
        CredentialsMode::Include => "include",
        CredentialsMode::SameOrigin => "same-origin",
    }
}

fn cache_name(c: rustomium_net::CacheMode) -> &'static str {
    use rustomium_net::CacheMode as C;
    match c {
        C::Default => "default",
        C::NoStore => "no-store",
        C::Reload => "reload",
        C::NoCache => "no-cache",
        C::ForceCache => "force-cache",
        C::OnlyIfCached => "only-if-cached",
    }
}

fn net_request(request: &FetchRequest) -> NetRequest {
    NetRequest {
        method: request.method.clone(),
        url: request.url.clone(),
        headers: request
            .headers
            .iter()
            .map(|(k, v)| (k.to_owned(), String::from_utf8_lossy(v).into_owned()))
            .collect(),
        body: request.body.clone(),
        mode: mode_name(request.mode).to_owned(),
        credentials: credentials_name(request.credentials).to_owned(),
        cache: cache_name(request.cache).to_owned(),
        ..NetRequest::default()
    }
}

fn head_of(r: &NetResponse) -> rustomium_net::protocol::ResponseHead {
    let mut headers = rustomium_net::Headers::new();
    for (k, v) in &r.headers {
        headers.append(k, v.as_bytes());
    }
    rustomium_net::protocol::ResponseHead {
        url_list: vec![r.url.clone()],
        status: r.status,
        status_text: r.status_text.clone(),
        headers,
        http_version: String::new(),
        response_type: match r.kind.as_str() {
            "cors" => rustomium_net::ResponseType::Cors,
            "opaque" => rustomium_net::ResponseType::Opaque,
            _ => rustomium_net::ResponseType::Basic,
        },
        timing: Box::default(),
    }
}

/// The policies a response sets for the document or worker made from it.
pub(crate) fn policies_of(
    response: &rustomium_net::Response,
) -> rustomium_bindings::policies::Policies {
    rustomium_bindings::policies::Policies::from_headers(&response.url, &|name| {
        response.headers.get_combined(name)
    })
}

/// Checks the origin (Content Security Policy), the digest and the
/// signatures of a response a service worker gave (the network service
/// checks its own).
pub(crate) fn verify_worker_response(
    request: &FetchRequest,
    r: &NetResponse,
) -> Result<(), String> {
    use rustomium_integrity::signature;
    if rustomium_bindings::csp::answer_refused(request.csp.as_deref(), &request.url, r) {
        return Err("the response violates the Content Security Policy".into());
    }
    let header = |name: &str| {
        let values: Vec<&str> = r
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect();
        (!values.is_empty()).then(|| values.join(", "))
    };
    if request.signed_by.is_empty() && !signature::asks_for_checks(&header) {
        return Ok(());
    }
    // (A response a script constructed has no URL of its own.)
    let url = if r.url.is_empty() {
        &request.url
    } else {
        &r.url
    };
    let url = Url::parse(url).map_err(|_| format!("invalid URL {url}"))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let exchange = signature::Exchange {
        method: &request.method,
        url: &url,
        status: r.status,
        header: &header,
        body: &r.body,
        now,
    };
    signature::check_signed_by(&exchange, &request.signed_by)
}

fn response_of(r: NetResponse) -> rustomium_net::Response {
    let head = head_of(&r);
    rustomium_net::Response {
        status: head.status,
        status_text: head.status_text,
        url: r.url.clone(),
        url_list: head.url_list,
        headers: head.headers,
        http_version: head.http_version,
        response_type: head.response_type,
        body: r.body,
        timing: r.timing,
    }
}

/// Fetches a subresource of the page of `generation`: through its
/// controlling service worker when it has one (falling back to the network
/// when the worker does not respond), else from the network.
pub(crate) async fn fetch(
    net: &NetClient,
    interception: Option<&Interception>,
    generation: u64,
    request: FetchRequest,
) -> Result<rustomium_net::Response, rustomium_net::NetError> {
    let http = request.url.starts_with("http://") || request.url.starts_with("https://");
    if let Some(i) = interception.filter(|_| http)
        && let Some((version, client)) = i.controller(generation)
    {
        let (tx, rx) = tokio::sync::oneshot::channel();
        i.registry.dispatch_fetch(
            version,
            net_request(&request),
            client,
            false,
            Box::new(move |r| {
                let _ = tx.send(r);
            }),
        );
        if let Ok(Some(answer)) = rx.await {
            return match use_answer(request, answer) {
                Answer::Final(result) => result,
                Answer::Opaque(again) => net.fetch_async(*again).await.map(opaque),
            };
        }
    }
    net.fetch_async(request).await
}

/// How long a script of a frame waits for the frame's service worker.
const SYNC_WORKER_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// [`fetch`], waiting, for a document at `client` (frames load their
/// scripts synchronously).
pub(crate) fn fetch_sync(
    net: &NetClient,
    client: &str,
    request: FetchRequest,
) -> Result<rustomium_net::Response, rustomium_net::NetError> {
    let http = request.url.starts_with("http://") || request.url.starts_with("https://");
    if let Some(i) = interception().filter(|_| http)
        && let Some((version, id)) = i.controller_of(client)
    {
        let (tx, rx) = mpsc::channel();
        let answer = Box::new(move |r| {
            let _ = tx.send(r);
        });
        i.registry
            .dispatch_fetch(version, net_request(&request), id, false, answer);
        // (A worker that waits for the page, which waits here, is given up.)
        if let Ok(Some(answer)) = rx.recv_timeout(SYNC_WORKER_WAIT) {
            return match use_answer(request, answer) {
                Answer::Final(result) => result,
                Answer::Opaque(again) => net.fetch(*again).map(opaque),
            };
        }
    }
    net.fetch(request)
}

/// What to do with a service worker's answer to a subresource request.
enum Answer {
    /// This is the response.
    Final(Result<rustomium_net::Response, rustomium_net::NetError>),
    /// The answer is opaque. The network service keeps such a body from the
    /// worker, which cannot pass it on: the page requests it, for what it
    /// needs it for.
    Opaque(Box<FetchRequest>),
}

fn use_answer(mut request: FetchRequest, answer: Result<NetResponse, String>) -> Answer {
    use rustomium_net::NetError;
    let r = match answer {
        Ok(r) => r,
        Err(e) => return Answer::Final(Err(NetError::Http(e))),
    };
    if r.kind == "opaque" {
        if request.mode != RequestMode::NoCors {
            let error = "the service worker answered with an opaque response";
            return Answer::Final(Err(NetError::Blocked(error.into())));
        }
        // (A `fetch()` gets nothing of it anyway.)
        if !r.source.is_empty() && request.destination != Destination::Other {
            if rustomium_bindings::csp::answer_refused(request.csp.as_deref(), &request.url, &r) {
                let error = "the response violates the Content Security Policy";
                return Answer::Final(Err(NetError::Blocked(error.into())));
            }
            request.url = r.source;
            return Answer::Opaque(Box::new(request));
        }
    }
    Answer::Final(match verify_worker_response(&request, &r) {
        Ok(()) => Ok(response_of(r)),
        Err(e) => Err(NetError::Blocked(e)),
    })
}

/// A response the page may use, but not look into (wherever it was
/// redirected to).
fn opaque(mut response: rustomium_net::Response) -> rustomium_net::Response {
    response.response_type = rustomium_net::ResponseType::Opaque;
    response
}

/// Hands a request of the current page to its controlling service worker,
/// if it has one: `answer` gets the worker's response, or `None` when the
/// worker did not respond (the caller then fetches from the network).
/// Returns `false` (and drops `answer`) when the page is not controlled.
pub(crate) fn dispatch_to_controller(
    request: &FetchRequest,
    answer: rustomium_bindings::workers::service::FetchCallback,
) -> bool {
    let http = request.url.starts_with("http://") || request.url.starts_with("https://");
    let Some(i) = interception().filter(|_| http) else {
        return false;
    };
    let Some(generation) = lock(&i.current).as_ref().map(|c| c.0) else {
        return false;
    };
    let Some((version, client)) = i.controller(generation) else {
        return false;
    };
    i.registry
        .dispatch_fetch(version, net_request(request), client, false, answer);
    true
}

fn send_response(
    events: &mpsc::Sender<Event>,
    generation: u64,
    head: rustomium_net::protocol::ResponseHead,
    body: Vec<u8>,
) {
    let send = |event| {
        let _ = events.send(Event::Doc { generation, event });
    };
    let timing = head.timing.clone();
    send(crate::loader::DocEvent::Head(Box::new(head)));
    send(crate::loader::DocEvent::Body(body));
    send(crate::loader::DocEvent::Timing(timing));
    send(crate::loader::DocEvent::Done);
}

/// A navigation request to a potentially trustworthy URL that a service
/// worker may intercept.
fn interceptable_navigation(request: &FetchRequest) -> bool {
    let secure = request.url.starts_with("https://")
        || request.url.starts_with("http://localhost")
        || request.url.starts_with("http://127.0.0.1");
    secure && request.method == "GET"
}

/// A navigation preload request running alongside a fetch event: its
/// response goes to the event's `preloadResponse`, and serves the
/// navigation if the worker does not respond.
#[derive(Default)]
struct PreloadState {
    /// The fetch event, once dispatched.
    token: Option<u64>,
    /// The network's answer, once it arrived.
    result: Option<Result<rustomium_net::Response, rustomium_net::NetError>>,
    /// The response was handed to the worker.
    delivered: bool,
}

type Preload = Arc<(Mutex<PreloadState>, std::sync::Condvar)>;

fn preload_response(r: &rustomium_net::Response) -> NetResponse {
    NetResponse {
        status: r.status,
        status_text: r.status_text.clone(),
        url: r.url.clone(),
        redirected: r.url_list.len() > 1,
        kind: "basic".into(),
        headers: r
            .headers
            .iter()
            .map(|(k, v)| {
                (
                    k.to_ascii_lowercase(),
                    String::from_utf8_lossy(v).into_owned(),
                )
            })
            .filter(|(k, _)| k != "set-cookie" && k != "set-cookie2")
            .collect(),
        body: r.body.clone(),
        source: String::new(),
        timing: None,
    }
}

/// Hands the preload response to the worker once both the response and the
/// fetch event exist.
fn deliver_preload_if_ready(registry: &ServiceWorkers, st: &mut PreloadState) {
    if st.delivered {
        return;
    }
    let (Some(token), Some(result)) = (st.token, st.result.as_ref()) else {
        return;
    };
    st.delivered = true;
    registry.deliver_preload(token, result.as_ref().ok().map(preload_response));
}

/// Starts the navigation preload request of `request` (with the
/// `Service-Worker-Navigation-Preload` header) on a helper thread.
fn start_preload(
    net: NetClient,
    registry: Arc<ServiceWorkers>,
    request: &FetchRequest,
    value: &str,
) -> Preload {
    let preload: Preload = Arc::default();
    let request = request
        .clone()
        .with_header("service-worker-navigation-preload", value);
    let shared = preload.clone();
    let _ = std::thread::Builder::new()
        .name("rustomium-sw-preload".into())
        .spawn(move || {
            let result = net.fetch(request);
            let (state, ready) = &*shared;
            let mut st = lock(state);
            st.result = Some(result);
            deliver_preload_if_ready(&registry, &mut st);
            ready.notify_all();
        });
    preload
}

/// Waits for the preload's response (the worker did not respond).
fn take_preload(preload: &Preload) -> Result<rustomium_net::Response, rustomium_net::NetError> {
    let (state, ready) = &**preload;
    let mut st = lock(state);
    loop {
        if let Some(r) = st.result.take() {
            return r;
        }
        st = ready.wait(st).unwrap_or_else(PoisonError::into_inner);
    }
}

/// Dispatches a navigation `request` to the service worker `version`
/// (with navigation preload when the registration enables it); `answer`
/// gets the worker's response, or — when the worker does not respond, is
/// stuck or cannot run — the network's (the preload response if there was
/// one). `answer` is called on another thread.
fn navigate_through(
    registry: &Arc<ServiceWorkers>,
    net: &NetClient,
    version: u64,
    request: &FetchRequest,
    answer: Box<dyn FnOnce(Result<rustomium_net::Response, rustomium_net::NetError>) + Send>,
) {
    let preload = registry
        .navigation_preload(version)
        .map(|value| start_preload(net.clone(), registry.clone(), request, &value));
    let mut req = net_request(request);
    req.mode = "navigate".into();
    let fallback = request.clone();
    let net = net.clone();
    let waiting = preload.clone();
    let token = registry.dispatch_fetch_with_preload(
        version,
        req,
        String::new(),
        true,
        preload.is_some(),
        Box::new(move |result| match result {
            Some(Ok(r)) => answer(Ok(response_of(r))),
            Some(Err(e)) => answer(Err(rustomium_net::NetError::Http(e))),
            None => {
                // Not handled: the network (off this thread).
                let _ = std::thread::Builder::new()
                    .name("rustomium-sw-fallback".into())
                    .spawn(move || match waiting {
                        Some(p) => answer(take_preload(&p)),
                        None => answer(net.fetch(fallback)),
                    });
            }
        }),
    );
    if let (Some(token), Some(p)) = (token, preload) {
        let mut st = lock(&p.0);
        st.token = Some(token);
        deliver_preload_if_ready(registry, &mut st);
    }
}

/// Routes a navigation to the service worker controlling its URL, if any:
/// the response arrives as document events (`Event::Doc`), falling back to
/// the network when the worker does not respond. Returns `false` when the
/// navigation is not intercepted (the caller fetches it).
pub(crate) fn intercept_navigation(generation: u64, request: &FetchRequest) -> bool {
    let Some(workers) = WORKERS.with(|w| w.borrow().clone()) else {
        return false;
    };
    let registry = workers.interception.registry.clone();
    if !interceptable_navigation(request) {
        return false;
    }
    let Some(version) = registry.controller_for_navigation(&request.url) else {
        return false;
    };
    let events = lock(&workers.events).clone();
    let net = workers.environment.net.clone();
    let (url, started) = (request.url.clone(), rustomium_base::load_timing::unix_us());
    navigate_through(
        &registry,
        &net,
        version,
        request,
        Box::new(move |mut result| {
            let timing = crate::loader::timing_of(&url, started, &mut result);
            match result {
                Ok(r) => {
                    let head = rustomium_net::protocol::ResponseHead {
                        url_list: r.url_list.clone(),
                        status: r.status,
                        status_text: r.status_text.clone(),
                        headers: r.headers.clone(),
                        http_version: r.http_version.clone(),
                        response_type: r.response_type,
                        timing,
                    };
                    send_response(&events, generation, head, r.body);
                }
                Err(e) => {
                    let _ = events.send(Event::Doc {
                        generation,
                        event: crate::loader::DocEvent::Failed(e),
                    });
                }
            }
        }),
    );
    // Update checks happen on navigation (at most every 24 hours).
    registry.soft_update(&request.url);
    true
}

/// Fetches the document of an `iframe` navigation: through the service
/// worker controlling its URL, if any (falling back to the network), else
/// from the network, there without the body if the head is not `wanted`.
pub(crate) async fn fetch_navigation(
    net: &NetClient,
    interception: Option<&Interception>,
    request: FetchRequest,
    wanted: impl FnOnce(&rustomium_net::ResponseHead) -> bool,
) -> Result<rustomium_net::Response, rustomium_net::NetError> {
    if let Some(i) = interception.filter(|_| interceptable_navigation(&request))
        && let Some(version) = i.registry.controller_for_navigation(&request.url)
    {
        let (tx, rx) = tokio::sync::oneshot::channel();
        navigate_through(
            &i.registry,
            net,
            version,
            &request,
            Box::new(move |r| {
                let _ = tx.send(r);
            }),
        );
        i.registry.soft_update(&request.url);
        if let Ok(r) = rx.await {
            return r;
        }
    }
    net.start(request).response_if(wanted).await
}

/// The renderer is exiting: stops its service workers (dedicated and shared
/// workers end with their pages).
pub(crate) fn shutdown() {
    if let Some(w) = WORKERS.with(|w| w.borrow_mut().take()) {
        w.interception.registry.terminate_all();
    }
}

// ------------------------------------------------------------ the broker

use crate::protocol::{BrokerEvent, BrokerRequest, FromRenderer};
use rustomium_bindings::workers::remote::{HostRuntime, Relay, RelayIn, RelayOut};

/// Sends the cluster's cross-process messages to the browser's broker
/// (from any thread: pages and workers post them).
struct BrokerRelay {
    out: Mutex<rustomium_ipc::Sender<FromRenderer>>,
    waker: Option<crate::Waker>,
}

impl std::fmt::Debug for BrokerRelay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrokerRelay").finish_non_exhaustive()
    }
}

impl Relay for BrokerRelay {
    fn send(&self, message: RelayOut) {
        let request = match message {
            RelayOut::Subscribe { origin, name } => BrokerRequest::Subscribe { origin, name },
            RelayOut::Unsubscribe { origin, name } => BrokerRequest::Unsubscribe { origin, name },
            RelayOut::Broadcast {
                origin,
                name,
                payload,
            } => BrokerRequest::Broadcast {
                origin,
                name,
                payload,
            },
            RelayOut::SharedConnect {
                origin,
                url,
                name,
                module,
                credentials,
                link,
            } => BrokerRequest::SharedConnect {
                origin,
                url,
                name,
                module,
                credentials,
                link,
            },
            RelayOut::SharedHosted { origin, url, name } => {
                BrokerRequest::SharedHosted { origin, url, name }
            }
            RelayOut::SharedGone { origin, url, name } => {
                BrokerRequest::SharedGone { origin, url, name }
            }
            RelayOut::LinkPost {
                link,
                payload,
                links,
            } => BrokerRequest::LinkPost {
                link,
                payload,
                links,
            },
            RelayOut::LinkClose { link } => BrokerRequest::LinkClose { link },
        };
        let sent = lock(&self.out).send(FromRenderer::Broker(request)).is_ok();
        if sent && let Some(w) = &self.waker {
            w();
        }
    }
}

thread_local! {
    /// The channel to the browser, for the broker relay (set at start-up).
    static BROKER_OUT: RefCell<Option<(rustomium_ipc::Sender<FromRenderer>, Option<crate::Waker>)>> =
        const { RefCell::new(None) };
}

/// Gives the worker layer the channel to the browser (renderer thread, at
/// start-up); the relay is installed when the browser announces its broker
/// ([`BrokerEvent::Connect`]).
pub(crate) fn set_broker_sender(
    out: rustomium_ipc::Sender<FromRenderer>,
    waker: Option<crate::Waker>,
) {
    BROKER_OUT.with(|b| *b.borrow_mut() = Some((out, waker)));
}

/// A message from the browser's broker (renderer thread).
pub(crate) fn broker_event(event: BrokerEvent) {
    let Some(workers) = WORKERS.with(|w| w.borrow().clone()) else {
        return;
    };
    let cluster = workers.cluster.clone();
    let message = match event {
        BrokerEvent::Connect { site } => {
            let Some((out, waker)) = BROKER_OUT.with(|b| b.borrow().clone()) else {
                return;
            };
            let relay: Arc<dyn Relay> = Arc::new(BrokerRelay {
                out: Mutex::new(out),
                waker,
            });
            let environment: Arc<dyn WorkerEnvironment> = workers.environment.clone();
            cluster.set_relay(
                Some((relay, site)),
                Some(HostRuntime {
                    spawner: rustomium_script::workers::spawner(),
                    environment,
                }),
            );
            return;
        }
        BrokerEvent::Broadcast {
            origin,
            name,
            payload,
        } => RelayIn::Broadcast {
            origin,
            name,
            payload,
        },
        BrokerEvent::SharedConnect {
            origin,
            url,
            name,
            module,
            credentials,
            link,
        } => RelayIn::SharedConnect {
            origin,
            url,
            name,
            module,
            credentials,
            link,
        },
        BrokerEvent::SharedConnected { link } => RelayIn::SharedConnected { link },
        BrokerEvent::SharedHost { link } => RelayIn::SharedHost { link },
        BrokerEvent::LinkPost {
            link,
            payload,
            links,
        } => RelayIn::LinkPost {
            link,
            payload,
            links,
        },
        BrokerEvent::LinkClose { link } => RelayIn::LinkClose { link },
    };
    cluster.relay_in(message);
}
