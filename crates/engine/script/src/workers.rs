//! Worker threads (HTML §10 "Web workers", requirement API-006).
//!
//! Every worker — dedicated, shared or service — runs on its own OS thread
//! with its own `oxide-js` runtime. A runtime is `!Send`, so the thread
//! creates it: the worker is a [`Page`] whose realm has the slim worker
//! binding set (`rustomium_bindings::install_worker`: no DOM, CSSOM or
//! layout interfaces; IndexedDB, the Cache API and `Blob` load on first
//! use) and is turned into a worker global scope right away
//! (`rustomium_bindings::workers::become_worker_scope`: window-only APIs
//! are removed, `WorkerGlobalScope` members added). The
//! page machinery gives the worker its event loop: tasks, timers,
//! microtasks, `fetch()`/XHR, IndexedDB and the Cache API, the step and
//! heap budgets, and garbage collection independent of every other
//! runtime.
//!
//! The thread:
//!
//! 1. fetches the script through the embedder's
//!    [`WorkerEnvironment`]
//!    (the renderer's network path with the worker's origin and CORS; a
//!    failure fires `error` at the `Worker` object);
//! 2. runs it as a classic script or a module (imports are fetched the
//!    same way);
//! 3. runs its event loop on a real clock: messages from the inbox become
//!    tasks (`rustomium_bindings::workers::pump`), timers fire when due,
//!    network results come back from helper threads, and between tasks the
//!    thread sleeps on the inbox;
//! 4. stops when terminated (`worker.terminate()`, page unload: the
//!    runtime's interrupt flag stops running script promptly), after
//!    `close()`, when its budgets are exhausted, or — service workers —
//!    after a period without events.
//!
//! Console output is forwarded to the creating page's console with a
//! `[Worker <name or URL>]` label.

use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use oxide_js::vm::{Throw, Value, Vm};
use rustomium_bindings::csp;
use rustomium_bindings::dom::events;
use rustomium_bindings::workers::{
    self as w, AgentKind, Cluster, ScriptDestination, ScriptRequest, ScriptResponse, Spawner,
    WorkerEnvironment, WorkerInfo, WorkerStart,
};
use rustomium_bindings::{NetRequest, NetResponse, ViewHost};

use crate::{FetchId, FetchResponse, Host, Page, PageOptions};

/// Native stack of a worker thread (the JS stack budget is 4 MiB).
const WORKER_STACK: usize = 16 * 1024 * 1024;

/// JS heap limit of a worker (live cells), like a page's.
pub const WORKER_HEAP_LIMIT: usize = 64 * 1024 * 1024;

/// A service worker without events for this long is stopped (it starts
/// again on demand).
pub const SERVICE_WORKER_IDLE: Duration = Duration::from_secs(30);

/// Real time a page on virtual time ([`Page::run_virtual`]) may spend in
/// total waiting for its workers.
pub const VIRTUAL_TIME_AGENT_WAIT: Duration = Duration::from_secs(30);

/// The spawner installed in every page: starts a worker thread.
pub fn spawner() -> Spawner {
    Arc::new(|start: WorkerStart| {
        let name = match start.kind {
            AgentKind::Shared => "rustomium-shared-worker",
            AgentKind::Service => "rustomium-service-worker",
            AgentKind::AudioWorklet => "rustomium-audioworklet",
            _ => "rustomium-worker",
        };
        start.cluster.add_busy();
        let cluster = start.cluster.clone();
        std::thread::Builder::new()
            .name(name.into())
            .stack_size(WORKER_STACK)
            .spawn(move || run_worker(start))
            .map(drop)
            .map_err(|e| {
                cluster.remove_busy();
                e.to_string()
            })
    })
}

/// Network results waiting for the worker loop.
type NetResults = Arc<Mutex<Vec<(u64, Result<NetResponse, String>)>>>;

/// `fetch()` / XHR of a worker: blocking requests on helper threads whose
/// results the worker loop delivers.
#[derive(Debug)]
struct WorkerView {
    environment: Arc<dyn WorkerEnvironment>,
    /// The request client's URL (the request policy: mixed content,
    /// referrer): the worker's, or its creator's for a `data:` worker.
    url: String,
    /// The worker's origin (ASCII serialization): requests carry it, as
    /// the client URL alone does not give it for a `data:` worker.
    origin: String,
    results: NetResults,
    inflight: Arc<AtomicUsize>,
    inbox: Arc<w::Inbox>,
}

impl ViewHost for WorkerView {
    fn webgl_transport(&self) -> Option<std::rc::Rc<dyn rustomium_webgl::context::Transport>> {
        self.environment.webgl_transport()
    }

    fn media_jobs(&self) -> Option<std::sync::Arc<dyn rustomium_bindings::mediajobs::MediaJobs>> {
        self.environment.media_jobs()
    }

