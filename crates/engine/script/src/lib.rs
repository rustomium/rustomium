//! The HTML event loop, script execution during parsing and the
//! `Window`/`Document` runtime (requirements API-001, ENG-003).
//!
//! A [`Page`] owns one JS runtime (`oxide-js`) with the DOM bindings
//! (`rustomium-bindings`) installed, one document and its HTML parser. It
//! implements:
//!
//! - **Script execution during parsing**: the parser pauses after each
//!   `</script>`; classic inline scripts run immediately (with the parser's
//!   insertion point set, so `document.write()` inserts markup right after
//!   the script, nested scripts included); external scripts are fetched
//!   through the host ([`Host::fetch`]) and are parser-blocking, `defer`
//!   (run in order after parsing, before `DOMContentLoaded`) or `async`
//!   (run as a task once fetched). Scripts inserted by DOM APIs run when
//!   they become connected; scripts created by `innerHTML` never run.
//! - **The end of parsing**: `readyState` changes, `DOMContentLoaded` and
//!   `load`.
//! - **The event loop**: a task queue, timers (`setTimeout`/`setInterval`
//!   with nesting clamping) driven by a host clock, microtask checkpoints
//!   after every script and task (promise jobs, `queueMicrotask`, mutation
//!   observers) and `requestAnimationFrame` callbacks run by
//!   [`Page::run_animation_frame`].
//! - **Budgets**: every entry point is bounded by the step budget
//!   ([`Page::set_step_limit`]); an exhausted budget halts the page
//!   ([`Page::is_halted`]) instead of hanging. Embedders that keep pages
//!   alive use a per-task time budget instead ([`Page::set_time_budget`]):
//!   a task that runs too long is stopped and reported to the console, and
//!   the page keeps running.
//! - **Embedder services**: layout queries, scrolling, navigation and
//!   `fetch()`/XHR go through a [`ViewHost`] ([`PageOptions::view`]);
//!   responses come back with [`Page::net_response`]. Input events are
//!   dispatched with [`Page::dispatch_input`].
//!
//! # Use from the renderer
//!
//! ```no_run
//! use rustomium_script::{Page, PageOptions};
//! let mut page = Page::new(PageOptions {
//!     url: "https://example.com/".into(),
//!     ..PageOptions::default()
//! });
//! page.feed("<!doctype html><p id=x>hi<script>x.textContent += '!'</script>");
//! page.finish(); // end of input: runs deferred scripts, DOMContentLoaded, load
//! loop {
//!     page.set_time(/* host clock in ms */ 0.0);
//!     page.run_until_idle(); // tasks, due timers, microtasks
//!     if page.dom_version_changed() { /* restyle, relayout, repaint */ }
//!     page.run_animation_frame(/* frame time */ 16.0);
//!     # break;
//! }
//! let html = page.with_dom(|dom, doc| rustomium_dom::serialize_children(dom, doc));
//! ```
//!
//! The DOM is read with [`Page::with_dom`] (never across a call back into
//! the page). External resources are requested through [`Host::fetch`]; a
//! host that loads asynchronously returns [`FetchResponse::Pending`] and
//! later calls [`Page::fetch_complete`].

#![forbid(unsafe_code)]

mod forms;
mod loader;
pub mod workers;

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use oxide_js::Runtime;
/// The script VM (for embedder calls into the bindings, see
/// [`Page::with_vm`]).
pub use oxide_js::vm::Vm;
use oxide_js::vm::{Halt, JsResult, PropertyKey, Throw, Value};
use rustomium_bindings::Env;
pub use rustomium_bindings::{
    CookieInfo, ElementMetrics, Geometry, GeometryQuery, HostCall, NavigationRequest, NetRequest,
    NetResponse, RectF, ScrollSnap, ScrollStyle, SvgGeometry, SvgTextGeometry, ViewHost,
    ViewportInfo,
};
use rustomium_dom::{Dom, NodeId};

pub use loader::FetchId;

/// What a [`FrameDocument`] is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FrameContent {
    /// The document of the response.
    #[default]
    Page,
    /// HTML the embedder made to show the response (a text, an image): the
    /// document has the response's origin, type and policies, but the
    /// markup is not under them.
    Made,
    /// HTML that says why there is no document (empty: the embedder's
    /// [`Host::error_page`]). It has an opaque origin.
    Error,
    /// The answer is no document (`204`): the frame keeps the one it has.
    Nothing,
    /// The answer is a download: the same, once the embedder heard of it
    /// ([`Page::frame_complete`]).
    Download,
    /// There was no answer to wait for: the frame keeps its document, and
    /// its element gets the `load` event.
    Stays,
}

/// A frame document delivered with [`Page::frame_complete`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrameDocument {
    /// The final URL (after redirects, which decides its origin).
    pub url: String,
    /// The decoded markup.
    pub source: String,
    /// What it is.
    pub content: FrameContent,
    /// The response has an error status: an `<object>` shows its fallback
    /// content.
    pub error_status: bool,
    /// The MIME type essence of the response: an XML MIME type makes it an
    /// XML document; `None` decides by the URL's extension.
    pub content_type: Option<String>,
    /// An XML document's bytes could not be decoded: `source` holds what
    /// precedes the error, which is a fatal (well-formedness) error.
    pub decode_error: Option<String>,
    /// The canonical name of the encoding `source` was decoded from
    /// (`document.characterSet`); `None` = UTF-8.
    pub encoding: Option<&'static str>,
    /// The policies of the response.
    pub policies: rustomium_bindings::policies::Policies,
    /// When the steps of its load happened (`None`: no fetch).
    pub timing: Option<Box<rustomium_base::load_timing::LoadTiming>>,
}

impl FrameDocument {
    /// A document whose type is decided by its URL's extension.
    pub fn new(url: impl Into<String>, source: impl Into<String>) -> FrameDocument {
        FrameDocument {
            url: url.into(),
            source: source.into(),
            ..FrameDocument::default()
        }
    }

    /// A frame that cannot or may not show `url`, and the `page` that says
    /// so (may be empty).
    pub fn error(url: impl Into<String>, page: impl Into<String>) -> FrameDocument {
        FrameDocument {
            content: FrameContent::Error,
            ..FrameDocument::new(url, page)
        }
    }

    /// The answer of `url` is not a document, as `content` says.
    pub fn none(url: impl Into<String>, content: FrameContent) -> FrameDocument {
        FrameDocument {
            content,
            ..FrameDocument::new(url, "")
        }
    }
}

/// From now on, pages of this process leave the bytecode of the scripts
/// they compile for the pages after them (`oxide_js_vm::imagestore`).
pub fn keep_code_images() {
    oxide_js::raw::vm::imagestore::enable();
}

/// A counter of the syntax trees built for lazily compiled functions on
/// this thread (see [`Page::trim_memory`]): unchanged since a trim that
/// kept no tree means none is held.
pub fn syntax_tree_epoch() -> u64 {
    oxide_js::vm::vm::Vm::syntax_tree_epoch()
}

use loader::Shared;
/// See `oxide_js_jit::set_idle_hook`.
pub use oxide_js::set_jit_idle_hook;
/// Estimated memory of a page's script heap (see [`Page::memory_report`]).
pub use oxide_js::vm::memreport::MemoryReport as JsMemoryReport;

/// Set when the baseline JIT is turned off for this process (see
/// [`set_jit_enabled`]).
static JIT_OFF: AtomicBool = AtomicBool::new(false);

/// Turns oxide-js's baseline JIT on (the default) or off for the page and
/// worker runtimes created from now on (`--no-jit`, the `javascript_jit`
/// preference). With it on, the engine still honours `OXJS_JIT=0` from
/// the environment, and interprets where the JIT is unavailable (other
/// CPUs, or a process that may not create executable memory).
pub fn set_jit_enabled(on: bool) {
    JIT_OFF.store(!on, Ordering::Relaxed);
}

/// Whether new page runtimes may use the baseline JIT (see
/// [`set_jit_enabled`]).
pub fn jit_enabled() -> bool {
    !JIT_OFF.load(Ordering::Relaxed)
}

/// The result of a fetch request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchResponse {
    /// The body is available now.
    Ready(String),
    /// A frame document available now, with its content type and encoding
    /// (only from [`Host::fetch_frame`]; elsewhere its source is used).
    Document(Box<FrameDocument>),
    /// The body will be delivered later with [`Page::fetch_complete`].
    Pending(FetchId),
    /// The fetch failed (network error, 404, …).
    Failed,
}

/// The CORS settings of a script fetch (the `crossorigin` attribute;
/// module scripts are always fetched in CORS mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CorsSetting {
    /// A classic script without `crossorigin`: `no-cors`.
    #[default]
    NoCors,
    /// `crossorigin` / `crossorigin=anonymous`, and module scripts: CORS
    /// mode with credentials for same-origin requests only.
    Anonymous,
    /// `crossorigin=use-credentials`: CORS mode with credentials.
    UseCredentials,
}

impl CorsSetting {
    /// The setting of a `crossorigin` attribute value.
    pub fn from_attribute(value: Option<&str>) -> CorsSetting {
        match value {
            None => CorsSetting::NoCors,
            Some(v) if v.trim().eq_ignore_ascii_case("use-credentials") => {
                CorsSetting::UseCredentials
            }
            Some(_) => CorsSetting::Anonymous,
        }
    }

    /// The setting of a module script with this attribute value.
    pub fn for_module(self) -> CorsSetting {
        match self {
            CorsSetting::NoCors => CorsSetting::Anonymous,
            other => other,
        }
    }
}

/// The type of a script or module (the `type` import attribute).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleType {
    /// JavaScript.
    Script,
    /// `with { type: "json" }`.
    Json,
    /// `with { type: "text" }`: any text.
    Text,
}

/// Start-up scripts of no more source than this (bytes) run before the first
/// frame when they are ready, others give way to it: pages run some megabytes
/// a second, so these take no longer than a few frames, and the page shows as
/// they leave it, not once before and once after what they change.
pub const QUICK_SCRIPTS: usize = 256 << 10;

/// The type the VM means by `kind`.
fn module_type(kind: u8) -> ModuleType {
    match kind {
        oxide_js::vm::module::MODULE_JSON => ModuleType::Json,
        oxide_js::vm::module::MODULE_TEXT => ModuleType::Text,
        _ => ModuleType::Script,
    }
}

/// How a script is requested.
#[derive(Debug, Clone, Copy)]
pub struct ScriptOptions<'a> {
    /// The origin of the document that asks for it (`null`: an opaque one;
    /// empty: a worker, whose embedder knows it).
    pub origin: &'a str,
    /// The URL of that document (empty: a worker).
    pub client: &'a str,
    /// What it is.
    pub kind: ModuleType,
    /// The CORS setting.
    pub cors: CorsSetting,
    /// The integrity metadata (empty: none).
    pub integrity: &'a str,
    /// What its redirects are checked against (Content Security Policy).
    pub csp: Option<&'a rustomium_bindings::csp::Guard>,
}

/// Who a frame's document is requested for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrameOptions {
    /// What its redirects are checked against (Content Security Policy).
    pub csp: Option<Box<rustomium_bindings::csp::Guard>>,
    /// The origins of the documents the frame is in, its own first. The
    /// page checks `frame-ancestors` of a [`FrameDocument`] itself.
    pub ancestors: Vec<String>,
    /// What the request says, if a form is submitted to the frame.
    pub submission: Option<Rc<rustomium_bindings::submission::Submission>>,
}

