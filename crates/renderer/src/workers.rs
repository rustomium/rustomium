//! Workers in the renderer (requirement API-006).
//!
//! The renderer gives the pages it hosts:
//!
//! - **one agent cluster** ([`Cluster`]): every page and worker of this
//!   renderer can exchange message ports and reach each other's broadcast
//!   channels and shared workers (same origin only — the cluster keys
//!   channels and shared workers by origin). Other renderers (other tabs)
//!   are separate processes; broadcasts do not cross them yet.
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
use rustomium_net::{CredentialsMode, Destination, FetchRequest, NetClient, RequestMode};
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
    fn fetch_script(&self, request: &ScriptRequest) -> Result<ScriptResponse, String> {
        if let Some((content_type, body)) =
            rustomium_bindings::workers::decode_data_url(&request.url)
        {
            return Ok(ScriptResponse {
                url: request.url.clone(),
                content_type,
                body: String::from_utf8_lossy(&body).into_owned(),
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
                let mut r = FetchRequest::get(url.href()).with_destination(Destination::Script);
                r.origin = Some(request.origin.clone());
                // Worker main scripts are same-origin requests; module
                // imports use CORS; importScripts() is no-cors.
                r.mode = match request.destination {
                    ScriptDestination::Script if !request.module => RequestMode::NoCors,
                    ScriptDestination::Script => RequestMode::Cors,
                    _ => RequestMode::SameOrigin,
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
        let response = self.net.fetch(fetch).map_err(|e| e.to_string())?;
        if !response.ok() {
            return Err(format!("HTTP {}", response.status));
        }
        let content_type = essence(response.headers.get("content-type").as_deref());
        Ok(ScriptResponse {
            url: if response.url.is_empty() {
                url.href()
            } else {
                response.url.clone()
            },
            content_type,
            body: response.text(),
        })
    }

    fn net(&self, client_url: &str, request: NetRequest) -> Result<NetResponse, String> {
        if let Some((content_type, body)) =
            rustomium_bindings::workers::decode_data_url(&request.url)
        {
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
        let response = self
            .net
            .fetch(prepared.request.clone())
            .map_err(|e| e.to_string())?;
        crate::netapi::finish(&prepared, response)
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
    let environment = Arc::new(RendererWorkerEnvironment {
        net,
        storage: router.clone(),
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
    }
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
        match rx.await {
            Ok(Some(Ok(r))) => return Ok(response_of(r)),
            Ok(Some(Err(e))) => return Err(rustomium_net::NetError::Http(e)),
            _ => {}
        }
    }
    net.fetch_async(request).await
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
    send(crate::loader::DocEvent::Head(Box::new(head)));
    send(crate::loader::DocEvent::Body(body));
    send(crate::loader::DocEvent::Done);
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
    let secure = request.url.starts_with("https://")
        || request.url.starts_with("http://localhost")
        || request.url.starts_with("http://127.0.0.1");
    if !secure || request.method != "GET" {
        return false;
    }
    let Some(version) = registry.controller_for_navigation(&request.url) else {
        return false;
    };
    let events = lock(&workers.events).clone();
    let net = workers.environment.net.clone();
    let fallback = request.clone();
    let mut req = net_request(request);
    req.mode = "navigate".into();
    registry.dispatch_fetch(
        version,
        req,
        String::new(),
        true,
        Box::new(move |answer| match answer {
            Some(Ok(r)) => {
                let head = head_of(&r);
                send_response(&events, generation, head, r.body);
            }
            Some(Err(e)) => {
                let _ = events.send(Event::Doc {
                    generation,
                    event: crate::loader::DocEvent::Failed(rustomium_net::NetError::Http(e)),
                });
            }
            None => {
                // Not handled: the network (blocking, off this thread).
                let _ = std::thread::Builder::new()
                    .name("rustomium-sw-fallback".into())
                    .spawn(move || match net.fetch(fallback) {
                        Ok(r) => {
                            let head = rustomium_net::protocol::ResponseHead {
                                url_list: r.url_list.clone(),
                                status: r.status,
                                status_text: r.status_text.clone(),
                                headers: r.headers.clone(),
                                http_version: r.http_version.clone(),
                                response_type: r.response_type,
                            };
                            send_response(&events, generation, head, r.body);
                        }
                        Err(e) => {
                            let _ = events.send(Event::Doc {
                                generation,
                                event: crate::loader::DocEvent::Failed(e),
                            });
                        }
                    });
            }
        }),
    );
    // Update checks happen on navigation (at most every 24 hours).
    registry.soft_update(&request.url);
    true
}

/// The renderer is exiting: stops its service workers (dedicated and shared
/// workers end with their pages).
pub(crate) fn shutdown() {
    if let Some(w) = WORKERS.with(|w| w.borrow_mut().take()) {
        w.interception.registry.terminate_all();
    }
}