    fn net_request(&self, id: u64, mut request: NetRequest) -> bool {
        if request.origin.is_empty() {
            request.origin.clone_from(&self.origin);
        }
        let environment = self.environment.clone();
        let url = self.url.clone();
        let results = self.results.clone();
        let inflight = self.inflight.clone();
        let inbox = self.inbox.clone();
        inflight.fetch_add(1, Ordering::AcqRel);
        let spawned = std::thread::Builder::new()
            .name("rustomium-worker-net".into())
            .spawn(move || {
                let r = environment.net(&url, request);
                results
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((id, r));
                inflight.fetch_sub(1, Ordering::AcqRel);
                inbox.notify();
            });
        if spawned.is_err() {
            self.inflight.fetch_sub(1, Ordering::AcqRel);
            return false;
        }
        true
    }

    fn net_request_sync(&self, mut request: NetRequest) -> Result<NetResponse, String> {
        if request.origin.is_empty() {
            request.origin.clone_from(&self.origin);
        }
        self.environment.net(&self.url, request)
    }

    fn websocket_connect(
        &self,
        request: rustomium_bindings::websocket::SocketRequest,
        sink: rustomium_bindings::websocket::SocketSink,
    ) -> Result<Box<dyn rustomium_bindings::websocket::SocketHandle>, String> {
        self.environment.websocket_connect(request, sink)
    }

    fn net_stream(
        &self,
        mut request: NetRequest,
        options: rustomium_bindings::netstream::StreamOptions,
        sink: rustomium_bindings::netstream::StreamSink,
    ) -> Option<Result<Box<dyn rustomium_bindings::netstream::StreamHandle>, String>> {
        use rustomium_bindings::netstream::{Finished, StreamEvent, send_whole};
        if request.origin.is_empty() {
            request.origin.clone_from(&self.origin);
        }
        if let Some(r) =
            self.environment
                .net_stream(&self.url, request.clone(), options, sink.clone())
        {
            return Some(r);
        }
        // The embedder does not stream: the whole response, from a helper
        // thread (the events wake the worker through its inbox). The worker
        // waits for it as for `net_request` (it is not idle meanwhile).
        let environment = self.environment.clone();
        let url = self.url.clone();
        let inflight = self.inflight.clone();
        inflight.fetch_add(1, Ordering::AcqRel);
        let spawned = std::thread::Builder::new()
            .name("rustomium-worker-net".into())
            .spawn(move || {
                match environment.net(&url, request) {
                    Ok(r) => send_whole(&sink, r),
                    Err(e) => sink(StreamEvent::fatal(e)),
                }
                inflight.fetch_sub(1, Ordering::AcqRel);
            });
        if spawned.is_err() {
            self.inflight.fetch_sub(1, Ordering::AcqRel);
        }
        Some(
            spawned
                .map(|_| Box::new(Finished) as Box<dyn rustomium_bindings::netstream::StreamHandle>)
                .map_err(|e| e.to_string()),
        )
    }

    fn register_font(
        &self,
        family: &str,
        data: &[u8],
        _descriptors: &rustomium_bindings::fonts::FontDescriptors,
    ) -> Result<(), String> {
        // Workers have no layout: the face serves canvas text
        // (`OffscreenCanvas`) in this worker.
        rustomium_bindings::canvas::register_worker_font(family, data)
    }
}

/// Module imports of a module worker (fetched synchronously).
#[derive(Debug)]
struct WorkerScripts {
    environment: Arc<dyn WorkerEnvironment>,
    client_url: String,
    origin: String,
    credentials: String,
}

impl WorkerScripts {
    fn get(
        &self,
        url: &str,
        destination: ScriptDestination,
        module: bool,
        guard: Option<&rustomium_bindings::csp::Guard>,
        origin: &str,
    ) -> Option<String> {
        let r = self
            .environment
            .fetch_script(&ScriptRequest {
                url: url.to_owned(),
                client_url: self.client_url.clone(),
                origin: if origin.is_empty() {
                    self.origin.clone()
                } else {
                    origin.to_owned()
                },
                module,
                credentials: self.credentials.clone(),
                destination,
                csp: guard.map(|g| Box::new(g.clone())),
            })
            .ok()?;
        let expected = match destination {
            ScriptDestination::Json => is_json_mime(&r.content_type),
            ScriptDestination::Text => true,
            _ => r.content_type.is_empty() || w::is_javascript_mime(&r.content_type),
        };
        if module && !expected {
            return None;
        }
        Some(r.body)
    }
}

impl Host for WorkerScripts {
    fn fetch(&mut self, url: &str, _id: FetchId) -> FetchResponse {
        match self.get(url, ScriptDestination::Script, false, None, "") {
            Some(s) => FetchResponse::Ready(s),
            None => FetchResponse::Failed,
        }
    }