/// Services provided by the embedder.
pub trait Host: std::fmt::Debug {
    /// Fetches `url` (an absolute URL) for a script element.
    fn fetch(&mut self, url: &str, id: FetchId) -> FetchResponse;
    /// Fetches a script. A response that does not match the integrity
    /// metadata is [`FetchResponse::Failed`], or completes with no body
    /// later.
    ///
    /// The default ignores the origin and the CORS setting and checks the
    /// text it gets; it fails a script it would have to check later.
    fn fetch_script(
        &mut self,
        url: &str,
        id: FetchId,
        options: ScriptOptions<'_>,
    ) -> FetchResponse {
        let integrity = options.integrity;
        match self.fetch(url, id) {
            r if integrity.is_empty() => r,
            FetchResponse::Ready(s)
                if rustomium_bindings::integrity::matches(integrity, s.as_bytes()) =>
            {
                FetchResponse::Ready(s)
            }
            _ => FetchResponse::Failed,
        }
    }
    /// Fetches the document of an `iframe`: a [`FetchResponse::Ready`] body
    /// is used right away; a [`FetchResponse::Pending`] one is delivered
    /// later with [`Page::fetch_complete`] (with the same id); after a
    /// failure the frame shows an error page.
    fn fetch_frame(&mut self, url: &str, id: FetchId) -> FetchResponse {
        self.fetch(url, id)
    }
    /// The markup of the page a frame shows instead of the document at
    /// `url`, which it cannot or may not show (`None`: an empty one).
    fn error_page(&self, _url: &str) -> Option<String> {
        None
    }
    /// When the steps of the last fetch happened that was answered at once
    /// (or failed), if it was one of HTTP. Asked right after it.
    fn take_timing(&mut self) -> Option<Box<rustomium_base::load_timing::LoadTiming>> {
        None
    }

    /// [`Host::fetch_frame`] with what the embedding documents have to say
    /// about it; the default leaves that to the page.
    fn fetch_frame_with(
        &mut self,
        url: &str,
        id: FetchId,
        _options: FrameOptions,
    ) -> FetchResponse {
        self.fetch_frame(url, id)
    }
    /// Fetches a script synchronously (a frame document's, imports that
    /// were not prefetched, dynamic `import()`); `None` if it failed.
    fn fetch_sync(&mut self, _url: &str) -> Option<String> {
        None
    }
    /// [`Host::fetch_script`], synchronously: `None` also if the response
    /// does not match its integrity metadata.
    fn fetch_script_sync(&mut self, url: &str, options: ScriptOptions<'_>) -> Option<String> {
        self.fetch_sync(url)
            .filter(|s| rustomium_bindings::integrity::matches(options.integrity, s.as_bytes()))
    }
}

/// A host that cannot fetch anything.
#[derive(Debug, Default)]
pub struct NoFetch;

impl Host for NoFetch {
    fn fetch(&mut self, _url: &str, _id: FetchId) -> FetchResponse {
        FetchResponse::Failed
    }
}

/// Options for a new [`Page`].
#[derive(Debug)]
pub struct PageOptions {
    /// The document URL.
    pub url: String,
    /// Whether scripts run (also the parser's scripting flag).
    pub scripting: bool,
    /// The embedder's services.
    pub host: Box<dyn Host>,
    /// Echo `console.*` output to stderr.
    pub console_to_stderr: bool,
    /// Layout, navigation and network services for scripts.
    pub view: Option<Rc<dyn ViewHost>>,
}

impl Default for PageOptions {
    fn default() -> Self {
        Self {
            url: "about:blank".into(),
            scripting: true,
            host: Box::new(NoFetch),
            console_to_stderr: false,
            view: None,
        }
    }
}

/// A value in an input event's init dictionary ([`Page::dispatch_input`]).
#[derive(Debug, Clone, PartialEq)]
pub enum InitValue {
    /// A number.
    Number(f64),
    /// A boolean.
    Bool(bool),
    /// A string.
    Str(String),
    /// A node (or `null`).
    Node(Option<NodeId>),
    /// Bytes, as an `ArrayBuffer`.
    Bytes(Vec<u8>),
}

/// Called (from the watchdog thread) with `true` when a task has been
/// running longer than the slow-script threshold, and (from the page's
/// thread) with `false` when that task ends.
pub type SlowScriptCallback = Arc<dyn Fn(bool) + Send + Sync>;

/// The slow-script notice ([`Page::set_slow_script_notice`]).
#[derive(Clone)]
pub struct SlowScriptNotice {
    /// A task running longer than this is reported (`callback(true)`).
    pub after: Duration,
    /// Reports the slow task (see [`SlowScriptCallback`]).
    pub callback: SlowScriptCallback,
    /// Set from any thread (the user chose to stop the script) to stop the
    /// running task like the time budget would; cleared when a task
    /// starts.
    pub stop: Arc<AtomicBool>,
}

impl std::fmt::Debug for SlowScriptNotice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlowScriptNotice")
            .field("after", &self.after)
            .finish_non_exhaustive()
    }
}

/// Stops tasks that run longer than the budget by setting the VM's
/// interrupt flag from a helper thread; also reports slow tasks and takes
/// profiler samples (see [`Page::set_time_budget`]).
struct Watchdog {
    budget: Duration,
    slow: Option<Duration>,
    stop_request: Option<Arc<AtomicBool>>,
    epoch: Instant,
    /// Deadline in ms since `epoch` (0 = no task running).
    deadline: Arc<AtomicU64>,
    /// Slow-script notice due time in ms since `epoch` (0 = none).
    slow_due: Arc<AtomicU64>,
    /// The running task was reported slow.
    slow_reported: Arc<AtomicBool>,
    on_slow: Option<SlowScriptCallback>,
    stop: Arc<AtomicBool>,
}

impl std::fmt::Debug for Watchdog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Watchdog")
            .field("budget", &self.budget)
            .field("slow", &self.slow)
            .finish_non_exhaustive()
    }
}

impl Watchdog {
    fn start(
        budget: Duration,
        notice: Option<SlowScriptNotice>,
        interrupt: Arc<AtomicBool>,
        sample: Option<Arc<AtomicBool>>,
    ) -> Option<Watchdog> {
        let slow = notice.as_ref().map(|n| n.after);
        let on_slow = notice.as_ref().map(|n| n.callback.clone());
        let stop_request = notice.map(|n| n.stop);
        let user_stop = stop_request.clone();
        let epoch = Instant::now();
        let deadline = Arc::new(AtomicU64::new(0));
        let slow_due = Arc::new(AtomicU64::new(0));
        let slow_reported = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (d, sd, sr, st, cb) = (
            deadline.clone(),
            slow_due.clone(),
            slow_reported.clone(),
            stop.clone(),
            on_slow.clone(),
        );
        let tick = Duration::from_millis(if sample.is_some() { 1 } else { 25 });
        std::thread::Builder::new()
            .name("rustomium-script-watchdog".into())
            .spawn(move || {
                while !st.load(Ordering::Relaxed) {
                    std::thread::sleep(tick);
                    let due = d.load(Ordering::Relaxed);
                    if due == 0 {
                        continue;
                    }
                    let now = epoch.elapsed().as_millis() as u64;
                    let slow = sd.load(Ordering::Relaxed);
                    if slow != 0
                        && now > slow
                        && !sr.swap(true, Ordering::AcqRel)
                        && let Some(cb) = &cb
                    {
                        cb(true);
                    }
                    let stopped = user_stop
                        .as_ref()
                        .is_some_and(|s| s.swap(false, Ordering::AcqRel));
                    if now > due || stopped {
                        interrupt.store(true, Ordering::Relaxed);
                    } else if let Some(s) = &sample {
                        s.store(true, Ordering::Relaxed);
                        interrupt.store(true, Ordering::Relaxed);
                    }
                }
            })
            .ok()?;
        Some(Watchdog {
            budget,
            slow,
            stop_request,
            epoch,
            deadline,
            slow_due,
            slow_reported,
            on_slow,
            stop,
        })
    }

    fn arm(&self) {
        if let Some(s) = &self.stop_request {
            s.store(false, Ordering::Relaxed);
        }
        let now = self.epoch.elapsed();
        if let Some(slow) = self.slow.filter(|s| *s < self.budget) {
            let due = (now + slow).as_millis().max(1) as u64;
            self.slow_due.store(due, Ordering::Relaxed);
        }
        let due = (now + self.budget).as_millis().max(1) as u64;
        self.deadline.store(due, Ordering::Relaxed);
    }

    fn disarm(&self) {
        self.deadline.store(0, Ordering::Relaxed);
        self.slow_due.store(0, Ordering::Relaxed);
        if self.slow_reported.swap(false, Ordering::AcqRel)
            && let Some(cb) = &self.on_slow
        {
            cb(false);
        }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Opt-in task tracing and JS profiling from the environment:
/// `RUSTOMIUM_TRACE_TASKS=<ms>` reports every task that runs longer than
/// `<ms>` (default 100) to stderr; `RUSTOMIUM_PROFILE_JS=1` also samples
/// the JS stack every millisecond and prints the hottest stacks and the
/// garbage collection time of each reported task (`=full`: every folded
/// stack, for flame graphs).
#[derive(Debug, Clone, Copy)]
struct TaskTrace {
    threshold: Duration,
    profile: bool,
    /// `RUSTOMIUM_PROFILE_JS=full`: print every folded stack.
    full: bool,
}

impl TaskTrace {
    fn from_env() -> Option<TaskTrace> {
        let profile_var = std::env::var("RUSTOMIUM_PROFILE_JS").ok();
        let profile = profile_var.is_some();
        let full = profile_var.as_deref() == Some("full");
        let trace = std::env::var("RUSTOMIUM_TRACE_TASKS").ok();
        if !profile && trace.is_none() {
            return None;
        }
        let ms = trace.and_then(|v| v.parse::<u64>().ok()).unwrap_or(100);
        Some(TaskTrace {
            threshold: Duration::from_millis(ms),
            profile,
            full,
        })
    }
}

/// Reports the JS engine's garbage collections and compilations to the
/// performance trace (`rustomium_base::trace`).
fn install_engine_trace_hook() {
    use oxide_js::raw::vm::trace::{EngineWork, TraceHook, set_trace_hook};
    use rustomium_base::trace::{Arg, Category};
    fn record(work: EngineWork, start: Instant, end: Instant, detail: &str, size: usize) {
        // Pages compile hundreds of thousands of tiny functions (most of
        // them instantly, from shared code): only the slower ones would
        // not flood the buffers.
        if work == EngineWork::CompileFunction && end - start < Duration::from_micros(20) {
            return;
        }
        let (cat, name) = match work {
            EngineWork::MinorGc => (Category::Gc, "Minor GC"),
            EngineWork::FullGc => (Category::Gc, "Full GC"),
            EngineWork::CompileScript => (Category::Jit, "Compile script"),
            EngineWork::CompileFunction => (Category::Jit, "Compile function"),
            EngineWork::JitCompile => (Category::Jit, "JIT compile"),
        };
        let mut args = Vec::new();
        if !detail.is_empty() {
            args.push(("name".into(), Arg::from(detail.to_owned())));
        }
        if size > 0 {
            args.push(("size".into(), Arg::from(size)));
        }
        rustomium_base::trace::complete(cat, name, start, end, args);
    }
    set_trace_hook(TraceHook {
        enabled: rustomium_base::trace::enabled,
        record,
    });
}

/// Tasks between periodic garbage collections (see `Page::periodic_gc_due`).
const GC_TASKS: u32 = 64;
/// Wake-up alignment of the timers of a hidden page, in ms (see
/// [`Page::set_hidden`]; Chrome and Firefox also run them at most once a
/// second).
pub const HIDDEN_TIMER_ALIGNMENT_MS: f64 = 1000.0;
/// The time an idle run gives the collection in progress before it
/// returns to the embedder (which comes back while work is left), and the
/// length of one of its steps (input is looked for between steps).
const GC_IDLE_SLICE: Duration = Duration::from_millis(4);
const GC_IDLE_STEP: Duration = Duration::from_micros(1500);
/// Tasks after which the periodic collection runs regardless of allocation.
const GC_TASKS_MAX: u32 = 1024;
/// Growth of the DOM arena since the last collection that reclaimed nodes
/// after which the next task boundary or animation frame collects (at
/// least; twice the nodes that survived that collection when that is
/// more). See `Page::dom_gc_due`.
const DOM_GC_NODES: usize = 50_000;

/// Tasks stopped by the time budget before the page's scripts are halted
/// for good.
const MAX_ABORTED_TASKS: u32 = 8;
/// Budgets at least this long count as long ([`MAX_ABORTED_LONG_TASKS`]).
const LONG_BUDGET: Duration = Duration::from_secs(10);
/// Tasks stopped by a long time budget before scripts are halted.
const MAX_ABORTED_LONG_TASKS: u32 = 2;

/// Collections of a page's JS heap so far ([`Page::gc_counts`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GcCounts {
    /// Minor (young generation) collections.
    pub minor: u64,
    /// Full collections.
    pub full: u64,
}

/// The growth of the arena, from `live` nodes, that makes a DOM collection
/// due: [`DOM_GC_NODES`] or twice `live`. The environment variable
/// `RUSTOMIUM_DOM_GC_NODES=<n>` replaces it by `n` nodes whatever `live`
/// is (for tests: with 1, and `RUSTOMIUM_DOM_GC_VERIFY=1`, every task or
/// animation frame that leaves a new node behind is followed by a
/// verified DOM collection).
fn dom_gc_growth(live: usize) -> usize {
    static FORCED: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    let forced = FORCED.get_or_init(|| {
        std::env::var("RUSTOMIUM_DOM_GC_NODES")
            .ok()
            .and_then(|v| v.trim().parse().ok())
    });
    forced.unwrap_or_else(|| DOM_GC_NODES.max(2 * live))
}

/// With the environment variable `RUSTOMIUM_DOM_GC_LOG=<file>`: appends a
/// line per collection that reclaims DOM nodes (its kind and the live
/// node counts before and after), to see that the arena stays bounded.
fn dom_gc_log(kind: &str, before: usize, after: usize) {
    use std::io::Write as _;
    static FILE: std::sync::OnceLock<Option<std::ffi::OsString>> = std::sync::OnceLock::new();
    let Some(path) = FILE.get_or_init(|| std::env::var_os("RUSTOMIUM_DOM_GC_LOG")) else {
        return;
    };
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "dom-gc {kind} {before} -> {after}");
    }
}