    fn fetch_sync(&mut self, url: &str) -> Option<String> {
        self.get(url, ScriptDestination::Script, true, None, "")
    }

    fn fetch_script_sync(
        &mut self,
        url: &str,
        options: crate::ScriptOptions<'_>,
    ) -> Option<String> {
        let destination = match options.kind {
            crate::ModuleType::Json => ScriptDestination::Json,
            crate::ModuleType::Text => ScriptDestination::Text,
            crate::ModuleType::Script => ScriptDestination::Script,
        };
        self.get(url, destination, true, options.csp, options.origin)
            .filter(|s| rustomium_bindings::integrity::matches(options.integrity, s.as_bytes()))
    }
}

/// Whether `mime` (without parameters) is a JSON MIME type.
/// <https://mimesniff.spec.whatwg.org/#json-mime-type>
pub fn is_json_mime(mime: &str) -> bool {
    let mime = mime.split(';').next().unwrap_or("").trim();
    let mime = mime.to_ascii_lowercase();
    matches!(mime.as_str(), "application/json" | "text/json")
        || (mime.contains('/') && mime.ends_with("+json"))
}

/// Whether `import()` is refused in agents of this kind (service workers
/// and worklets).
fn forbids_import(kind: AgentKind) -> bool {
    matches!(kind, AgentKind::Service | AgentKind::AudioWorklet)
}

/// The label of a worker's console messages.
fn label(start: &WorkerStart) -> String {
    let what = match start.kind {
        AgentKind::Shared => "SharedWorker",
        AgentKind::Service => "ServiceWorker",
        _ => "Worker",
    };
    let who = if start.name.is_empty() {
        if start.url.starts_with("data:") {
            "data: URL".to_owned()
        } else {
            start.url.clone()
        }
    } else {
        start.name.clone()
    };
    format!("[{what} {who}]")
}

/// Marks the worker busy or idle in its cluster (embedders on virtual time
/// wait for busy workers).
struct Busy<'a> {
    cluster: &'a Cluster,
    busy: bool,
}

impl Busy<'_> {
    fn set(&mut self, busy: bool) {
        if busy != self.busy {
            if busy {
                self.cluster.add_busy();
            } else {
                self.cluster.remove_busy();
            }
            self.busy = busy;
        }
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.set(false);
    }
}

/// Fetches the worker's main script.
fn fetch_main_script(start: &WorkerStart) -> Result<ScriptResponse, String> {
    if let Some(s) = &start.script {
        return Ok(s.clone());
    }
    let destination = match start.kind {
        AgentKind::Shared => ScriptDestination::SharedWorker,
        AgentKind::Service => ScriptDestination::ServiceWorker,
        _ => ScriptDestination::Worker,
    };
    let r = start.environment.fetch_script(&ScriptRequest {
        url: start.url.clone(),
        client_url: start.client_url.clone(),
        origin: start.origin.clone(),
        module: start.module,
        credentials: start.credentials.clone(),
        destination,
        csp: start.guard.clone(),
    })?;
    // Module and service worker scripts need a JavaScript MIME type.
    let strict = start.module || start.kind == AgentKind::Service;
    if strict && !w::is_javascript_mime(&r.content_type) {
        return Err(format!(
            "the script has an unsupported MIME type ('{}')",
            r.content_type
        ));
    }
    Ok(r)
}

/// Runs a classic script in the worker's global scope, reporting
/// exceptions (halts propagate). Returns the parse error, if the script
/// did not parse (it did not run then).
fn run_classic(vm: &mut Vm, source: &str, url: &str) -> Result<Option<String>, Throw> {
    vm.script_path = url.to_owned();
    let realm = vm.realm;
    match vm.eval_script_in(source, realm) {
        Ok(_) => Ok(None),
        Err(oxide_js::vm::eval::ScriptError::Syntax(msg)) => {
            Ok(Some(format!("SyntaxError: {msg}")))
        }
        Err(oxide_js::vm::eval::ScriptError::Throw(t)) => {
            events::report_exception(vm, t).map(|()| None)
        }
    }
}

/// Runs a module script as the worker's main script, or in a worklet.
///
/// Its static imports are requests of its creator, whose policies `creator`
/// stands for. The result is why it, or what it imports, could not be
/// loaded or parsed, if so (name and message).
fn run_module(
    vm: &mut Vm,
    s: &crate::loader::Shared,
    creator: Option<Box<rustomium_bindings::csp::Guard>>,
    creator_origin: &str,
    source: &str,
    url: &str,
) -> Result<Option<(String, String)>, Throw> {
    vm.script_path = url.to_owned();
    // (Adding a module loads what it imports.)
    *s.creator_guard.borrow_mut() = Some(creator);
    creator_origin.clone_into(&mut s.creator_origin.borrow_mut());
    let added = vm.add_module(url.to_owned(), source);
    *s.creator_guard.borrow_mut() = None;
    s.creator_origin.borrow_mut().clear();
    let linked = match added {
        Ok(m) => vm.link_module(m).map(|()| m),
        Err(Throw::Value(e)) => {
            return Ok(Some(describe_error(vm, &e)));
        }
        Err(t) => return Err(t),
    };
    match linked.and_then(|m| vm.evaluate_module(m)) {
        Ok(promise) => {
            vm.root(&promise);
            if let Err(t) = vm.run_jobs() {
                events::report_exception(vm, t)?;
            }
            if let Value::Object(p) = promise
                && let oxide_js::vm::object::ObjectKind::Promise(d) = &vm.obj_for_kind(p).kind
                && let oxide_js::vm::object::PromiseState::Rejected(e) = d.state.clone()
            {
                events::report_exception(vm, Throw::Value(e))?;
            }
        }
        Err(Throw::Halt(h)) => return Err(Throw::Halt(h)),
        Err(t) => events::report_exception(vm, t)?,
    }
    Ok(None)
}

/// The body of a worker thread.
fn run_worker(start: WorkerStart) {
    let cluster = start.cluster.clone();
    let mut busy = Busy {
        cluster: &cluster,
        busy: true,
    };
    run_worker_inner(&start, &mut busy);
    start.inbox.close();
    if start.kind == AgentKind::Shared {
        // Other renderers' clients reach it no more (see the broker).
        cluster.worker_exited(&start.inbox);
    }
    cluster.release_worker();
    drop(busy);
}