/// See [`Page::collect_before_trim`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrimGc {
    None,
    /// Started.
    Running,
    /// Ended between two tasks: the trim needs no collection of its own.
    Done,
}

/// A document with its window, JS runtime, parser and event loop.
#[derive(Debug)]
pub struct Page {
    rt: Runtime,
    env: Rc<Env>,
    shared: Rc<Shared>,
    last_version: u64,
    tasks_since_gc: u32,
    /// The live node count after the last collection that reclaimed nodes
    /// (see [`Page::dom_gc_due`]) and after the last full one (see
    /// [`Page::collect_dom_garbage`]).
    dom_gc_mark: (usize, usize),
    /// An idle run could not go on with the collection in progress (see
    /// [`Page::collect_when_idle`]); until a task runs.
    gc_idle_stuck: bool,
    /// The collection of the next full [`Page::trim_memory`], run in steps
    /// ahead of it (see [`Page::collect_before_trim`]).
    trim_gc: TrimGc,
    watchdog: Option<Watchdog>,
    task_steps: Option<u64>,
    aborted_tasks: u32,
    trace: Option<TaskTrace>,
    slow: Option<SlowScriptNotice>,
    /// Workers and message channels of this page (see [`workers`]).
    agent: Rc<rustomium_bindings::workers::AgentContext>,
    /// Real time this page may still wait for its workers while running on
    /// virtual time ([`Page::run_virtual`]).
    agent_wait: Duration,
}

impl Page {
    /// Creates a page with an empty document, ready to [`Page::feed`].
    pub fn new(options: PageOptions) -> Page {
        Page::new_with(options, false)
    }

    /// A page whose runtime is a worker's: its realm gets the slim worker
    /// binding set (`rustomium_bindings::install_worker`).
    pub(crate) fn new_worker(options: PageOptions) -> Page {
        Page::new_with(options, true)
    }

    fn new_with(options: PageOptions, worker: bool) -> Page {
        install_engine_trace_hook();
        let mut builder = Runtime::builder().print(false);
        if !jit_enabled() {
            builder = builder.jit(false);
        }
        let mut rt = builder.build();
        let mut dom = Dom::new();
        let document = dom.create_document();
        if let Some(d) = dom.document_data_mut(document) {
            d.url = Some(options.url.as_str().into());
            d.scripting_enabled = options.scripting;
        }
        let mark = rt.vm_mut().root_stack_mark();
        let env = if worker {
            rustomium_bindings::install_worker(rt.vm_mut(), dom, &options.url)
        } else {
            rustomium_bindings::install(rt.vm_mut(), dom, &options.url)
        };
        rustomium_bindings::set_document(rt.vm_mut(), &env, document);
        // The installed interfaces, preludes and hooks are reachable from
        // the realm and the GC hooks; drop the install's temporaries.
        rt.vm_mut().truncate_roots(mark);
        env.state.borrow_mut().console_to_stderr = options.console_to_stderr;
        rustomium_bindings::view::set_view_host(&env, options.view.clone());
        // A touch screen exposes the `ontouch*` handlers (the preludes ran
        // before the host was known).
        if options
            .view
            .as_ref()
            .is_some_and(|v| v.max_touch_points() > 0)
        {
            let _ = rustomium_bindings::view::call_hook(rt.vm_mut(), "exposeTouch", &[]);
        }
        let shared = Shared::new(env.clone(), document, options);
        let weak = Rc::downgrade(&shared);
        rt.vm_mut().module_loader = Some(Box::new(
            move |referrer: &str, specifier: &str, kind: u8| match weak.upgrade() {
                Some(s) => s.load_module(referrer, specifier, module_type(kind)),
                None => Err("the page is gone".into()),
            },
        ));
        // (Workers fetch their modules when the VM asks for them: they have no
        // rendering to go on with, and the requests carry the worker's origin
        // and policy.)
        if !worker {
            let weak = Rc::downgrade(&shared);
            rt.vm_mut().import_gate = Some(Box::new(
                move |referrer: &str, specifier: &str, kind: u8, id: u64| {
                    weak.upgrade()
                        .is_some_and(|s| s.import_waits(referrer, specifier, module_type(kind), id))
                },
            ));
        }
        let hooks: Rc<dyn rustomium_bindings::ScriptHooks> =
            Rc::new(loader::PageHooks::new(&shared));
        *env.hooks.borrow_mut() = Some(hooks);
        let agent = rustomium_bindings::workers::attach(&env);
        agent.set_spawner(Some(workers::spawner()));
        Page {
            agent,
            agent_wait: workers::VIRTUAL_TIME_AGENT_WAIT,
            rt,
            env,
            shared,
            last_version: 0,
            tasks_since_gc: 0,
            dom_gc_mark: (0, 0),
            gc_idle_stuck: false,
            trim_gc: TrimGc::None,
            watchdog: None,
            task_steps: None,
            aborted_tasks: 0,
            trace: TaskTrace::from_env(),
            slow: None,
        }
    }

    /// The binding state (DOM arena, timers, console).
    pub fn env(&self) -> &Rc<Env> {
        &self.env
    }

    /// The document.
    pub fn document(&self) -> NodeId {
        self.shared.document
    }

    /// Estimates what the page's script heap holds (walks the heap; for
    /// diagnostics).
    pub fn memory_report(&self) -> JsMemoryReport {
        self.rt.vm().memory_report()
    }

    /// The JS runtime.
    pub fn runtime(&mut self) -> &mut Runtime {
        &mut self.rt
    }

    /// Sets the document's encoding (`document.characterSet`): the
    /// canonical name of the encoding its bytes are decoded with.
    pub fn set_encoding(&mut self, name: &'static str) {
        let mut dom = self.env.dom.borrow_mut();
        if let Some(d) = dom.document_data_mut(self.shared.document) {
            d.encoding = (name != "UTF-8").then_some(name);
        }
    }

    /// Runs `f` with the DOM and the document.
    pub fn with_dom<R>(&self, f: impl FnOnce(&Dom, NodeId) -> R) -> R {
        let dom = self.env.dom.borrow();
        f(&dom, self.shared.document)
    }

    /// Records the text of the stylesheet loaded for the `<link>` element
    /// `link` (`None`: it failed), which its CSSOM (`link.sheet.cssRules`)
    /// shows.
    pub fn set_link_sheet_text(&mut self, link: NodeId, text: Option<String>) {
        let mut dom = self.env.dom.borrow_mut();
        if dom.contains(link) {
            dom.set_link_sheet_text(link, text);
        }
    }

    /// Whether the DOM changed since the last call (for re-rendering).
    pub fn dom_version_changed(&mut self) -> bool {
        let v = self.env.dom.borrow().version();
        let changed = v != self.last_version;
        self.last_version = v;
        changed
    }

    /// Limits the interpreter steps of all further script execution
    /// (`None` = unlimited).
    pub fn set_step_limit(&mut self, steps: Option<u64>) {
        self.rt.set_step_limit(steps);
    }

    /// Whether execution was halted (step budget, heap limit, interrupt).
    pub fn is_halted(&self) -> bool {
        self.shared.halted()
    }

    /// A flag that stops the page for good when set (from any thread): the
    /// running script halts at its next safepoint, as for an exhausted step
    /// budget. Tools use it to bound a page's wall-clock time.
    pub fn interrupt_handle(&self) -> Arc<AtomicBool> {
        self.rt.interrupt_handle()
    }

    /// Whether this page's scripts may be compiled by the baseline JIT.
    pub fn jit_enabled(&self) -> bool {
        self.rt.jit_enabled()
    }

    /// Bounds every task (each entry point: parsing a chunk, a timer, an
    /// event, …) to `budget` of wall-clock time. A task over budget is
    /// stopped and reported to the console; the page keeps running (after
    /// repeated overruns its scripts are halted). `None` disables it.
    ///
    /// A budget also enables the slow-script notice set with
    /// [`Page::set_slow_script_notice`].
    pub fn set_time_budget(&mut self, budget: Option<Duration>) {
        // Profiling samples through the watchdog; without a budget it gets
        // an effectively unlimited one.
        let budget = budget.or_else(|| {
            self.trace
                .is_some_and(|t| t.profile)
                .then_some(Duration::from_secs(365 * 24 * 3600))
        });
        let sample = self
            .trace
            .filter(|t| t.profile)
            .map(|_| self.rt.vm_mut().enable_profiler());
        let notice = self.slow.clone();
        self.watchdog =
            budget.and_then(|b| Watchdog::start(b, notice, self.rt.interrupt_handle(), sample));
    }

    /// Reports tasks that run longer than the notice's `after` (but within
    /// the time budget) through its callback: `true` from a helper thread
    /// while the task still runs (the page's thread is busy), `false` when
    /// it ends; the embedder shows a non-blocking "page is slow" notice and
    /// may stop the task with the `stop` flag. Takes effect with the next
    /// [`Page::set_time_budget`].
    pub fn set_slow_script_notice(&mut self, notice: Option<SlowScriptNotice>) {
        self.slow = notice;
    }