fn run_worker_inner(start: &WorkerStart, busy: &mut Busy<'_>) {
    if let Some(bridge) = &start.worklet {
        run_audio_worklet(start, bridge, busy);
        return;
    }
    let results: NetResults = Arc::default();
    let inflight = Arc::new(AtomicUsize::new(0));
    // Before the runtime exists: its bindings ask while they install.
    w::set_current_thread_secure_context(Some(start.secure_context));
    // A data: worker's requests follow its creator's policy (its own URL
    // has no origin, no secure context and is no referrer).
    let policy_url = if start.url.starts_with("data:") && !start.client_url.is_empty() {
        start.client_url.clone()
    } else {
        start.url.clone()
    };
    let view = WorkerView {
        environment: start.environment.clone(),
        url: policy_url,
        origin: start.origin.clone(),
        results: results.clone(),
        inflight: inflight.clone(),
        inbox: start.inbox.clone(),
    };
    let scripts = WorkerScripts {
        environment: start.environment.clone(),
        client_url: start.url.clone(),
        origin: start.origin.clone(),
        credentials: start.credentials.clone(),
    };
    let mut page = Page::new_worker(PageOptions {
        url: start.url.clone(),
        scripting: true,
        host: Box::new(scripts),
        console_to_stderr: false,
        view: Some(Rc::new(view)),
    });
    // https://html.spec.whatwg.org/#hostloadimportedmodule
    page.rt.vm_mut().no_dynamic_import = forbids_import(start.kind);
    page.use_real_time_timers();
    if start.control.attach(page.rt.interrupt_handle()) {
        return;
    }
    // This runtime's agent: the inbox the parent already posts to.
    let agent = w::attach_with(&page.env, start.cluster.clone(), start.inbox.clone());
    agent.set_spawner(Some(start.spawner.clone()));
    agent.set_environment(Some(start.environment.clone()));
    let parent = start.parent.clone().map(|p| (p, start.id));
    agent.set_worker(
        start.kind,
        WorkerInfo {
            id: start.id,
            url: start.url.clone(),
            name: start.name.clone(),
            module: start.module,
            scope: start.scope.clone(),
        },
        parent,
    );
    page.agent = agent.clone();
    // A data: URL worker has the origin it was given: its creator's for an
    // object URL (object URLs are data: URLs in this engine), else opaque.
    if start.url.starts_with("data:")
        && let Some(win) = page.env.windows.borrow().first()
    {
        *win.origin.borrow_mut() = start.origin.clone();
    }
    page.set_heap_limit(Some(WORKER_HEAP_LIMIT));
    let kind = start.kind;
    page.guard(|vm, _| w::become_worker_scope(vm, kind));
    // The window-only APIs the scope dropped (and the code only they used)
    // are garbage now.
    page.collect_garbage();
    let notify = start.inbox.clone();
    w::set_current_thread_waker(Some(Arc::new(move || notify.notify())));
    rustomium_bindings::storage::set_backend(&page.env, start.environment.storage());
    let label = label(start);

    let script = match fetch_main_script(start) {
        Ok(s) => s,
        Err(e) => {
            let text = format!("{label} failed to load {}: {e}", start.url);
            if !agent.console_to_parent("error", text.clone()) && start.console_to_stderr {
                eprintln!("[console.error] {text}");
            }
            agent.report_load_failed();
            if kind == AgentKind::Service {
                w::service::script_failed(&agent, &e);
            }
            return;
        }
    };
    if kind == AgentKind::Service {
        w::service::script_loaded(&agent, &script);
    }
    // (A `sandbox` directive has no effect on a worker, as in other browsers:
    // https://github.com/w3c/webappsec-csp/issues/279.)
    let policies = if script.url.starts_with("data:") || script.url.starts_with("blob:") {
        start.policies.clone()
    } else {
        script.policies.clone()
    };
    rustomium_bindings::policies::set_policies(&page.env, None, policies);
    let url = script.url.clone();
    // A redirect moved it (`self.location`).
    if kind != AgentKind::Service && url.starts_with("http") {
        let mut location = url.clone();
        if !location.contains('#')
            && let Some((_, fragment)) = start.url.split_once('#')
        {
            location = format!("{location}#{fragment}");
        }
        *page.env.url.borrow_mut() = location;
    }
    let module = start.module;
    let mut parse_error = None;
    page.guard(|vm, s| {
        if module {
            // (A worker of another process has nobody to tell.)
            let creator = start.guard.clone().or_else(|| {
                let request = csp::Request::plain(csp::Effective::WorkerSrc);
                let guard = start.policies.csp.guard(&request, Default::default());
                guard.map(Box::new)
            });
            parse_error = run_module(vm, s, creator, &start.creator_origin, &script.body, &url)?
                .map(|(name, message)| format!("{name}: {message}"));
        } else {
            parse_error = run_classic(vm, &script.body, &url)?;
        }
        crate::loader::microtask_checkpoint(vm, s)
    });
    // A main script that does not parse fires a simple `error` event at
    // the `Worker` (HTML "run a worker", step "parse error").
    if let Some(msg) = parse_error {
        let text = format!("{label} {url}: Uncaught {msg}");
        if !agent.console_to_parent("error", text.clone()) && start.console_to_stderr {
            eprintln!("[console.error] {text}");
        }
        agent.report_load_failed();
        if kind == AgentKind::Service {
            w::service::script_failed(&agent, &msg);
        }
        return;
    }
    if kind == AgentKind::Service {
        page.guard(|vm, _| {
            w::service::script_evaluated(vm);
            Ok(())
        });
    }
    forward_console(&mut page, &agent, &label, start.console_to_stderr);

    let epoch = Instant::now();
    let clock = || epoch.elapsed().as_secs_f64() * 1000.0;
    let mut idle_since: Option<Instant> = None;
    loop {
        if start.control.is_terminated() || page.is_halted() || agent.is_closing() {
            break;
        }
        let delivered: Vec<_> =
            std::mem::take(&mut *results.lock().unwrap_or_else(PoisonError::into_inner));
        for (id, r) in delivered {
            page.net_response(id, r);
        }
        page.set_time(clock());
        page.run_until_idle();
        // WebGL contexts (of OffscreenCanvases) flush and present what the
        // task drew; transferred OffscreenCanvases present their new frames.
        rustomium_bindings::webgl::present_all(&page.env);
        rustomium_bindings::canvas::commit_placeholders(&page.env);
        forward_console(&mut page, &agent, &label, start.console_to_stderr);
        if start.control.is_terminated() || page.is_halted() || agent.is_closing() {
            break;
        }
        let pending_results = !results
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty();
        if page.has_tasks() || pending_results {
            idle_since = None;
            continue;
        }
        let next = page.next_timer_due();
        let waiting_net = inflight.load(Ordering::Acquire) > 0;
        let lifecycle_pending = kind == AgentKind::Service && w::service::has_pending_work(&agent);
        let idle = next.is_none() && !waiting_net && !lifecycle_pending;
        busy.set(!idle);
        let mut timeout = next.map(|t| Duration::from_secs_f64(((t - clock()).max(0.0)) / 1000.0));
        if kind == AgentKind::Service && idle {
            let since = *idle_since.get_or_insert_with(Instant::now);
            let left = SERVICE_WORKER_IDLE.saturating_sub(since.elapsed());
            if left.is_zero() {
                break;
            }
            timeout = Some(timeout.map_or(left, |t| t.min(left)));
        } else {
            idle_since = None;
        }
        start.inbox.wait(timeout);
        busy.set(true);
    }
    forward_console(&mut page, &agent, &label, start.console_to_stderr);
    if kind == AgentKind::Service {
        w::service::worker_stopped(&agent);
    }
    // Release the worker's storage now (its open connections close and
    // pending upgrades abort, so other runtimes' requests go on) rather
    // than when the thread exits: a parent on virtual time stops waiting
    // once this worker is no longer busy.
    rustomium_bindings::storage::set_backend(&page.env, None);
    // Stop running script for good, then drop the runtime (and the agent:
    // its ports close, its subscriptions end, nested workers terminate).
    agent.terminate_workers();
}

/// How long an audio worklet waits for the next request of a render
/// quantum under way before it looks again.
const QUANTUM_WAIT: Duration = Duration::from_millis(5);

/// How long an audio worklet runs tasks (`port` messages) before it looks
/// for render requests again.
const WORKLET_TASK_SLICE: Duration = Duration::from_millis(2);

/// The thread of an AudioWorkletGlobalScope (docs/design-media.md §18.5,
/// `rustomium_bindings::audioworklet`): a worker runtime turned into a
/// worklet scope that serves its context's render quanta, runs the modules
/// `addModule()` asks for, constructs processors and runs `port` message
/// tasks in between. Render requests go first: tasks run in short slices
/// and stop as soon as a request is waiting.
fn run_audio_worklet(
    start: &WorkerStart,
    bridge: &Arc<rustomium_bindings::audioworklet::WorkletBridge>,
    busy: &mut Busy<'_>,
) {
    use rustomium_bindings::audioworklet as aw;
    w::set_current_thread_secure_context(Some(start.secure_context));
    let scripts = WorkerScripts {
        environment: start.environment.clone(),
        client_url: start.url.clone(),
        origin: start.origin.clone(),
        credentials: start.credentials.clone(),
    };
    let mut page = Page::new_worker(PageOptions {
        url: start.url.clone(),
        scripting: true,
        host: Box::new(scripts),
        console_to_stderr: false,
        view: None,
    });
    // https://html.spec.whatwg.org/#hostloadimportedmodule
    page.rt.vm_mut().no_dynamic_import = forbids_import(start.kind);
    page.use_real_time_timers();
    if start.control.attach(page.rt.interrupt_handle()) {
        bridge.scope_ended("The AudioWorklet was stopped.");
        return;
    }
    let agent = w::attach_with(&page.env, start.cluster.clone(), start.inbox.clone());
    agent.set_environment(Some(start.environment.clone()));
    agent.set_worker(
        AgentKind::AudioWorklet,
        WorkerInfo {
            id: start.id,
            url: start.url.clone(),
            name: String::new(),
            module: true,
            scope: None,
        },
        start.parent.clone().map(|p| (p, start.id)),
    );
    page.agent = agent.clone();
    page.set_heap_limit(Some(WORKER_HEAP_LIMIT));
    page.guard(|vm, _| {
        w::become_worker_scope(vm, AgentKind::AudioWorklet)?;
        aw::setup(vm, bridge);
        Ok(())
    });
    // (What its modules may do is up to the policies of the page.)
    rustomium_bindings::policies::set_policies(&page.env, None, start.policies.clone());
    page.collect_garbage();
    let notify = start.inbox.clone();
    w::set_current_thread_waker(Some(Arc::new(move || notify.notify())));
    let label = "[AudioWorklet]".to_owned();
    // The worklet's module map: a module runs once (later addModule()
    // calls for it get its first result).
    let mut modules: std::collections::HashMap<String, Option<(String, String)>> =
        std::collections::HashMap::new();
    let epoch = Instant::now();
    let clock = || epoch.elapsed().as_secs_f64() * 1000.0;
    loop {
        if start.control.is_terminated() || page.is_halted() || bridge.is_closed() {
            break;
        }
        // Render quanta first. Within a quantum the processors run back
        // to back; microtasks and tasks wait for its end (the render
        // thread waits a bounded time for each node, so a quantum always
        // ends).
        loop {
            // The page's earlier calls (a processor's construction) come
            // before the quanta it rendered after them.
            worklet_controls(&mut page, start, bridge, &mut modules);
            let mut served = false;
            page.guard(|vm, _| {
                served = aw::serve(vm)?;
                Ok(())
            });
            if page.is_halted() || bridge.is_closed() {
                break;
            }
            if !served {
                if !bridge.in_quantum() {
                    break;
                }
                start.inbox.wait(Some(QUANTUM_WAIT));
            }
        }
        if !page.is_halted() {
            page.guard(crate::loader::microtask_checkpoint);
        }
        page.set_time(clock());
        page.run_for_unless(WORKLET_TASK_SLICE, &|| bridge.wanted());
        forward_console(&mut page, &agent, &label, start.console_to_stderr);
        if bridge.wanted() || page.has_tasks() {
            continue;
        }
        let next = page.next_timer_due();
        let rendering = bridge.is_rendering();
        busy.set(next.is_some() || rendering);
        let mut timeout = next.map(|t| Duration::from_secs_f64(((t - clock()).max(0.0)) / 1000.0));
        if rendering {
            // Look again once the context may have stopped rendering.
            timeout = Some(timeout.map_or(aw::RENDERING_GRACE, |t| t.min(aw::RENDERING_GRACE)));
        }
        start.inbox.wait(timeout);
        // Wake messages only wake the loop.
        busy.set(true);
    }
    forward_console(&mut page, &agent, &label, start.console_to_stderr);
    if page.is_halted() {
        bridge.scope_ended("The AudioWorkletGlobalScope stopped.");
    }
    for _ in bridge.take_controls() {
        bridge.done();
    }
    agent.terminate_workers();
}