    /// Bounds every task to `steps` interpreter steps, with the same
    /// recovery as [`Page::set_time_budget`] (`None` = unlimited).
    pub fn set_task_step_limit(&mut self, steps: Option<u64>) {
        self.task_steps = steps;
    }

    /// Limits the JS heap to `cells` live cells; exceeding it halts the
    /// page's scripts.
    pub fn set_heap_limit(&mut self, cells: Option<usize>) {
        self.rt.set_heap_limit(cells);
    }

    fn recoverable(&self) -> bool {
        self.watchdog.is_some() || self.task_steps.is_some()
    }

    fn guard(&mut self, f: impl FnOnce(&mut Vm, &Rc<Shared>) -> JsResult<()>) {
        if self.shared.halted() {
            return;
        }
        if let Some(steps) = self.task_steps {
            self.rt.set_step_limit(Some(steps));
        }
        if let Some(w) = &self.watchdog {
            w.arm();
        }
        let vm = self.rt.vm_mut();
        vm.reset_stack_base();
        vm.halt_location = None;
        // Every value the bindings keep past this call is traced by the GC
        // hooks (`rustomium_bindings::rt::gc::DomGc`) or held in the VM's
        // persistent roots, so the temporaries `f` created are dropped here;
        // otherwise they would stay rooted for the page's lifetime.
        let mark = vm.root_stack_mark();
        let started = self.trace.map(|_| Instant::now());
        // Whatever keeps the thread is a long task, not only the tasks of
        // the event loop (see `rustomium_bindings::timeline`).
        let begun = rustomium_bindings::dom::events::clock(vm);
        let r = f(vm, &self.shared).and_then(|()| {
            let end = rustomium_bindings::dom::events::clock(vm);
            rustomium_bindings::timeline::task_ran(vm, begun, end)
        });
        vm.truncate_roots(mark);
        if let Some(w) = &self.watchdog {
            w.disarm();
        }
        if let (Some(trace), Some(started)) = (self.trace, started) {
            self.report_task(trace, started.elapsed());
        }
        let Err(Throw::Halt(halt)) = r else {
            return;
        };
        self.rt.interrupt_handle().store(false, Ordering::Relaxed);
        match halt {
            Halt::StepLimit | Halt::Interrupted if self.recoverable() => {
                self.aborted_tasks += 1;
                // Long budgets (the slow-script notice is shown meanwhile)
                // give up sooner: every overrun froze the page that long.
                let max = if self
                    .watchdog
                    .as_ref()
                    .is_some_and(|w| w.budget >= LONG_BUDGET)
                {
                    MAX_ABORTED_LONG_TASKS
                } else {
                    MAX_ABORTED_TASKS
                };
                // Name the script (where it was stopped) so that slow-script
                // reports are actionable.
                let vm = self.rt.vm_mut();
                let at = vm
                    .halt_location
                    .take()
                    .or_else(|| (!vm.script_path.is_empty()).then(|| vm.script_path.clone()));
                let what = match &at {
                    Some(at) => format!("A script ran too long and was stopped (at {at})"),
                    None => "A script ran too long and was stopped".to_owned(),
                };
                let text = if self.aborted_tasks >= max {
                    self.shared.set_halted();
                    format!("{what}; scripts on this page are now disabled.")
                } else {
                    format!("{what}.")
                };
                self.console_error(&text);
            }
            Halt::HeapLimit => {
                self.shared.set_halted();
                self.console_error("The page ran out of script memory; scripts are now disabled.");
            }
            _ => self.shared.set_halted(),
        }
    }

    /// Prints a long task (and its profile) for [`TaskTrace`].
    fn report_task(&mut self, trace: TaskTrace, took: Duration) {
        let (mut samples, (gc_count, gc_nanos)) = if trace.profile {
            self.rt.vm_mut().take_profile()
        } else {
            Default::default()
        };
        let mut throws = if trace.profile {
            self.rt.vm_mut().take_profile_throws()
        } else {
            Vec::new()
        };
        if took < trace.threshold {
            return;
        }
        throws.sort_by_key(|t| std::cmp::Reverse(t.1));
        for (t, n) in throws.iter().take(10) {
            eprintln!("rustomium-script:   threw {n}x {t}");
        }
        eprintln!(
            "rustomium-script: task took {} ms ({} GCs, {} ms GC)",
            took.as_millis(),
            gc_count,
            gc_nanos / 1_000_000
        );
        if samples.is_empty() {
            return;
        }
        let total: u64 = samples.iter().map(|s| s.1).sum();
        // Self time by innermost frame, then the hottest whole stacks.
        let mut leaf: std::collections::HashMap<&str, u64> = std::collections::HashMap::new();
        for (stack, n) in &samples {
            let top = stack.rsplit(';').next().unwrap_or("");
            *leaf.entry(top).or_insert(0) += n;
        }
        let mut leaf: Vec<_> = leaf.into_iter().collect();
        leaf.sort_by_key(|t| std::cmp::Reverse(t.1));
        for (f, n) in leaf.iter().take(15) {
            eprintln!(
                "rustomium-script:   self {:5.1}% {f}",
                *n as f64 * 100.0 / total as f64
            );
        }
        samples.sort_by_key(|t| std::cmp::Reverse(t.1));
        if trace.full {
            for (stack, n) in &samples {
                eprintln!("rustomium-script:   folded {n} {stack}");
            }
        }
        for (stack, n) in samples.iter().take(8) {
            let tail: Vec<&str> = stack.rsplit(';').take(8).collect();
            eprintln!(
                "rustomium-script:   stack {:5.1}% {}",
                *n as f64 * 100.0 / total as f64,
                tail.join(" <- ")
            );
        }
    }

    /// Reports an error to the page's console.
    pub fn console_error(&mut self, text: &str) {
        let vm = self.rt.vm_mut();
        rustomium_bindings::dom::window::console_message(vm, "error", text);
    }

    /// Pushes a chunk of the document's markup and parses (running scripts)
    /// as far as possible.
    pub fn feed(&mut self, chunk: &str) {
        let mut span =
            rustomium_base::trace::span(rustomium_base::trace::Category::Js, "Parse HTML");
        span.arg("bytes", chunk.len());
        self.guard(|vm, s| loader::feed(vm, s, chunk));
    }

    /// Signals the end of the markup; parsing completes once pending
    /// parser-blocking scripts have been delivered.
    pub fn finish(&mut self) {
        self.guard(loader::finish);
    }

    /// Parses a whole document and runs the event loop until idle (virtual
    /// time: timers fire immediately in order, up to `max_virtual_ms`).
    pub fn load(&mut self, html: &str, max_virtual_ms: f64) {
        self.feed(html);
        self.finish();
        self.run_virtual(max_virtual_ms);
    }

    /// Loads an XML document (`application/xhtml+xml`, `image/svg+xml`,
    /// `application/xml`), runs its scripts in document order and the event
    /// loop until idle (virtual time up to `max_virtual_ms`).
    pub fn load_xml(&mut self, source: &str, content_type: &str, max_virtual_ms: f64) {
        self.guard(|vm, s| loader::load_xml(vm, s, source, content_type));
        self.run_virtual(max_virtual_ms);
    }

    /// Delivers the body of a pending fetch.
    pub fn fetch_complete(&mut self, id: FetchId, body: Option<String>) {
        self.guard(|vm, s| loader::fetch_complete(vm, s, id, body));
    }

    /// The navigation that made the top-level document (before its scripts
    /// run): `performance` counts from its start.
    pub fn set_navigation(&mut self, navigation: &rustomium_bindings::loadtiming::Navigation) {
        use rustomium_bindings::loadtiming;
        if let Some(realm) = loadtiming::realm_of(self.env(), None) {
            self.with_vm(|vm| loadtiming::navigated(vm, realm, navigation));
        }
    }

    /// The response of the top-level document is complete.
    pub fn navigation_ended(&mut self, timing: &rustomium_base::load_timing::LoadTiming) {
        use rustomium_bindings::loadtiming;
        if let Some(realm) = loadtiming::realm_of(self.env(), None) {
            self.with_vm(|vm| loadtiming::navigation_ended(vm, realm, timing));
        }
    }

    /// When the steps of a script or frame fetch happened; its result
    /// ([`Page::fetch_complete`], [`Page::frame_complete`]) follows.
    pub fn fetch_timed(
        &mut self,
        id: FetchId,
        timing: Box<rustomium_base::load_timing::LoadTiming>,
    ) {
        self.shared.fetch_timed(id, timing);
    }

    /// A style sheet of the document `doc` arrived, with this timing.
    pub fn sheet_timed(&mut self, doc: NodeId, timing: &rustomium_base::load_timing::LoadTiming) {
        use rustomium_bindings::loadtiming;
        if let Some(realm) = loadtiming::realm_of(self.env(), Some(doc)) {
            loadtiming::sheet_timed(self.env(), realm, timing);
        }
    }

    /// Queues a Resource Timing entry of the document `doc` (`None`: the
    /// top-level one) for a resource that the embedder loaded.
    pub fn resource_timed(
        &mut self,
        doc: Option<NodeId>,
        initiator: &'static str,
        blocking: bool,
        timing: rustomium_base::load_timing::LoadTiming,
    ) {
        use rustomium_bindings::loadtiming;
        if let Some(realm) = loadtiming::realm_of(self.env(), doc) {
            loadtiming::queue_resource(self.env(), realm, initiator, blocking, timing, None);
        }
    }

    /// Delivers a frame document requested with [`Host::fetch_frame`]
    /// (see [`FrameDocument`]), or `None` if it failed. Returns whether a
    /// [`FrameContent::Download`] may start.
    pub fn frame_complete(&mut self, id: FetchId, result: Option<FrameDocument>) -> bool {
        let mut downloads = false;
        self.guard(|vm, s| {
            downloads = loader::frame_complete(vm, s, id, result)?;
            Ok(())
        });
        downloads
    }

    /// The form submission to a frame requested with
    /// [`Host::fetch_frame_with`] was redirected to `url`, of another site:
    /// it goes on there, with its body if `keeps_body`.
    pub fn frame_redirected(&mut self, id: FetchId, url: &str, keeps_body: bool) {
        self.guard(|vm, s| loader::frame_redirected(vm, s, id, url, keeps_body));
    }

    /// The host's clock (ms) starts: it was `now` at `at`. What was read
    /// of the clock before (while the window was made) counted from then:
    /// the time origins move, so that they stay the same Unix time.
    pub fn start_clock(&mut self, now: f64, at: std::time::Instant) {
        let unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
        let mut st = self.env.state.borrow_mut();
        let zero = unix - at.elapsed().as_secs_f64() * 1000.0 - now;
        if let Some(old) = st.clock_unix_zero.replace(zero) {
            for origin in st.time_origins.values_mut() {
                *origin = ((*origin + old - zero) * 10.0).floor() * 0.1;
            }
        }
        (st.now, st.now_offset, st.now_set_at) = (now, now, Some(at));
    }

    /// Sets the host clock (ms; monotonic).
    pub fn set_time(&mut self, now: f64) {
        self.set_time_at(now, std::time::Instant::now());
    }

    /// [`Page::set_time`] for a time that was read at `at`.
    pub fn set_time_at(&mut self, now: f64, at: std::time::Instant) {
        let mut st = self.env.state.borrow_mut();
        if now >= st.now {
            // The high-resolution clock runs in real time from here (it
            // stays monotonic by itself, see `events::now`).
            st.now = now;
            st.now_set_at = Some(at);
            // The first host time fixes where the clock's zero is in Unix
            // time (`performance.timeOrigin`).
            if st.clock_unix_zero.is_none() {
                let unix = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
                st.clock_unix_zero = Some(unix - now);
            }
        }
    }

    /// Lets timers count from when they are set, in real time (see
    /// `LoopState::real_time_timers`).
    pub fn use_real_time_timers(&mut self) {
        self.env.state.borrow_mut().real_time_timers = true;
    }

    /// The current clock value.
    pub fn time(&self) -> f64 {
        self.env.state.borrow().now
    }

    /// When the next timer is due, if any.
    pub fn next_timer_due(&self) -> Option<f64> {
        let st = self.env.state.borrow();
        let align = st.timer_alignment;
        st.timers
            .iter()
            .map(|t| t.run_at(align))
            .min_by(f64::total_cmp)
    }

    /// The page was hidden (`true`: its tab is in the background, its
    /// window minimized) or shown again. Queues the task that updates
    /// `document.visibilityState` and fires `visibilitychange` (HTML
    /// "update the visibility state"), and aligns `setTimeout` /
    /// `setInterval` timers to [`HIDDEN_TIMER_ALIGNMENT_MS`] wake-ups while
    /// hidden. The embedder stops running `requestAnimationFrame`
    /// callbacks and rendering while the page is hidden.
    pub fn set_hidden(&mut self, hidden: bool) {
        self.env.state.borrow_mut().timer_alignment = if hidden {
            HIDDEN_TIMER_ALIGNMENT_MS
        } else {
            0.0
        };
        self.guard(|vm, _| {
            rustomium_bindings::view::set_page_hidden(vm, hidden);
            Ok(())
        });
    }

    /// Starts the page hidden (before its documents run scripts): sets the
    /// visibility state and timer alignment of [`Page::set_hidden`]
    /// without firing `visibilitychange` (HTML: a new document takes its
    /// navigable's system visibility state).
    pub fn start_hidden(&mut self) {
        let mut st = self.env.state.borrow_mut();
        st.hidden = true;
        st.timer_alignment = HIDDEN_TIMER_ALIGNMENT_MS;
    }

    /// Whether the page's documents are hidden (`document.hidden` of the
    /// top-level document).
    pub fn is_hidden(&self) -> bool {
        self.env.state.borrow().hidden
    }

    /// Whether `requestAnimationFrame` callbacks are waiting for the next
    /// frame.
    pub fn has_animation_frame_callbacks(&self) -> bool {
        !self.env.state.borrow().animation_frame_callbacks.is_empty()
    }

    /// Whether tasks are queued (not counting timers), FinalizationRegistry
    /// cleanups included.
    pub fn has_tasks(&self) -> bool {
        self.has_own_tasks() || self.gc_wants_idle_time()
    }

    /// [`Page::has_tasks`] without the collector's idle work.
    fn has_own_tasks(&self) -> bool {
        self.shared.has_tasks()
            || self.agent.inbox.has_messages()
            || self.rt.vm().pending_finalization_cleanups() > 0
    }

    /// Whether a collection in progress has work for an idle run (see
    /// [`Page::collect_when_idle`]): it counts as a task, so that the
    /// embedder comes back for it.
    fn gc_wants_idle_time(&self) -> bool {
        let vm = self.rt.vm();
        !self.gc_idle_stuck && (vm.gc_idle_work() || vm.gc_marking_done())
    }

    /// Tells whether no content of the page was painted yet although the
    /// embedder means to: what follows the parser (deferred scripts,
    /// `DOMContentLoaded`) then runs in tasks of its own, one per script, so
    /// that a frame may come between them, and [`Page::run_for_unless`]
    /// returns after a task from `frame_at` on, when the next one is due.
    pub fn set_unpainted(&mut self, frame_at: Option<std::time::Instant>) {
        self.shared.set_unpainted(frame_at);
    }

    /// Whether content of the page was painted (its first contentful paint
    /// was; see [`Page::update_timeline`]).
    pub fn painted_content(&self) -> bool {
        rustomium_bindings::timeline::painted_content(&self.env, self.shared.document)
    }

    /// Runs queued tasks and due timers (with a microtask checkpoint after
    /// each) until there is nothing runnable at the current time.
    pub fn run_until_idle(&mut self) {
        self.run_tasks(None);
    }

    /// Runs ready tasks like [`Page::run_until_idle`], but returns once
    /// `budget` has elapsed even if more are ready. A page that keeps
    /// queueing tasks (a `postMessage` loop, a scheduler yielding through
    /// `MessageChannel`) never goes idle: the embedder must get back to
    /// rendering and input between tasks, as browsers do. Returns whether
    /// tasks are still waiting.
    pub fn run_for(&mut self, budget: std::time::Duration) -> bool {
        self.run_for_unless(budget, &|| false)
    }

    /// [`Page::run_for`] that also returns between two tasks once
    /// `interrupt` says so (user input arrived: input tasks go before the
    /// page's other tasks, as in browsers' schedulers).
    pub fn run_for_unless(
        &mut self,
        budget: std::time::Duration,
        interrupt: &dyn Fn() -> bool,
    ) -> bool {
        self.run_tasks_unless(Some(std::time::Instant::now() + budget), interrupt);
        !self.shared.halted() && self.has_tasks()
    }

    fn run_tasks(&mut self, deadline: Option<std::time::Instant>) {
        self.run_tasks_unless(deadline, &|| false);
    }

    fn run_tasks_unless(
        &mut self,
        deadline: Option<std::time::Instant>,
        interrupt: &dyn Fn() -> bool,
    ) {
        loop {
            if self.shared.halted() {
                return;
            }
            if deadline.is_some_and(|d| std::time::Instant::now() >= d) || interrupt() {
                return;
            }
            // A worker that called `close()` runs no further tasks (HTML
            // "close a worker": its queued tasks are discarded).
            if self.agent.is_closing() {
                return;
            }
            let mut ran = false;
            self.guard(|vm, s| {
                let outermost = rustomium_bindings::timeline::begin_task(vm);
                let r = loader::run_one_task(vm, s);
                ran = matches!(r, Ok(true));
                rustomium_bindings::timeline::end_task(vm, outermost)?;
                r.map(|_| ())
            });
            if !ran {
                self.collect_when_idle(deadline, interrupt);
                break;
            }
            self.gc_idle_stuck = false;
            self.tasks_since_gc += 1;
            if self.rt.vm().gc_marking() {
                // The marking ends here, between two tasks, once it is
                // done (and DOM collections wait for it: they would end
                // it in one pause wherever it is). Also one the engine
                // started by itself inside a task: left alone it ends
                // inside a later task, where it frees no node.
                self.rt.vm_mut().start_full_collection();
                self.end_marking_if_done();
            } else if self.tasks_since_gc >= GC_TASKS && self.periodic_gc_due() {
                self.collect_garbage_in_steps("tasks");
            } else if self.dom_gc_due() {
                self.collect_dom_garbage();
            }
            // (After a task only: the collector's idle work goes on.)
            if deadline.is_some() && self.shared.first_frame_due() {
                return;
            }
        }
    }

    /// Ends the incremental marking in progress if it has nothing left to
    /// trace: its last pause is short, and here, between two tasks, it
    /// also reclaims DOM nodes.
    fn end_marking_if_done(&mut self) {
        if self.rt.vm().gc_marking_done() {
            self.rt.vm_mut().note_gc_reason("marked");
            self.collect_garbage_once();
        }
    }

    /// The full collection that is due between two tasks: on a large heap
    /// only its first pause (`Vm::start_full_collection`). The marking
    /// then runs in steps while the page's scripts run and while the page
    /// is idle ([`Page::collect_when_idle`]), and ends between two later
    /// tasks ([`Page::end_marking_if_done`]), where it reclaims DOM nodes
    /// like [`Page::collect_garbage`]; if the scripts allocate too much
    /// first, the engine ends it inside a task, without the nodes (those
    /// wait for the next collection, as after any collection the engine
    /// runs by itself). A small heap is collected at once.
    fn collect_garbage_in_steps(&mut self, reason: &'static str) {
        let vm = self.rt.vm_mut();
        vm.note_gc_reason(reason);
        if vm.start_full_collection() {
            self.tasks_since_gc = 0;
        } else {
            self.collect_garbage_once();
        }
    }

    /// Nothing is runnable: the collection in progress, if any, gets the
    /// time. With a `deadline` (an embedder that comes back, see
    /// [`Page::has_tasks`]) a slice of it: steps of the marking, its last
    /// pause when it is done, steps of the lazy sweep; without one, the
    /// marking is ended and the sweep finished at once.
    fn collect_when_idle(
        &mut self,
        deadline: Option<std::time::Instant>,
        interrupt: &dyn Fn() -> bool,
    ) {
        if !self.gc_wants_idle_time() {
            return;
        }
        let Some(deadline) = deadline else {
            if self.rt.vm().gc_marking() {
                self.rt.vm_mut().note_gc_reason("idle");
                self.collect_garbage_once();
            }
            let far = std::time::Instant::now() + Duration::from_secs(3600);
            self.rt.vm_mut().gc_idle_step(far);
            self.gc_idle_stuck = self.gc_wants_idle_time();
            return;
        };
        if interrupt() {
            return;
        }
        let end = deadline.min(std::time::Instant::now() + GC_IDLE_SLICE);
        loop {
            let vm = self.rt.vm_mut();
            let step_end = end.min(std::time::Instant::now() + GC_IDLE_STEP);
            let more = vm.gc_idle_step(step_end);
            if vm.gc_marking_done() {
                self.rt.vm_mut().note_gc_reason("marked_idle");
                self.collect_garbage_once();
                if self.rt.vm().gc_marking() {
                    // It cannot end now (a parser is active): later.
                    self.gc_idle_stuck = true;
                    return;
                }
            } else if !more {
                return;
            }
            if std::time::Instant::now() >= end || interrupt() || self.has_own_tasks() {
                return;
            }
        }
    }

    /// Runs the event loop with virtual time: whenever idle, the clock
    /// jumps to the next timer, until nothing is pending or the clock
    /// passes `max_ms`.
    pub fn run_virtual(&mut self, max_ms: f64) {
        loop {
            self.run_until_idle();
            if self.shared.halted() {
                return;
            }
            // Workers run on real threads: wait for them before the
            // virtual clock moves on.
            if self.wait_for_agents() {
                continue;
            }
            match self.next_timer_due() {
                Some(t) if t <= max_ms => self.set_time(t),
                _ => return,
            }
        }
    }

    /// Runs the `requestAnimationFrame` callbacks registered so far.
    pub fn run_animation_frame(&mut self, now: f64) {
        self.set_time(now);
        self.guard(|vm, s| {
            let outermost = rustomium_bindings::timeline::begin_task(vm);
            let r = loader::run_animation_frame(vm, s, now);
            rustomium_bindings::timeline::end_task(vm, outermost)?;
            r
        });
        if self.rt.vm().gc_marking() {
            self.end_marking_if_done();
        } else if self.dom_gc_due() {
            self.collect_dom_garbage();
        }
    }

    /// Evaluates a classic script in the page's global scope (like an inline
    /// script after parsing), followed by a microtask checkpoint. Returns the
    /// thrown value's description on error.
    pub fn eval(&mut self, source: &str) -> Result<(), String> {
        let mut out = Ok(());
        self.guard(|vm, s| {
            out = loader::eval_global(vm, s, source, "eval")?;
            Ok(())
        });
        out
    }