/// Handles the page's calls queued for an audio worklet scope (modules
/// run once: `modules` is the worklet's module map).
fn worklet_controls(
    page: &mut Page,
    start: &WorkerStart,
    bridge: &rustomium_bindings::audioworklet::WorkletBridge,
    modules: &mut std::collections::HashMap<String, Option<(String, String)>>,
) {
    use rustomium_bindings::audioworklet::{self as aw, Control};
    for control in bridge.take_controls() {
        match control {
            Control::AddModule {
                request,
                url,
                credentials,
                csp,
            } => {
                let error = match modules.get(&url) {
                    Some(e) => e.clone(),
                    None => {
                        let e = add_module(page, start, &url, &credentials, csp);
                        modules.insert(url, e.clone());
                        e
                    }
                };
                aw::module_loaded(bridge, request, error);
            }
            other => {
                let between_quanta = !bridge.in_quantum();
                page.guard(|vm, s| {
                    aw::control(vm, other)?;
                    if between_quanta {
                        crate::loader::microtask_checkpoint(vm, s)?;
                    }
                    Ok(())
                });
            }
        }
        bridge.done();
    }
}

/// Runs `addModule(url)` in the worklet scope; returns the error (name,
/// message) that rejects the page's promise.
fn add_module(
    page: &mut Page,
    start: &WorkerStart,
    url: &str,
    credentials: &str,
    csp: Option<Box<csp::Guard>>,
) -> Option<(String, String)> {
    let fetched = start
        .environment
        .fetch_script(&ScriptRequest {
            url: url.to_owned(),
            client_url: start.client_url.clone(),
            origin: start.origin.clone(),
            module: true,
            credentials: credentials.to_owned(),
            destination: ScriptDestination::AudioWorklet,
            csp: csp.clone(),
        })
        .and_then(|r| {
            if r.content_type.is_empty() || w::is_javascript_mime(&r.content_type) {
                Ok(r)
            } else {
                Err(format!("unsupported MIME type ('{}')", r.content_type))
            }
        });
    let script = match fetched {
        Ok(s) => s,
        Err(e) => {
            return Some((
                "AbortError".into(),
                format!("Unable to load a worklet's module ({url}): {e}"),
            ));
        }
    };
    let mut error = None;
    page.guard(|vm, s| {
        vm.script_path = script.url.clone();
        error = run_module(vm, s, csp, &start.creator_origin, &script.body, &script.url)?;
        Ok(())
    });
    error
}

/// The name and message of a thrown value.
fn describe_error(vm: &mut Vm, e: &Value) -> (String, String) {
    let get = |vm: &mut Vm, key: &'static str| -> Option<String> {
        let Value::Object(o) = e else { return None };
        let v = vm
            .get(*o, &oxide_js::vm::PropertyKey::from_static(key), e)
            .ok()?;
        match v {
            Value::Undefined => None,
            v => vm.to_string(&v).ok().map(|s| s.to_rust_string()),
        }
    };
    match (get(vm, "name"), get(vm, "message")) {
        (Some(n), Some(m)) => (n, m),
        _ => (
            "Error".into(),
            vm.to_string(e)
                .map(|s| s.to_rust_string())
                .unwrap_or_default(),
        ),
    }
}

/// Forwards the worker's console output to its parent (dedicated workers)
/// or stderr.
fn forward_console(page: &mut Page, agent: &w::AgentContext, label: &str, to_stderr: bool) {
    for m in page.take_console() {
        let text = format!("{label} {}", m.text);
        if !agent.console_to_parent(m.level, text.clone()) && to_stderr {
            eprintln!("[console.{}] {text}", m.level);
        }
    }
}

impl Page {
    /// The page's worker and messaging state.
    pub fn agent(&self) -> &Rc<w::AgentContext> {
        &self.agent
    }

    /// Sets the embedder's services for this page's workers (script
    /// fetches, network, storage). Without one, workers can only be
    /// created from `data:` URLs.
    pub fn set_worker_environment(&mut self, environment: Option<Arc<dyn WorkerEnvironment>>) {
        self.agent.set_environment(environment);
        // Service workers of this page's cluster run with it too (unless
        // the embedder configured them).
        w::service::ServiceWorkers::of(&self.agent.cluster()).adopt_runtime(&self.agent);
    }

    /// Puts this page into `cluster` (so that its message ports, broadcast
    /// channels and shared workers reach other pages and workers of the
    /// same renderer). Call before running scripts.
    pub fn set_agent_cluster(&mut self, cluster: Arc<Cluster>) {
        let inbox = cluster.new_inbox();
        let spawner = self.agent.spawner();
        let environment = self.agent.environment();
        let agent = w::attach_with(&self.env, cluster, inbox);
        agent.set_spawner(spawner);
        agent.set_environment(Some(environment));
        w::service::ServiceWorkers::of(&agent.cluster()).adopt_runtime(&agent);
        self.agent = agent;
    }

    /// Sets the function called (on any thread) when a message for this
    /// page arrives, so the embedder's loop wakes up and runs the page.
    pub fn set_agent_waker(&mut self, waker: Option<w::Waker>) {
        self.agent.inbox.set_waker(waker);
    }

    /// Terminates the page's workers (e.g. when the page is unloaded).
    pub fn terminate_workers(&mut self) {
        self.agent.terminate_workers();
    }

    /// Limits the real time [`Page::run_virtual`] waits for workers in
    /// total.
    pub fn set_agent_wait_limit(&mut self, limit: Duration) {
        self.agent_wait = limit;
    }

    /// On virtual time: waits (in real time, within the page's budget) while
    /// workers of the cluster are busy and no message has arrived yet.
    /// Returns whether messages arrived (the event loop should run).
    pub(crate) fn wait_for_agents(&mut self) -> bool {
        // Time spent running the page since the last round of waiting
        // counts too (a worker flooding the page with messages must not
        // keep virtual time from advancing forever).
        let now = Instant::now();
        if let Some(mark) = self.agent.take_wait_mark() {
            self.agent_wait = self.agent_wait.saturating_sub(now - mark);
        }
        if self.agent_wait.is_zero() {
            return false;
        }
        let cluster = self.agent.cluster();
        if !self.agent.inbox.has_messages() && !cluster.is_busy() {
            return false;
        }
        let slice = self.agent_wait.min(Duration::from_millis(250));
        let arrived = cluster.wait_for_activity(&self.agent.inbox, slice);
        self.agent_wait = self.agent_wait.saturating_sub(now.elapsed());
        // Still busy without a message: keep waiting on the next round
        // (the caller loops; it returns early once nothing is busy) unless
        // the budget is gone.
        // A worker that just stopped (it was busy when the wait began) may
        // have left results behind (storage events, released locks): run
        // the event loop once more before the clock moves on.
        let again = arrived || !self.agent_wait.is_zero();
        if again {
            self.agent.set_wait_mark();
        }
        again
    }
}

/// A [`WorkerEnvironment`] for tests and tools: scripts and `fetch()` are
/// served from a map of URLs (plus `data:` URLs).
#[derive(Debug, Default)]
pub struct MemoryEnvironment {
    files: Mutex<std::collections::HashMap<String, (String, Vec<u8>)>>,
    allowed: Mutex<std::collections::HashMap<String, String>>,
}

impl MemoryEnvironment {
    /// An empty environment.
    pub fn new() -> MemoryEnvironment {
        MemoryEnvironment::default()
    }

    /// Serves `body` with `content_type` at `url`.
    pub fn insert(&self, url: &str, content_type: &str, body: impl Into<Vec<u8>>) {
        self.files
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(url.to_owned(), (content_type.to_owned(), body.into()));
    }

    /// Serves the script at `url` with a `Service-Worker-Allowed: value`
    /// header.
    pub fn allow_scope(&self, url: &str, value: &str) {
        self.allowed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(url.to_owned(), value.to_owned());
    }

    fn get(&self, url: &str) -> Option<(String, Vec<u8>)> {
        if let Some(d) = w::decode_data_url(url) {
            return Some(d);
        }
        let key = url.split('#').next().unwrap_or(url);
        self.files
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .cloned()
    }
}

impl WorkerEnvironment for MemoryEnvironment {
    fn fetch_script(&self, request: &ScriptRequest) -> Result<ScriptResponse, String> {
        let (content_type, body) = self
            .get(&request.url)
            .ok_or_else(|| format!("404 {}", request.url))?;
        Ok(ScriptResponse {
            url: request.url.clone(),
            content_type,
            body: String::from_utf8_lossy(&body).into_owned(),
            service_worker_allowed: self
                .allowed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&request.url)
                .cloned(),
            ..ScriptResponse::default()
        })
    }

    fn net(&self, _client_url: &str, request: NetRequest) -> Result<NetResponse, String> {
        match self.get(&request.url) {
            Some((content_type, body)) => Ok(NetResponse {
                status: 200,
                status_text: "OK".into(),
                url: request.url,
                headers: vec![("content-type".into(), content_type)],
                kind: "basic".into(),
                body,
                ..NetResponse::default()
            }),
            None => Ok(NetResponse {
                status: 404,
                status_text: "Not Found".into(),
                url: request.url,
                kind: "basic".into(),
                ..NetResponse::default()
            }),
        }
    }
}