    /// Runs a DevTools `Runtime` command (`params` and the result are JSON;
    /// see `rustomium_bindings::inspector`) as a task, followed by a
    /// microtask checkpoint. `None`: the reply comes later, from
    /// [`Page::devtools_take_out`].
    pub fn devtools_command(
        &mut self,
        request: u64,
        method: &str,
        params: &str,
    ) -> Option<Result<String, (i64, String)>> {
        let Some(params) = rustomium_bindings::inspector::parse(params) else {
            return Some(Err((-32602, "Invalid parameters".into())));
        };
        let mut out = Some(Err((-32000, "Execution was terminated".to_owned())));
        self.guard(|vm, s| {
            let r = rustomium_bindings::inspector::command(vm, request, method, &params)?;
            out = r.map(|r| r.map(|v| v.to_string()));
            loader::microtask_checkpoint(vm, s)
        });
        out
    }

    /// Runs `f` with the VM as a DevTools task (step limits and watchdog
    /// apply; temporaries are unrooted afterwards). `None` if the page's
    /// scripts are halted or `f` was stopped.
    pub fn devtools_task<R>(
        &mut self,
        f: impl FnOnce(&mut Vm) -> Result<R, oxide_js::vm::Throw>,
    ) -> Option<R> {
        let mut out = None;
        self.guard(|vm, _| {
            out = Some(f(vm)?);
            Ok(())
        });
        out
    }

    /// Turns DevTools reporting (console calls, exceptions) on for the
    /// execution context `context`, or off.
    pub fn devtools_enable(&mut self, context: Option<u64>) {
        rustomium_bindings::inspector::set_enabled(self.rt.vm_mut(), context);
    }

    /// DevTools events (method, JSON params) and late replies (request,
    /// JSON result) produced since the last call.
    #[allow(clippy::type_complexity)]
    pub fn devtools_take_out(
        &mut self,
    ) -> (
        Vec<(String, String)>,
        Vec<(u64, Result<String, (i64, String)>)>,
    ) {
        let (events, replies) = rustomium_bindings::inspector::take_out(self.rt.vm_mut());
        (
            events
                .into_iter()
                .map(|(m, p)| (m, p.to_string()))
                .collect(),
            replies
                .into_iter()
                .map(|(id, r)| (id, r.map(|v| v.to_string())))
                .collect(),
        )
    }

    /// Calls a JS function value with arguments (e.g. from the embedder).
    /// `f` must be kept alive by the caller (rooted, or reachable from the
    /// page). The result is not rooted: use it before the next call into
    /// the page.
    pub fn call(&mut self, f: &Value, args: &[Value]) -> Option<Value> {
        let mut out = None;
        self.guard(|vm, s| {
            match vm.call(f, Value::Undefined, args) {
                Ok(v) => out = Some(v),
                Err(t) => rustomium_bindings::dom::events::report_exception(vm, t)?,
            }
            loader::microtask_checkpoint(vm, s)
        });
        out
    }

    /// Delivers the response (or network error) of a `fetch()` / XHR
    /// request started through [`ViewHost::net_request`]; it is handled as
    /// a task.
    pub fn net_response(&mut self, id: u64, result: Result<NetResponse, String>) {
        self.shared.queue_net_response(id, result);
    }

    /// While set, the window `load` event waits (the embedder's images and
    /// stylesheets are still loading).
    pub fn set_load_delayed(&mut self, delayed: bool) {
        self.shared.set_load_delayed(delayed);
    }

    /// Makes frame documents' `load` events wait for their subresources:
    /// `discovered` are the documents the embedder looked for
    /// subresources in, `pending` those with subresources still loading.
    /// Until the first call, a frame document's `load` fires right after
    /// its `DOMContentLoaded`.
    pub fn set_frame_load_gate(&mut self, discovered: Vec<NodeId>, pending: Vec<NodeId>) {
        self.shared.set_frame_load_gate(discovered, pending);
    }

    /// When a frame document's `load` waiting for its subresources fires
    /// anyway, if one waits.
    pub fn frame_load_deadline(&self) -> Option<std::time::Instant> {
        self.shared.frame_load_deadline()
    }

    /// Whether the window `load` event waits for nothing but frames.
    pub fn waits_for_frames(&self) -> bool {
        self.shared.waits_for_frames()
    }

    /// The load was stopped: no `load` event waits for frames in other
    /// processes any more, or for scripts to close a frame's document.
    pub fn stop_waiting(&mut self) {
        self.shared.stop_waiting();
    }

    /// Whether the window `load` event has fired.
    pub fn load_fired(&self) -> bool {
        self.shared.load_fired()
    }

    /// The document URL (changes with `history.pushState`).
    pub fn url(&self) -> String {
        self.env.url.borrow().clone()
    }

    /// Dispatches a trusted input event (`MouseEvent`, `PointerEvent`,
    /// `WheelEvent`, `KeyboardEvent` or `Event`, chosen by `type_`) at
    /// `target` with the given init dictionary members, followed by a
    /// microtask checkpoint. Returns `false` if the event was canceled
    /// (`preventDefault()`).
    pub fn dispatch_input(
        &mut self,
        target: NodeId,
        type_: &str,
        init: &[(&str, InitValue)],
    ) -> bool {
        let _span =
            rustomium_base::trace::span_with(rustomium_base::trace::Category::Input, || {
                format!("Dispatch {type_}")
            });
        let mut result = true;
        self.guard(|vm, s| {
            if !s.env.dom.borrow().contains(target) {
                return Ok(());
            }
            let o = vm.new_object();
            vm.root(&Value::Object(o));
            for (k, v) in init {
                let v = match v {
                    InitValue::Number(n) => Value::Number(*n),
                    InitValue::Bool(b) => Value::Bool(*b),
                    InitValue::Str(t) => Value::str(t),
                    InitValue::Node(Some(n)) if s.env.dom.borrow().contains(*n) => {
                        rustomium_bindings::wrap(vm, *n)
                    }
                    InitValue::Node(_) => Value::Null,
                    InitValue::Bytes(b) => rustomium_bindings::new_array_buffer(vm, b.clone()),
                };
                vm.define_value(o, PropertyKey::from(*k), v, oxide_js::vm::shape::attrs::WEC);
            }
            let t = rustomium_bindings::wrap(vm, target);
            let r = rustomium_bindings::view::call_hook(
                vm,
                "dispatchInput",
                &[Value::str(type_), t, Value::Object(o)],
            )?;
            if let Some(v) = r {
                result = v.to_boolean();
            }
            loader::microtask_checkpoint(vm, s)
        });
        result
    }

    /// Runs Pointer Events' "process pending pointer capture" steps for
    /// the mouse pointer before a pointer event with the init members
    /// `init` (firing `lostpointercapture` / `gotpointercapture`), after
    /// the implicit release of capture first when `release` (right after
    /// `pointerup` or `pointercancel`), followed by a microtask
    /// checkpoint. Returns the element that captures the pointer: the
    /// target of its pointer events instead of the hit-test result.
    pub fn process_pointer_capture(
        &mut self,
        init: &[(&str, InitValue)],
        release: bool,
    ) -> Option<NodeId> {
        let mut result = None;
        self.guard(|vm, s| {
            let o = vm.new_object();
            vm.root(&Value::Object(o));
            for (k, v) in init {
                let v = match v {
                    InitValue::Number(n) => Value::Number(*n),
                    InitValue::Bool(b) => Value::Bool(*b),
                    InitValue::Str(t) => Value::str(t),
                    InitValue::Node(Some(n)) if s.env.dom.borrow().contains(*n) => {
                        rustomium_bindings::wrap(vm, *n)
                    }
                    InitValue::Node(_) => Value::Null,
                    InitValue::Bytes(b) => rustomium_bindings::new_array_buffer(vm, b.clone()),
                };
                vm.define_value(o, PropertyKey::from(*k), v, oxide_js::vm::shape::attrs::WEC);
            }
            let r = rustomium_bindings::view::call_hook(
                vm,
                "processPointerCapture",
                &[Value::Object(o), Value::Bool(release)],
            )?;
            result = r.and_then(|v| rustomium_bindings::rt::wrap::node_of_value(vm, &v));
            loader::microtask_checkpoint(vm, s)
        });
        result.filter(|&n| {
            let dom = self.env.dom.borrow();
            dom.contains(n) && dom.is_connected(n)
        })
    }

    /// Calls a hook of the script preludes (`editInput`,
    /// `clipboardAction`, `lightDismiss`, `escape`, …) with the given
    /// arguments, followed by a microtask checkpoint. Returns the hook's
    /// result as a boolean (`None` if it is missing or threw).
    /// Whether an event of type `type_` fired at `node` could reach a
    /// listener (see [`rustomium_bindings::dom::events::may_reach_listener`]).
    pub fn may_reach_listener(&self, node: NodeId, type_: &str) -> bool {
        rustomium_bindings::dom::events::may_reach_listener(self.rt.vm(), node, type_)
    }

    /// The targets of `wheel` listeners that may cancel the event
    /// (see [`rustomium_bindings::dom::events::blocking_wheel_targets`]):
    /// whether a window has one, and the nodes.
    pub fn blocking_wheel_targets(&self) -> (bool, Vec<NodeId>) {
        rustomium_bindings::dom::events::blocking_wheel_targets(self.rt.vm())
    }

    pub fn call_hook(&mut self, name: &str, args: &[InitValue]) -> Option<bool> {
        let mut result = None;
        let name = name.to_owned();
        self.guard(|vm, s| {
            let mut values = Vec::new();
            for a in args {
                let v = match a {
                    InitValue::Number(n) => Value::Number(*n),
                    InitValue::Bool(b) => Value::Bool(*b),
                    InitValue::Str(t) => Value::str(t),
                    InitValue::Node(Some(n)) if s.env.dom.borrow().contains(*n) => {
                        rustomium_bindings::wrap(vm, *n)
                    }
                    InitValue::Node(_) => Value::Null,
                    InitValue::Bytes(b) => rustomium_bindings::new_array_buffer(vm, b.clone()),
                };
                vm.root(&v);
                values.push(v);
            }
            let r = rustomium_bindings::view::call_hook(vm, &name, &values)?;
            result = r.map(|v| v.to_boolean());
            loader::microtask_checkpoint(vm, s)
        });
        result
    }

    /// Whether the embedder shows videos in windows of their own
    /// (Picture-in-Picture).
    pub fn allow_video_windows(&mut self, allow: bool) {
        self.env().state.borrow_mut().video_windows = allow;
    }

    /// The embedder has a colour picker and knows when the user is idle:
    /// offers `EyeDropper` and `IdleDetector`.
    pub fn allow_desktop(&mut self) {
        self.guard(|vm, _| {
            rustomium_bindings::desktop::allow(vm);
            Ok(())
        });
    }

    /// The embedder can speak: offers speech synthesis.
    pub fn allow_speech(&mut self) {
        self.guard(|vm, _| {
            rustomium_bindings::speech::allow(vm);
            Ok(())
        });
    }

    /// Installs the host bridge (`rustomium_bindings::host_bridge`) under
    /// the global `global` (e.g. `"rustomium"`) in the main window realm.
    /// Call it before feeding markup, so page scripts see it from the
    /// start. Calls go to [`ViewHost::host_call`]; answers come back
    /// through [`Page::call_hook`] (`hostReply`, `hostMessage`, `hostEval`).
    pub fn install_host_bridge(&mut self, global: &str) {
        let global = global.to_owned();
        self.guard(|vm, _| {
            rustomium_bindings::host_bridge::install_host_bridge(vm, &global);
            Ok(())
        });
    }

    /// Delivers the answer to a `navigator.clipboard.read()` /
    /// `readText()` request (`None`: denied).
    pub fn deliver_clipboard(
        &mut self,
        id: u64,
        data: Option<rustomium_bindings::editing::ClipboardData>,
    ) {
        self.guard(|vm, s| {
            rustomium_bindings::editing::deliver_clipboard(vm, id, data.as_ref());
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// Delivers the browser's answer to a page request (file chooser,
    /// permission prompt, fullscreen; see `rustomium_bindings::browser`),
    /// or with `id` 0 an event the browser started.
    pub fn deliver_browser_reply(
        &mut self,
        id: u64,
        reply: rustomium_bindings::browser::BrowserReply,
    ) {
        let mut reply = Some(reply);
        self.guard(|vm, s| {
            if let Some(r) = reply.take() {
                rustomium_bindings::browser::deliver_browser_reply(vm, id, r);
            }
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// Delivers a media player's event to media element `element` (a
    /// renderer-wide id, see `rustomium_bindings::media`).
    pub fn deliver_media_event(
        &mut self,
        element: u64,
        load: u64,
        event: rustomium_bindings::media::PlayerEvent,
    ) {
        let mut event = Some(event);
        self.guard(|vm, s| {
            if let Some(e) = event.take() {
                rustomium_bindings::media::deliver(vm, element, load, e);
            }
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// An action on the UA controls of media element `el` (`<audio
    /// controls>`).
    pub fn media_control(&mut self, el: NodeId, action: rustomium_bindings::media::MediaControl) {
        self.guard(|vm, s| {
            rustomium_bindings::media::control(vm, el, action);
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// Media element `element`'s player is now `key` (0: none): a
    /// `<video>` paints that player's frames.
    pub fn media_player(&mut self, element: u64, key: u64) {
        self.guard(|vm, _| {
            rustomium_bindings::media::set_player(vm, element, key);
            Ok(())
        });
    }

    /// The videos that play only while they are on screen (see
    /// [`Self::videos_visible`]).
    pub fn videos_to_watch(&self) -> Vec<NodeId> {
        rustomium_bindings::media::videos_to_watch(&self.env)
    }

    /// Which of the watched videos are on screen now.
    pub fn videos_visible(&mut self, videos: &[(NodeId, bool)]) {
        self.guard(|vm, s| {
            rustomium_bindings::media::videos_visible(vm, videos);
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// The players of these media elements are gone (the media process
    /// ended, or no player could be created).
    pub fn media_players_lost(&mut self, elements: &[u64]) {
        self.guard(|vm, s| {
            rustomium_bindings::media::players_lost(vm, elements);
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// The browser gave the media elements `elements` no player: they fail
    /// like unsupported media (`MEDIA_ERR_SRC_NOT_SUPPORTED`).
    pub fn media_players_refused(&mut self, elements: &[u64]) {
        self.guard(|vm, s| {
            rustomium_bindings::media::players_refused(vm, elements);
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// Navigates the nested browsing context of the frame element `frame`
    /// to `url` (relative to the frame's document), e.g. for a link inside
    /// the frame or one whose `target` names it.
    pub fn navigate_frame(&mut self, frame: NodeId, url: &str) {
        let url = url.to_owned();
        self.guard(|vm, s| {
            rustomium_bindings::frames::navigate_frame_to(vm, frame, &url);
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// The user followed the link at or around `node` (a trusted click) in
    /// the current tab, or in the frame element `frame` its `target` names:
    /// frames navigate here, and the top-level window's Navigation API sees
    /// the navigation first (see
    /// [`rustomium_bindings::navigation::follow_link`]). Returns the URL
    /// the embedder should load in the tab, if any.
    pub fn follow_link(&mut self, node: NodeId, frame: Option<NodeId>) -> Option<String> {
        let mut out = None;
        self.guard(|vm, s| {
            out = rustomium_bindings::navigation::follow_link(vm, node, frame);
            loader::microtask_checkpoint(vm, s)
        });
        out
    }

    /// Runs `f` (an out-of-process iframe event, see
    /// [`rustomium_bindings::oopif`]) as a task: under the task budget,
    /// with a microtask checkpoint after it.
    pub fn oopif_task(&mut self, f: impl FnOnce(&mut Vm)) {
        self.guard(|vm, s| {
            f(vm);
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// The browser navigated to a fragment of this document: updates
    /// `location` and queues `hashchange`. `replace`: the current history
    /// entry goes.
    pub fn navigate_fragment(&mut self, url: &str, replace: bool) {
        self.guard(|vm, s| {
            rustomium_bindings::dom::window::navigate_fragment(vm, url, replace);
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// Whether the page listens to `beforeunload`.
    pub fn listens_before_unload(&mut self) -> bool {
        rustomium_bindings::unload::listens_before_unload(self.rt.vm_mut())
    }

    /// The page is about to be left: fires `beforeunload`; whether the page
    /// wants the user asked.
    pub fn before_unload(&mut self) -> bool {
        let mut ask = false;
        self.guard(|vm, s| {
            ask = rustomium_bindings::unload::before_unload(vm);
            loader::microtask_checkpoint(vm, s)
        });
        ask
    }

    /// The page is left: fires `pagehide`, `visibilitychange` and `unload`.
    pub fn unload(&mut self) {
        self.guard(|vm, s| {
            rustomium_bindings::unload::unload(vm);
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// Why the page cannot be kept when it is left, if it cannot (see
    /// [`rustomium_bindings::bfcache`]).
    pub fn cache_blocker(&mut self) -> Option<&'static str> {
        if self.shared.halted() {
            return Some("a stopped script");
        }
        rustomium_bindings::bfcache::blocker(self.rt.vm_mut())
    }

    /// The page is left and kept: fires `pagehide` and `visibilitychange`.
    /// It must not run again before [`Page::show`].
    pub fn hide(&mut self) {
        self.guard(|vm, s| {
            rustomium_bindings::unload::hide(vm);
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// The page is back after `away` ms, in a tab whose session history is
    /// now `session` (`None`: a frame's page): fires `visibilitychange` (unless `hidden`) and
    /// `pageshow`.
    pub fn show(&mut self, away: f64, hidden: bool, session: Option<&str>) {
        self.env.state.borrow_mut().timer_alignment = if hidden {
            HIDDEN_TIMER_ALIGNMENT_MS
        } else {
            0.0
        };
        self.guard(|vm, s| {
            if let Some(session) = session {
                rustomium_bindings::navigation::restore(vm, session);
            }
            rustomium_bindings::unload::show(vm, away, hidden);
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// The browser goes back or forward to entry `index` of the tab's
    /// history, at `url`: returns whether this document has it (it goes
    /// there in a task).
    pub fn traverse(&mut self, index: usize, url: &str) -> bool {
        let mut found = false;
        self.guard(|vm, s| {
            found = rustomium_bindings::navigation::traverse(vm, index, url);
            loader::microtask_checkpoint(vm, s)
        });
        found
    }

    /// Moves the focus for a click on `target` (its nearest focusable
    /// inclusive ancestor, or nothing), firing focus events.
    pub fn focus_at(&mut self, target: Option<NodeId>) {
        self.guard(|vm, s| {
            let t = match target {
                Some(n) if s.env.dom.borrow().contains(n) => rustomium_bindings::wrap(vm, n),
                _ => Value::Null,
            };
            rustomium_bindings::view::call_hook(vm, "focusAt", &[t])?;
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// The focused element, if any.
    pub fn focused(&mut self) -> Option<NodeId> {
        let vm = self.rt.vm_mut();
        rustomium_bindings::view::focused(vm)
    }

    /// Whether the page has intersection or resize observers (without
    /// them the observation steps cost nothing).
    pub fn has_layout_observers(&self) -> bool {
        rustomium_bindings::observers::has_observers(&self.env)
    }

    /// Whether the observation steps should run at the next rendering
    /// opportunity even without a new frame: an observer was added or
    /// changed targets, an element scrolled, or the DOM changed since they
    /// last ran.
    pub fn observations_due(&self) -> bool {
        rustomium_bindings::observers::observations_due(&self.env)
    }

    /// Something observers depend on changed outside the DOM (the user
    /// scrolled the document): the observation steps are due.
    pub fn set_observations_due(&self) {
        rustomium_bindings::observers::set_observations_due(&self.env);
    }

    /// "Update the rendering", after style and layout: gathers and
    /// broadcasts the active resize observations of every document (with
    /// the depth loop and the loop error), each callback followed by a
    /// microtask checkpoint. Layout is redone only if a callback changed
    /// it. Nothing runs without resize observers.
    pub fn update_resize_observations(&mut self) {
        if !self.has_layout_observers() {
            return;
        }
        self.guard(|vm, s| {
            rustomium_bindings::observers::run_observation_steps(
                vm,
                rustomium_bindings::observers::ObserverKind::Resize,
            )?;
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// "Update the rendering", after layout (the frame's geometry): runs
    /// the update intersection observations steps of every document;
    /// observers with new entries are notified in a queued task. Nothing
    /// runs without intersection observers.
    pub fn update_intersection_observations(&mut self) {
        if !self.has_layout_observers() {
            return;
        }
        self.guard(|vm, s| {
            rustomium_bindings::observers::run_observation_steps(
                vm,
                rustomium_bindings::observers::ObserverKind::Intersection,
            )?;
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// Whether the performance timeline wants a rendering opportunity
    /// (see [`rustomium_bindings::timeline::timeline_due`]): a document
    /// that has not painted contentful content changed, or input events
    /// wait for the frame that ends their duration.
    pub fn timeline_due(&self) -> bool {
        rustomium_bindings::timeline::timeline_due(&self.env)
    }

    /// "Update the rendering", after a frame was painted: queues the
    /// frame's performance timeline entries (paint timing, largest
    /// contentful paint, layout shifts, event timing).
    pub fn update_timeline(&mut self) {
        self.guard(|vm, s| {
            rustomium_bindings::timeline::update_rendering(vm)?;
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// The document was scrolled: fires `scroll`.
    pub fn notify_scrolled(&mut self) {
        self.guard(|vm, s| {
            rustomium_bindings::view::call_hook(vm, "scrolled", &[])?;
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// Text needs a script's `FontFace` that is not loaded (see
    /// [`ViewHost::watch_font`]).
    pub fn notify_font_wanted(&mut self, number: u32) {
        self.guard(|vm, s| {
            let number = Value::Number(f64::from(number));
            rustomium_bindings::view::call_hook(vm, "fontWanted", &[number])?;
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// Reports the state of the document's `@font-face` rules to
    /// `document.fonts`: `(key, status)` with the key of the rule
    /// ([`rustomium_bindings::fonts::rule_key`]) and status `unloaded`,
    /// `loading`, `loaded` or `error`, and whether any is loading.
    pub fn notify_fonts(&mut self, faces: &[(String, &str)], loading: bool) {
        self.guard(|vm, s| {
            let list: Vec<Value> = faces
                .iter()
                .map(|(key, status)| {
                    Value::Object(vm.new_array(vec![Value::str(key), Value::str(status)]))
                })
                .collect();
            let list = Value::Object(vm.new_array(list));
            vm.root(&list);
            rustomium_bindings::view::call_hook(vm, "fontsUpdated", &[list, Value::Bool(loading)])?;
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// The viewport changed: fires `resize` and `matchMedia` change events.
    pub fn notify_viewport_changed(&mut self) {
        self.invalidate_layout();
        self.guard(|vm, s| {
            rustomium_bindings::view::call_hook(vm, "viewportChanged", &[])?;
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// The screen changed (not the viewport): fires `matchMedia` change
    /// events.
    pub fn notify_media_changed(&mut self) {
        self.invalidate_layout();
        self.guard(|vm, s| {
            rustomium_bindings::view::call_hook(vm, "mediaChanged", &[])?;
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// Layout inputs other than the DOM changed (stylesheets, images,
    /// viewport): cached computed styles are refreshed.
    pub fn invalidate_layout(&mut self) {
        self.env.state.borrow_mut().layout_generation += 1;
    }

    /// Takes the console output so far.
    pub fn take_console(&mut self) -> Vec<rustomium_bindings::ConsoleMessage> {
        std::mem::take(&mut self.env.state.borrow_mut().console)
    }

    /// Whether the periodic collection between tasks (the only one that
    /// reclaims DOM nodes) is worth its cost: a full collection marks the
    /// whole heap (the bindings' preludes alone are a few hundred thousand
    /// cells), so after [`GC_TASKS`] tasks it runs only once the heap grew
    /// by half of what makes the VM run a full collection by itself, or
    /// after [`GC_TASKS_MAX`] tasks in any case (nodes removed without any
    /// JS allocation).
    fn periodic_gc_due(&mut self) -> bool {
        if self.tasks_since_gc >= GC_TASKS_MAX {
            return true;
        }
        let vm = self.rt.vm_mut();
        if vm.gc_generational() {
            // Short-lived objects die in the VM's minor collections: count
            // only the survivors promoted since the last full collection
            // (the VM collects fully once they match the heap it left).
            let s = vm.heap_stats();
            return s.old.saturating_sub(s.live_after_full) * 2 >= s.live_after_full;
        }
        // The live count includes the cells allocated since the last
        // collection: this compares them with the cells that survived it.
        vm.heap_allocated_since_gc() * 2 >= vm.heap_live()
    }

    /// Gives back memory the page can rebuild on demand. `full` (a page
    /// that became hidden, or went idle after loading): a full garbage
    /// collection, then every syntax tree kept for lazily compiled
    /// functions and (unless `keep_code`) the compiled code cache are
    /// released. Otherwise only the trees no function was compiled from
    /// since the previous call. The code cache otherwise (and with
    /// `keep_code`) drops only the entries not reused for a trim interval.
    /// Returns the approximate bytes of syntax trees released and the
    /// number of trees kept.
    pub fn trim_memory(&mut self, full: bool, keep_code: bool) -> (usize, usize) {
        let collected = std::mem::replace(&mut self.trim_gc, TrimGc::None) == TrimGc::Done;
        if full && !(collected && !self.rt.vm().gc_marking()) {
            self.rt.vm_mut().note_gc_reason("trim");
            self.collect_garbage();
        }
        self.rt.trim_memory(!full, keep_code)
    }

    /// Runs the full collection of a coming `trim_memory(true, ..)` ahead
    /// of it, in steps, for a host whose page is visible (one that went
    /// idle after loading: the collection of a large heap in one pause is
    /// tens of milliseconds, in which the page answers no input). Returns
    /// whether the host should wait and ask again (the page reports tasks
    /// while the collection has work for an idle run, see
    /// [`Page::has_tasks`]); once it returns `false`, the trim that
    /// follows at once does not collect again. A small heap is collected
    /// here at once. If the collection did not end between two tasks (the
    /// page's scripts allocated too much meanwhile), the trim collects as
    /// it always did.
    pub fn collect_before_trim(&mut self) -> bool {
        match self.trim_gc {
            // (What is left of its lazy sweep goes first, in idle runs.)
            TrimGc::Done => self.gc_wants_idle_time(),
            TrimGc::Running if self.rt.vm().gc_marking() => true,
            TrimGc::Running => {
                // Ended, but not here (`Page::collect_garbage_once` says
                // when it does): by the engine, inside a task.
                self.trim_gc = TrimGc::None;
                false
            }
            TrimGc::None => {
                if self.rt.vm().gc_marking() {
                    // One already in progress keeps what died before it
                    // started: the trim's own follows it.
                    self.rt.vm_mut().start_full_collection();
                    return true;
                }
                self.trim_gc = TrimGc::Running;
                self.collect_garbage_in_steps("trim");
                self.trim_gc == TrimGc::Running || self.gc_wants_idle_time()
            }
        }
    }

    /// Whether the DOM arena grew enough since the last collection that
    /// reclaimed nodes to run one now, whatever the JS heap did. Scripts
    /// that rebuild content (`innerHTML` in a loop, frameworks
    /// re-rendering lists) create garbage nodes much faster than JS
    /// objects; left to the heap-driven policy they pile up in the arena,
    /// whose slots (and every table indexed by node index) stay as large
    /// as that peak for the rest of the page's life. Nodes are freed only
    /// by collections (and by parsers, their own temporaries), so the
    /// growth is the nodes created since that are still unfreed, garbage
    /// or not.
    fn dom_gc_due(&self) -> bool {
        let (live_then, _) = self.dom_gc_mark;
        let live = self.env.dom.borrow().len();
        live.saturating_sub(live_then) >= dom_gc_growth(live_then)
    }

    /// Runs a full garbage collection, which also reclaims DOM nodes. If
    /// one is in progress in steps (see `Page::collect_garbage_in_steps`),
    /// it is ended first: it keeps what was alive when it started, and
    /// whoever asks here (the host that hides, trims or caches the page, a
    /// test) wants what is dead now gone.
    pub fn collect_garbage(&mut self) {
        if self.rt.vm().gc_marking() {
            self.collect_garbage_once();
        }
        self.collect_garbage_once();
    }

    /// One full collection at this quiescent point: the end of the one in
    /// progress, if any.
    fn collect_garbage_once(&mut self) {
        self.tasks_since_gc = 0;
        let before = self.env.dom.borrow().len();
        rustomium_bindings::collect_garbage(self.rt.vm_mut(), &self.env);
        if self.trim_gc == TrimGc::Running && !self.rt.vm().gc_marking() {
            self.trim_gc = TrimGc::Done;
        }
        let live = self.env.dom.borrow().len();
        self.dom_gc_mark = (live, live);
        dom_gc_log("full", before, live);
    }

    /// Reclaims garbage DOM nodes with a minor (young generation)
    /// collection: the nodes that no script can reach and whose wrappers,
    /// if they ever had one, died young (`rustomium_bindings::rt::gc`).
    /// That is what re-rendering through `innerHTML` leaves behind, and it
    /// costs a fraction of a full collection.
    ///
    /// Nodes whose wrappers grew old before dying are out of its reach.
    /// As a backstop, a full collection follows once the arena grew, since
    /// the last full one, by what used to trigger a full collection after
    /// every burst of node creation (`DOM_GC_NODES`, or twice the nodes
    /// that survived).
    pub fn collect_dom_garbage(&mut self) {
        let before = self.env.dom.borrow().len();
        self.rt.vm_mut().note_gc_reason("dom");
        rustomium_bindings::collect_dom_garbage(self.rt.vm_mut(), &self.env);
        let live = self.env.dom.borrow().len();
        dom_gc_log("minor", before, live);
        let (_, live_full) = self.dom_gc_mark;
        if live.saturating_sub(live_full) >= DOM_GC_NODES.max(2 * live_full) {
            // Not a forced one (`dom_gc_growth`): this is the backstop.
            self.rt.vm_mut().note_gc_reason("dom_backstop");
            self.collect_garbage();
        } else {
            self.dom_gc_mark = (live, live_full);
        }
    }

    /// Switches the verify mode of DOM collections
    /// ([`Page::collect_dom_garbage`]): no node is freed by the minor
    /// collection; a full collection follows at once and panics if it
    /// reaches a node the minor one would have freed. Initially on when
    /// the environment variable `RUSTOMIUM_DOM_GC_VERIFY` is `1`. Slow;
    /// for tests.
    pub fn set_dom_gc_verify(&mut self, on: bool) {
        rustomium_bindings::set_dom_gc_verify(&self.env, on);
    }

    /// The numbers of minor and full collections of the page's JS heap so
    /// far.
    pub fn gc_counts(&mut self) -> GcCounts {
        let s = self.rt.vm_mut().gc_pause_stats();
        GcCounts {
            minor: s.minor.count,
            full: s.full.count,
        }
    }

    /// The document's `readyState`.
    pub fn ready_state(&self) -> &'static str {
        self.shared.ready_state()
    }

    /// Queues a task that dispatches a trusted event named `type_` at
    /// `node` (bubbling, cancelable), e.g. for input events.
    pub fn dispatch_event(&mut self, node: NodeId, type_: &str) -> bool {
        let mut result = true;
        let ty = type_.to_owned();
        self.guard(|vm, s| {
            let w = rustomium_bindings::rt::wrap_node(vm, node);
            result = rustomium_bindings::dom::events::fire_event(vm, w, &ty, true, true)?;
            loader::microtask_checkpoint(vm, s)
        });
        result
    }

    /// Fires a trusted, non-cancelable event named `type_` at `node` (for
    /// example `load` / `error` on an `<img>` whose resource finished
    /// loading: HTML "fire an event", which does not bubble).
    pub fn dispatch_simple_event(&mut self, node: NodeId, type_: &str, bubbles: bool) {
        let ty = type_.to_owned();
        self.guard(|vm, s| {
            let w = rustomium_bindings::rt::wrap_node(vm, node);
            rustomium_bindings::dom::events::fire_event(vm, w, &ty, bubbles, false)?;
            loader::microtask_checkpoint(vm, s)
        });
    }

    /// [`Page::dispatch_simple_event`] for several elements in turn (the
    /// `load` events of the images one resource answered). The elements
    /// still waiting for their event are pinned meanwhile: the host
    /// usually stops reporting them as loading
    /// ([`ViewHost::image_loading`]) before the first event fires, and a
    /// collection inside an earlier listener or microtask would otherwise
    /// drop the wrapper (and the listeners) of an element nothing else
    /// refers to, such as a `new Image()`.
    pub fn dispatch_simple_events(&mut self, events: &[(NodeId, &str)], bubbles: bool) {
        let pinned = self.env.state.borrow().pinned.len();
        self.env
            .state
            .borrow_mut()
            .pinned
            .extend(events.iter().map(|&(n, _)| n));
        for &(node, ty) in events {
            self.dispatch_simple_event(node, ty, bubbles);
            // This element's event is out; it no longer needs the pin.
            let mut st = self.env.state.borrow_mut();
            if let Some(i) = st.pinned[pinned..].iter().position(|&n| n == node) {
                st.pinned.remove(pinned + i);
            }
        }
    }

    /// Runs `f` with the VM (advanced embedders, test harnesses).
    pub fn with_vm<R>(&mut self, f: impl FnOnce(&mut Vm) -> R) -> R {
        let vm = self.rt.vm_mut();
        vm.reset_stack_base();
        f(vm)
    }

    /// The loader's view of fetch requests not yet delivered.
    pub fn pending_fetches(&self) -> usize {
        self.shared.pending_fetches()
    }
}

pub mod testing {
    //! Conformance hooks for `cargo xtask html5lib`.

    use crate::{Page, PageOptions};

    /// Parses `input` as a document with scripts executed (html5lib
    /// `scripted_*.dat` tests) and dumps the tree in the html5lib format.
    pub fn tree_construction_scripted(input: &str) -> String {
        let mut page = Page::new(PageOptions::default());
        page.set_step_limit(Some(50_000_000));
        page.load(input, 10_000.0);
        page.with_dom(rustomium_dom::testing::dump)
    }
}
