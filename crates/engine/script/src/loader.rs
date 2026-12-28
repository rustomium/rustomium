//! The document loader: the HTML parser driven with script execution,
//! `document.write()`, script fetching and ordering, the end of parsing,
//! and event loop tasks.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::{Rc, Weak};

use oxide_js::vm::eval::ScriptError;
use oxide_js::vm::{ErrorType, JsResult, Throw, Value, Vm};
use rustomium_base::load_timing::LoadTiming;
use rustomium_base::trace::{self, Category};
use rustomium_bindings::Env;
use rustomium_bindings::csp::{self, Effective, Metadata};
use rustomium_bindings::dom::events;
use rustomium_bindings::integrity;
use rustomium_bindings::loadtiming;
use rustomium_dom::{Dom, DomHolder, GenericDomSink, NodeId};
use rustomium_html_parser::tokenizer::RunOutcome;
use rustomium_html_parser::{HtmlParser, TreeBuilderOptions};

use crate::{FetchResponse, FrameContent, Host, ModuleType, PageOptions};

/// Identifies a fetch request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FetchId(pub u64);

/// The DOM of an [`Env`], for the parser's sink.
#[derive(Debug, Clone)]
pub(crate) struct EnvDom(Rc<Env>);

impl DomHolder for EnvDom {
    fn with_dom<R>(&self, f: impl FnOnce(&Dom) -> R) -> R {
        f(&self.0.dom.borrow())
    }
    fn with_dom_mut<R>(&mut self, f: impl FnOnce(&mut Dom) -> R) -> R {
        f(&mut self.0.dom.borrow_mut())
    }
}

type Parser = HtmlParser<GenericDomSink<EnvDom>>;

#[derive(Debug)]
struct PendingScript {
    element: NodeId,
    url: String,
    source: Option<String>,
    failed: bool,
    fetch: Option<FetchId>,
    /// A module script (runs once its static imports are prefetched).
    module: bool,
    /// An inline script (no `src`).
    inline: bool,
}

impl PendingScript {
    fn fetched(&self) -> bool {
        self.source.is_some() || self.failed
    }
}

#[derive(Debug)]
enum Task {
    /// Run a fetched async / dynamically inserted external script.
    Script(PendingScript),
    /// Fire the window `load` event (end of the document's loading).
    Load,
    /// Fire `load` at an `iframe` whose document loaded.
    FrameLoad(NodeId),
    /// Fire the window `load` of frame document `.1` (shown by frame
    /// element `.0`) once its subresources loaded (see
    /// [`FrameLoadGate`]), then queue the frame element's `load`.
    FrameDocLoad(NodeId, NodeId, std::time::Instant),
    /// Fire the window `load` of frame document `.1` (shown by frame
    /// element `.0`), which scripts wrote and closed, once the frames in it
    /// loaded.
    FrameWritten(NodeId, NodeId),
    /// Install a frame document the host fetched synchronously (a
    /// navigation's document always arrives in a later task, so a newer
    /// navigation of the frame started meanwhile replaces it).
    FrameCommit(FetchId, Box<crate::FrameDocument>),
    /// Deliver a `fetch()` / XHR response.
    Net(u64, Result<rustomium_bindings::NetResponse, String>),
    /// Go on with "the end" of parsing: the next deferred script (see
    /// [`LoaderState::unpainted`]).
    TheEnd,
    /// Go on with an `import()`: the host has its modules (see
    /// [`Shared::import_waits`]).
    Import(u64),
}

/// A frame's document was asked for.
#[derive(Debug, Clone, Default)]
struct FrameBegun {
    /// When ([`loadtiming::start_clock`]).
    at: u64,
    /// The document around it gets a Resource Timing entry.
    resource: bool,
    kind: loadtiming::NavigationType,
    submission: Option<Rc<rustomium_bindings::submission::Submission>>,
}

#[derive(Debug)]
struct LoaderState {
    ready_state: &'static str,
    script_nesting: u32,
    current_script: Vec<NodeId>,
    blocking: Option<PendingScript>,
    deferred: VecDeque<PendingScript>,
    waiting_async: Vec<PendingScript>,
    tasks: VecDeque<Task>,
    input_ended: bool,
    parsing_done: bool,
    dcl_fired: bool,
    /// No content of the page was painted yet, and the embedder may do so
    /// between two tasks, from this time on: deferred scripts are tasks of
    /// their own.
    unpainted: Option<std::time::Instant>,
    next_fetch: u64,
    /// The `load` event waits while this is set (subresources loading).
    load_delayed: bool,
    /// Module prefetches in flight: fetch id → [`module_key`].
    module_fetches: Vec<(FetchId, String)>,
    /// `import()`s waiting for modules: the number the VM gave them, and
    /// the [`module_key`] of the module.
    waiting_imports: Vec<(u64, String)>,
    /// Frame documents in flight: fetch id → (frame element, URL).
    frame_fetches: Vec<(FetchId, NodeId, String)>,
    /// When each of them started, and whether the document around the
    /// frame gets a Resource Timing entry of it.
    frame_begun: std::collections::HashMap<FetchId, FrameBegun>,
    /// The timing of those whose document follows.
    frame_timings: std::collections::HashMap<FetchId, Box<LoadTiming>>,
    /// The documents that asked for the scripts that are being fetched.
    script_owners: std::collections::HashMap<FetchId, (integrity::Owner, bool)>,
    /// The script element being fetched blocks rendering.
    script_blocks: bool,
    /// When frame documents' `load` events may fire (`None`: right after
    /// their `DOMContentLoaded`, for hosts that load no subresources).
    frame_gate: Option<FrameLoadGate>,
}

/// What the embedder knows about the subresources of frame documents: the
/// documents it has looked for subresources in, and those with
/// subresources (stylesheets, images) still loading. A frame document's
/// `load` waits until it was looked at and nothing of it is loading (HTML
/// "the end": the document's load event is delayed by its subresources).
#[derive(Debug, Default)]
pub(crate) struct FrameLoadGate {
    pub(crate) discovered: Vec<NodeId>,
    pub(crate) pending: Vec<NodeId>,
}

/// Longest a frame document's `load` waits for its subresources.
const FRAME_LOAD_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

impl LoaderState {
    /// Queues the task that goes on with "the end" of parsing.
    fn queue_the_end(&mut self) {
        if !self.dcl_fired && !self.tasks.iter().any(|t| matches!(t, Task::TheEnd)) {
            // (Before what else is queued, as if it went on at once.)
            self.tasks.push_front(Task::TheEnd);
        }
    }

    /// Whether the `load` of frame document `doc`, queued at `since`, may
    /// fire now.
    fn frame_doc_ready(&self, doc: NodeId, since: std::time::Instant) -> bool {
        self.frame_gate.as_ref().is_none_or(|g| {
            (g.discovered.contains(&doc) && !g.pending.contains(&doc))
                || since.elapsed() >= FRAME_LOAD_WAIT
        })
    }
}

/// State shared between the [`crate::Page`] and the script hooks.
#[derive(Debug)]
pub(crate) struct Shared {
    pub(crate) env: Rc<Env>,
    pub(crate) document: NodeId,
    parser: RefCell<Option<Parser>>,
    state: RefCell<LoaderState>,
    host: RefCell<Box<dyn Host>>,
    url: String,
    scripting: bool,
    halted: Cell<bool>,
    /// Module sources by [`module_key`] (prefetched or loaded).
    modules: RefCell<std::collections::HashMap<String, Option<String>>>,
    /// The [`module_key`]s of what a module (or an inline module script, by
    /// the URL of its document) imports statically.
    module_imports: RefCell<std::collections::HashMap<String, Vec<String>>>,
    /// The modules whose import was checked against the integrity policy of
    /// a document (and reported, if need be).
    checked_modules: RefCell<std::collections::HashSet<(integrity::Owner, String)>>,
    /// Whether [`Shared::load_module`] could not fetch a module (since
    /// `execute_module` reset it).
    module_unfetched: Cell<bool>,
    /// The import map's `imports` (specifier or prefix, URL).
    import_map: RefCell<Vec<(String, String)>>,
    /// The nonces of scripts by path, and whether the parser inserted
    /// them: what they import is requested with the same. Only where there
    /// is a Content Security Policy.
    script_metadata: RefCell<std::collections::HashMap<String, Metadata>>,
    /// While what a worker's main module imports is loaded: what its creator's policies say,
    /// which decide about its static imports (`worker-src`).
    pub(crate) creator_guard: RefCell<Option<Option<Box<csp::Guard>>>>,
    /// The creator's origin, whose requests these are, meanwhile.
    pub(crate) creator_origin: RefCell<String>,
    /// The import map's `integrity` (module URL, integrity metadata).
    module_integrity: RefCell<Vec<(String, String)>>,
    /// Script-created parsers of same-origin frame documents
    /// (`frameDocument.open()` / `write()`), by document.
    frame_parsers: RefCell<std::collections::HashMap<NodeId, Parser>>,
    /// Frame documents whose parser is running one of their scripts, with
    /// the text those scripts `document.write()` meanwhile.
    frame_writes: RefCell<std::collections::HashMap<NodeId, String>>,
    /// Frame documents that scripts opened and did not close yet.
    opened: RefCell<std::collections::HashSet<NodeId>>,
    /// Frame documents whose own scripts are run, the innermost last.
    running: RefCell<Vec<NodeId>>,
}

impl Shared {
    pub(crate) fn new(env: Rc<Env>, document: NodeId, options: PageOptions) -> Rc<Shared> {
        let sink =
            GenericDomSink::new(EnvDom(env.clone()), document).with_declarative_shadow_roots(true);
        let opts = TreeBuilderOptions {
            scripting: options.scripting,
            iframe_srcdoc: false,
            pause_on_scripts: options.scripting,
        };
        env.state.borrow_mut().parsing += 1;
        Rc::new(Shared {
            env,
            document,
            parser: RefCell::new(Some(HtmlParser::for_document(sink, opts))),
            state: RefCell::new(LoaderState {
                ready_state: "loading",
                script_nesting: 0,
                current_script: Vec::new(),
                blocking: None,
                deferred: VecDeque::new(),
                waiting_async: Vec::new(),
                tasks: VecDeque::new(),
                input_ended: false,
                parsing_done: false,
                dcl_fired: false,
                unpainted: None,
                next_fetch: 0,
                load_delayed: false,
                module_fetches: Vec::new(),
                waiting_imports: Vec::new(),
                frame_fetches: Vec::new(),
                frame_begun: std::collections::HashMap::new(),
                frame_timings: std::collections::HashMap::new(),
                script_owners: std::collections::HashMap::new(),
                script_blocks: false,
                frame_gate: None,
            }),
            host: RefCell::new(options.host),
            url: options.url,
            scripting: options.scripting,
            halted: Cell::new(false),
            modules: RefCell::new(std::collections::HashMap::new()),
            module_imports: RefCell::new(std::collections::HashMap::new()),
            checked_modules: RefCell::default(),
            module_unfetched: Cell::new(false),
            import_map: RefCell::new(Vec::new()),
            script_metadata: RefCell::default(),
            creator_guard: RefCell::default(),
            creator_origin: RefCell::default(),
            module_integrity: RefCell::new(Vec::new()),
            frame_parsers: RefCell::new(std::collections::HashMap::new()),
            frame_writes: RefCell::new(std::collections::HashMap::new()),
            opened: RefCell::default(),
            running: RefCell::default(),
        })
    }

    pub(crate) fn halted(&self) -> bool {
        self.halted.get()
    }

    pub(crate) fn set_halted(&self) {
        self.halted.set(true);
    }

    /// Whether a runnable task is queued (a `load` task waiting for
    /// subresources does not count).
    pub(crate) fn has_tasks(&self) -> bool {
        let st = self.state.borrow();
        st.tasks.iter().any(|t| self.runnable(&st, t))
            || !self.env.state.borrow().net_failures.is_empty()
            || rustomium_bindings::reporting::has_reports(&self.env)
    }

    /// Whether task `t` can run now: a `load` event may have to wait.
    fn runnable(&self, st: &LoaderState, t: &Task) -> bool {
        match t {
            Task::Load => {
                st.waiting_async.is_empty()
                    && !st.load_delayed
                    && !self.frames_delay(st, self.document)
            }
            Task::FrameDocLoad(frame, doc, since) => {
                !self.shows(*frame, *doc)
                    || st.frame_doc_ready(*doc, *since) && !self.frames_delay(st, *doc)
            }
            Task::FrameWritten(frame, doc) => {
                !self.shows(*frame, *doc) || !self.frames_delay(st, *doc)
            }
            // (Its window's comes first.)
            Task::FrameLoad(frame) => {
                let mut tasks = st.tasks.iter();
                !tasks.any(|t| matches!(t, Task::FrameWritten(f, _) if f == frame))
            }
            _ => true,
        }
    }

    /// Whether frame element `frame` shows the document `doc`.
    fn shows(&self, frame: NodeId, doc: NodeId) -> bool {
        let windows = self.env.windows.borrow();
        let mut windows = windows.iter();
        windows.any(|w| w.frame == Some(frame) && w.document.get() == Some(doc))
    }

    /// Whether the `load` event of `document` waits for a frame in it, or
    /// in the frames there: one that is on its way to a document, or whose
    /// document or element did not get its own `load` event yet
    /// (<https://html.spec.whatwg.org/multipage/iframe-embed-object.html#potentially-delays-the-load-event>).
    fn frames_delay(&self, st: &LoaderState, document: NodeId) -> bool {
        let queued = st.tasks.iter().filter_map(|t| match t {
            Task::FrameLoad(f) | Task::FrameDocLoad(f, ..) | Task::FrameWritten(f, _) => Some(*f),
            _ => None,
        });
        let asked = st.frame_fetches.iter().map(|(_, f, _)| *f);
        if queued.chain(asked).any(|f| self.delays(f, document)) {
            return true;
        }
        let elsewhere: Vec<NodeId> = {
            let opened = self.opened.borrow();
            let windows = self.env.windows.borrow();
            let of = windows.iter().filter(|w| {
                w.document.get().is_some_and(|d| opened.contains(&d))
                    || rustomium_bindings::frames::loads_elsewhere(&self.env, w)
            });
            of.filter_map(|w| w.frame).collect()
        };
        elsewhere.into_iter().any(|f| self.delays(f, document))
    }

    /// Whether what `frame` loads delays the `load` event of `document`: it
    /// is in it, or in a frame there, and none of them is a lazy one.
    fn delays(&self, mut frame: NodeId, document: NodeId) -> bool {
        let windows = self.env.windows.borrow();
        let dom = self.env.dom.borrow();
        // (Each step is a window further up.)
        for _ in 0..windows.len() {
            let there = windows.iter().any(|w| w.frame == Some(frame))
                && dom.contains(frame)
                && dom.is_connected(frame);
            let lazy = || {
                dom.is_html_element(frame, "iframe")
                    && dom
                        .get_attribute(frame, "loading")
                        .is_some_and(|v| v.eq_ignore_ascii_case("lazy"))
            };
            if !there || lazy() {
                return false;
            }
            let around = dom.node_document(frame);
            if around == document {
                return true;
            }
            let window = windows.iter().find(|w| w.document.get() == Some(around));
            match window.and_then(|w| w.frame) {
                Some(f) => frame = f,
                None => return false,
            }
        }
        false
    }

    /// Whether everything is there that the window's `load` event waits
    /// for, but the frames.
    pub(crate) fn waits_for_frames(&self) -> bool {
        let st = self.state.borrow();
        st.tasks.iter().any(|t| matches!(t, Task::Load))
            && st.waiting_async.is_empty()
            && !st.load_delayed
            && self.frames_delay(&st, self.document)
    }

    /// The load was stopped: no `load` event waits for frames in other
    /// processes, or for scripts to close a document.
    pub(crate) fn stop_waiting(&self) {
        rustomium_bindings::frames::stop_remote_loads(&self.env);
        self.opened.borrow_mut().clear();
    }

    /// When the first frame document `load` waiting for its subresources
    /// stops waiting (see [`FRAME_LOAD_WAIT`]).
    pub(crate) fn frame_load_deadline(&self) -> Option<std::time::Instant> {
        let st = self.state.borrow();
        let waiting = st.tasks.iter().filter_map(|t| match t {
            // (Frames in it are waited for as long as they take.)
            Task::FrameDocLoad(_, doc, since) if !self.frames_delay(&st, *doc) => {
                Some(*since + FRAME_LOAD_WAIT)
            }
            _ => None,
        });
        waiting.min()
    }

    /// See [`FrameLoadGate`].
    pub(crate) fn set_frame_load_gate(&self, discovered: Vec<NodeId>, pending: Vec<NodeId>) {
        let mut st = self.state.borrow_mut();
        st.frame_gate = Some(FrameLoadGate {
            discovered,
            pending,
        });
        // A document that its frame no longer shows (the frame was removed,
        // or shows another one) has no `load`, and is never looked at: the
        // window's `load` must not wait for it.
        st.tasks.retain(|t| match t {
            Task::FrameDocLoad(frame, doc, _) => {
                rustomium_bindings::frames::window_for_frame(&self.env, *frame)
                    .is_some_and(|w| w.document.get() == Some(*doc))
            }
            _ => true,
        });
    }

    pub(crate) fn ready_state(&self) -> &'static str {
        self.state.borrow().ready_state
    }

    pub(crate) fn set_load_delayed(&self, delayed: bool) {
        self.state.borrow_mut().load_delayed = delayed;
    }

    pub(crate) fn queue_net_response(
        &self,
        id: u64,
        result: Result<rustomium_bindings::NetResponse, String>,
    ) {
        self.state
            .borrow_mut()
            .tasks
            .push_back(Task::Net(id, result));
    }

    /// See [`crate::Page::set_unpainted`].
    pub(crate) fn set_unpainted(&self, frame_at: Option<std::time::Instant>) {
        self.state.borrow_mut().unpainted = frame_at;
    }

    /// Whether the embedder may paint the first content now.
    pub(crate) fn first_frame_due(&self) -> bool {
        let at = self.state.borrow().unpainted;
        at.is_some_and(|t| std::time::Instant::now() >= t)
    }

    /// Whether the `load` event has fired.
    pub(crate) fn load_fired(&self) -> bool {
        self.state.borrow().ready_state == "complete"
    }

    pub(crate) fn pending_fetches(&self) -> usize {
        let st = self.state.borrow();
        usize::from(
            st.blocking
                .as_ref()
                .is_some_and(|p| p.source.is_none() && !p.failed),
        ) + st
            .deferred
            .iter()
            .filter(|p| p.source.is_none() && !p.failed)
            .count()
            + st.waiting_async.len()
    }

    fn resolve(&self, src: &str) -> String {
        match rustomium_url::Url::parse(&self.url) {
            Ok(base) => base
                .join(src)
                .map(|u| u.href())
                .unwrap_or_else(|_| src.to_owned()),
            Err(_) => src.to_owned(),
        }
    }

    fn start_fetch_with(
        &self,
        owner: integrity::Owner,
        url: &str,
        kind: ModuleType,
        cors: crate::CorsSetting,
        integrity: &str,
        guard: Option<&csp::Guard>,
    ) -> (Option<String>, bool, Option<FetchId>) {
        let id = {
            let mut st = self.state.borrow_mut();
            st.next_fetch += 1;
            FetchId(st.next_fetch)
        };
        let options = crate::ScriptOptions {
            origin: &self.origin_of(owner),
            client: &self.client_of(owner),
            kind,
            cors,
            integrity,
            csp: guard,
        };
        let started = loadtiming::start_clock(&self.env);
        let response = self.host.borrow_mut().fetch_script(url, id, options);
        if !matches!(response, FetchResponse::Pending(_)) {
            self.script_timed(owner, started);
        }
        match response {
            FetchResponse::Ready(s) => (Some(s), false, None),
            FetchResponse::Document(d) => (Some(d.source), false, None),
            FetchResponse::Failed => (None, true, None),
            FetchResponse::Pending(id) => {
                let mut st = self.state.borrow_mut();
                let blocks = st.script_blocks;
                st.script_owners.insert(id, (owner, blocks));
                (None, false, Some(id))
            }
        }
    }

    /// Fetches a script now, checking its integrity metadata (if not empty).
    fn fetch_now(
        &self,
        owner: integrity::Owner,
        url: &str,
        kind: ModuleType,
        cors: crate::CorsSetting,
        integrity: &str,
        guard: Option<&csp::Guard>,
    ) -> Option<String> {
        let options = crate::ScriptOptions {
            origin: &self.origin_of(owner),
            client: &self.client_of(owner),
            kind,
            cors,
            integrity,
            csp: guard,
        };
        let started = loadtiming::start_clock(&self.env);
        let source = self.host.borrow_mut().fetch_script_sync(url, options);
        self.script_timed(owner, started);
        source
    }

    /// Queues the Resource Timing entry of a script of `owner` that was
    /// fetched at once, since `started`.
    fn script_timed(&self, owner: integrity::Owner, started: u64) {
        let timing = self.host.borrow_mut().take_timing();
        if let Some(t) = timing
            && let Some(realm) = loadtiming::realm_of(&self.env, owner)
        {
            let blocks = self.state.borrow().script_blocks;
            loadtiming::queue_resource(&self.env, realm, "script", blocks, *t, Some(started));
        }
    }

    /// When the steps of a pending fetch happened (its result follows).
    pub(crate) fn fetch_timed(&self, id: FetchId, timing: Box<LoadTiming>) {
        let mut st = self.state.borrow_mut();
        if let Some((owner, blocks)) = st.script_owners.remove(&id) {
            drop(st);
            if let Some(realm) = loadtiming::realm_of(&self.env, owner) {
                loadtiming::queue_resource(&self.env, realm, "script", blocks, *timing, None);
            }
        } else if st.frame_begun.contains_key(&id) {
            st.frame_timings.insert(id, timing);
        }
    }

    /// The document of `frame` arrived, or its load failed (`doc`:
    /// `None`): the document around it and its own get their entries.
    fn frame_timed(
        &self,
        frame: NodeId,
        doc: Option<NodeId>,
        timing: Option<Box<LoadTiming>>,
        begun: &FrameBegun,
    ) {
        let Some(timing) = timing else { return };
        let started = begun.at;
        if begun.resource {
            let around = self.env.dom.borrow().node_document(frame);
            if let Some(realm) = loadtiming::realm_of(&self.env, Some(around)) {
                loadtiming::queue_resource(
                    &self.env,
                    realm,
                    loadtiming::initiator_of(&self.env, frame),
                    false,
                    (*timing).clone(),
                    Some(started),
                );
            }
        }
        if let Some(doc) = doc {
            let navigation = loadtiming::Navigation {
                timing: *timing,
                kind: begun.kind,
                ..loadtiming::Navigation::default()
            };
            loadtiming::note_navigation(&self.env, doc, navigation, Some(started));
        }
    }

    /// The client of [`crate::ScriptOptions`] for a script of `owner`.
    fn client_of(&self, owner: integrity::Owner) -> String {
        owner.map_or_else(String::new, |_| integrity::url_of(&self.env, owner))
    }

    /// The origin of [`crate::ScriptOptions`] for a script of `owner`.
    fn origin_of(&self, owner: integrity::Owner) -> String {
        owner.map_or_else(
            || self.creator_origin.borrow().clone(),
            |doc| rustomium_bindings::frames::document_origin(&self.env, doc),
        )
    }

    /// Whether the integrity policy of `owner` blocks this script.
    fn blocked(
        &self,
        owner: integrity::Owner,
        url: &str,
        cors: crate::CorsSetting,
        metadata: &str,
    ) -> bool {
        integrity::blocks(
            &self.env,
            owner,
            integrity::Destination::Script,
            url,
            cors != crate::CorsSetting::NoCors,
            metadata,
        )
    }

    /// The policies' checks of the external script of an element: what its
    /// redirects are checked against, or `Err` if it is blocked. `url`
    /// becomes the one to request.
    fn check_element(
        &self,
        el: NodeId,
        url: &mut String,
        cors: crate::CorsSetting,
        integrity: &str,
        parser_inserted: bool,
    ) -> Result<Option<Box<csp::Guard>>, ()> {
        let owner = Some(self.env.dom.borrow().node_document(el));
        let mut guard = None;
        if csp::settle(&self.env) {
            if let Some(u) = csp::upgraded(&self.env, owner, url) {
                *url = u;
            }
            let metadata = Metadata::of(&self.env, el, integrity, parser_inserted);
            let effective = Effective::ScriptSrcElem;
            if csp::request(&self.env, owner, Some(el), effective, &metadata, url) {
                return Err(());
            }
            guard = csp::guard(&self.env, owner, Some(el), effective, &metadata);
            self.note_script(url, metadata);
        }
        if self.blocked(owner, url, cors, integrity) {
            return Err(());
        }
        Ok(guard)
    }

    /// Remembers the metadata of the script at `path` for its imports.
    fn note_script(&self, path: &str, metadata: Metadata) {
        let mut known = self.script_metadata.borrow_mut();
        // (The inline scripts of a document share its URL: one without a
        // nonce does not take that of another away.)
        if metadata.nonce.is_empty() && known.get(path).is_some_and(|m| !m.nonce.is_empty()) {
            return;
        }
        known.insert(path.to_owned(), metadata);
    }

    /// The metadata of the request for a module that the script at
    /// `referrer` imports.
    fn metadata_of_import(&self, referrer: &str, integrity: &str) -> Metadata {
        let known = self.script_metadata.borrow();
        let path = referrer.split("#inline-module-").next().unwrap_or(referrer);
        Metadata {
            integrity: integrity.to_owned(),
            ..known.get(path).cloned().unwrap_or_default()
        }
    }

    /// [`Shared::start_fetch_with`] of the script of an element, unless a
    /// policy of its document blocks it.
    fn start_element_fetch(
        &self,
        el: NodeId,
        url: &mut String,
        cors: crate::CorsSetting,
        metadata: &str,
        parser_inserted: bool,
    ) -> (Option<String>, bool, Option<FetchId>) {
        let Ok(guard) = self.check_element(el, url, cors, metadata, parser_inserted) else {
            return (None, true, None);
        };
        let (owner, blocks) = {
            let dom = self.env.dom.borrow();
            let has = |name| dom.get_attribute(el, name).is_some();
            let implicit = parser_inserted
                && !has("async")
                && !has("defer")
                && script_kind(&dom, el) == Some(false);
            (
                Some(dom.node_document(el)),
                loadtiming::blocks_rendering(&dom, el, implicit),
            )
        };
        self.state.borrow_mut().script_blocks = blocks;
        let response = self.start_fetch_with(
            owner,
            url,
            ModuleType::Script,
            cors,
            metadata,
            guard.as_deref(),
        );
        self.state.borrow_mut().script_blocks = false;
        response
    }

    /// Whether an inline script must not run: the Content Security Policy
    /// forbids it, or it has a `signature`, and no key its `integrity` lists
    /// made one of the signatures.
    fn inline_blocked(&self, el: NodeId, text: &str, parser_inserted: bool) -> bool {
        if csp::settle(&self.env) {
            if csp::inline_script(&self.env, el, parser_inserted, text) {
                return true;
            }
            let owner = Some(self.env.dom.borrow().node_document(el));
            self.note_script(
                &integrity::url_of(&self.env, owner),
                Metadata::of(&self.env, el, "", parser_inserted),
            );
        }
        let refused = {
            let dom = self.env.dom.borrow();
            dom.get_attribute(el, "signature").is_some_and(|signature| {
                let metadata = dom.get_attribute(el, "integrity").unwrap_or_default();
                !rustomium_integrity::signature::inline_allowed(signature, metadata, text)
            })
        };
        if refused {
            integrity::console_error(
                &self.env,
                "Subresource Integrity: an inline script was not run: none of the keys in its \
                 integrity attribute made its signature."
                    .to_owned(),
            );
        }
        refused
    }

    /// The integrity metadata the import map has for the module at `url`
    /// (empty: none).
    fn integrity_of_module(&self, url: &str) -> String {
        self.module_integrity
            .borrow()
            .iter()
            .find(|(u, _)| u == url)
            .map(|(_, i)| i.clone())
            .unwrap_or_default()
    }
}

/// Resolves a module specifier: the import map (exact entries, then the
/// longest matching `prefix/` entry), else relative to the referrer.
fn resolve_module_with(
    map: &[(String, String)],
    referrer: &str,
    specifier: &str,
) -> Result<String, String> {
    let spec = specifier.trim();
    if let Some((_, url)) = map.iter().find(|(k, _)| k == spec) {
        return Ok(url.clone());
    }
    if let Some((k, url)) = map
        .iter()
        .filter(|(k, _)| k.ends_with('/') && spec.starts_with(k.as_str()))
        .max_by_key(|(k, _)| k.len())
    {
        return rustomium_url::Url::parse(url)
            .and_then(|u| u.join(&spec[k.len()..]))
            .map(|u| u.href())
            .map_err(|_| format!("cannot resolve '{spec}' with the import map"));
    }
    let relative = spec.starts_with("./") || spec.starts_with("../") || spec.starts_with('/');
    if let Ok(u) = rustomium_url::Url::parse(spec)
        && !relative
    {
        return Ok(u.href());
    }
    if !relative {
        return Err(format!(
            "bare module specifier '{spec}' is not in the import map"
        ));
    }
    rustomium_url::Url::parse(referrer)
        .and_then(|b| b.join(spec))
        .map(|u| u.href())
        .map_err(|_| format!("cannot resolve '{spec}' against '{referrer}'"))
}

/// What the [`module_key`] of a JSON module ends with (no URL does).
const JSON_ENTRY: &str = "\0json";

/// The same of a text module.
const TEXT_ENTRY: &str = "\0text";

/// The directive that decides about a module.
fn module_directive(kind: ModuleType) -> Effective {
    match kind {
        ModuleType::Json | ModuleType::Text => Effective::ConnectSrc,
        ModuleType::Script => Effective::ScriptSrcElem,
    }
}

/// The entry of a module in the source map: its URL, and its type.
fn module_key(url: &str, kind: ModuleType) -> String {
    match kind {
        ModuleType::Json => format!("{url}{JSON_ENTRY}"),
        ModuleType::Text => format!("{url}{TEXT_ENTRY}"),
        ModuleType::Script => url.to_owned(),
    }
}

/// The type the import whose specifier ends just before `rest` asks for
/// (`with { type: "json" }`, or as an option of `import()`).
fn asked_type(rest: &str) -> ModuleType {
    let rest = rest.trim_start();
    if !rest.starts_with("with") && !rest.starts_with(',') {
        return ModuleType::Script;
    }
    let end = rest.find(['}', ';']).unwrap_or(rest.len());
    let attributes = &rest[..end];
    let names = |t: &str| {
        attributes.contains(&format!("\"{t}\"")) || attributes.contains(&format!("'{t}'"))
    };
    if !attributes.contains("type") {
        ModuleType::Script
    } else if names("json") {
        ModuleType::Json
    } else if names("text") {
        ModuleType::Text
    } else {
        ModuleType::Script
    }
}

/// An import [`scan_imports`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScannedImport {
    pub(crate) specifier: String,
    /// The type it asks for.
    pub(crate) kind: ModuleType,
    /// Whether the module cannot run before it has this one: all but
    /// `import("x")`.
    pub(crate) needed: bool,
}

/// The import specifiers of a module (a lexical scan: `import … from
/// "x"`, `import "x"`, `export … from "x"`, `import("x")`). False
/// positives only cause extra prefetches.
pub(crate) fn scan_imports(source: &str) -> Vec<ScannedImport> {
    let b = source.as_bytes();
    let mut out: Vec<ScannedImport> = Vec::new();
    let quoted = |mut i: usize| -> Option<(String, ModuleType)> {
        while i < b.len() && (b[i] as char).is_ascii_whitespace() {
            i += 1;
        }
        let q = *b.get(i)?;
        if q != b'"' && q != b'\'' {
            return None;
        }
        let start = i + 1;
        let end = start
            + b[start..]
                .iter()
                .take(2048)
                .position(|&c| c == q || c == b'\n')?;
        (b[end] == q).then(|| {
            (
                source[start..end].to_owned(),
                asked_type(&source[end + 1..]),
            )
        })
    };
    for (kw, len) in [("from", 4), ("import", 6)] {
        let mut from = 0;
        while let Some(p) = source[from..].find(kw) {
            let at = from + p;
            from = at + len;
            if at > 0
                && (b[at - 1].is_ascii_alphanumeric()
                    || b[at - 1] == b'_'
                    || b[at - 1] == b'$'
                    || b[at - 1] == b'.')
            {
                continue;
            }
            let mut i = at + len;
            let mut needed = true;
            if kw == "import" {
                while i < b.len() && (b[i] as char).is_ascii_whitespace() {
                    i += 1;
                }
                if b.get(i) == Some(&b'(') {
                    i += 1;
                    needed = false;
                }
            }
            let Some((specifier, kind)) = quoted(i).filter(|(s, _)| !s.is_empty()) else {
                continue;
            };
            let known = out
                .iter_mut()
                .find(|o| o.specifier == specifier && o.kind == kind);
            if let Some(o) = known {
                o.needed |= needed;
            } else if out.len() < 256 {
                out.push(ScannedImport {
                    specifier,
                    kind,
                    needed,
                });
            }
        }
    }
    out
}

impl Shared {
    /// The module loader for the VM: prefetched sources, else a blocking
    /// fetch through the host.
    fn resolve_module(&self, referrer: &str, specifier: &str) -> Result<String, String> {
        resolve_module_with(&self.import_map.borrow(), referrer, specifier)
    }

    pub(crate) fn load_module(
        &self,
        referrer: &str,
        specifier: &str,
        kind: ModuleType,
    ) -> Result<(String, String), String> {
        let mut url = self.resolve_module(referrer, specifier)?;
        let owner = integrity::owner_of_script(&self.env, referrer);
        let policy = csp::settle(&self.env);
        if policy && let Some(u) = csp::upgraded(&self.env, owner, &url) {
            url = u;
        }
        let entry = module_key(&url, kind);
        let cors = crate::CorsSetting::Anonymous;
        let metadata = self.integrity_of_module(&url);
        // Checked even if it is here already: it may have been prefetched, or
        // loaded for a document with another policy.
        let key = (owner, url.clone());
        let mut guard = None;
        let creator = self.creator_guard.borrow();
        if let Some(creator) = &*creator {
            // (The creator hears about it, also about redirects.)
            if let Some(creator) = creator
                && rustomium_bindings::csp::pending::request(creator, &url)
            {
                integrity::console_error(
                    &self.env,
                    format!(
                        "Importing '{url}' into a worker violates the Content Security Policy \
                         of its creator (worker-src). The action has been blocked."
                    ),
                );
                return Err(self.module_fetch_failed(&url));
            }
            guard = creator.clone();
        } else if policy {
            let effective = module_directive(kind);
            let request = self.metadata_of_import(referrer, &metadata);
            let blocked = csp::request(&self.env, owner, None, effective, &request, &url);
            if blocked {
                return Err(self.module_fetch_failed(&url));
            }
            guard = csp::guard(&self.env, owner, None, effective, &request);
            // What it imports in turn is requested the same way.
            self.note_script(&url, request);
        }
        drop(creator);
        // (Of the types, `script` covers only JavaScript.)
        if kind == ModuleType::Script && !self.checked_modules.borrow().contains(&key) {
            if self.blocked(owner, &url, cors, &metadata) {
                return Err(self.module_fetch_failed(&url));
            }
            self.checked_modules.borrow_mut().insert(key);
        }
        if let Some(entry) = self.modules.borrow().get(&entry) {
            return match entry {
                Some(src) => Ok((url.clone(), src.clone())),
                None => Err(self.module_fetch_failed(&url)),
            };
        }
        // What it imports belongs to the same document.
        if let Some(realm) = rustomium_bindings::frames::script_realm(&self.env, referrer) {
            rustomium_bindings::frames::register_script_realm(&self.env, &url, realm);
        }
        let fetched = self.fetch_now(owner, &url, kind, cors, &metadata, guard.as_deref());
        self.modules.borrow_mut().insert(entry, fetched.clone());
        match fetched {
            Some(src) => Ok((url, src)),
            None => Err(self.module_fetch_failed(&url)),
        }
    }

    fn module_fetch_failed(&self, url: &str) -> String {
        self.module_unfetched.set(true);
        format!("failed to fetch {url}")
    }

    /// Starts prefetching the imports of `source` (module at `url`).
    fn prefetch_imports(&self, url: &str, source: &str) {
        let mut needed = Vec::new();
        let imports = scan_imports(source);
        for i in &imports {
            if let Ok(dep) = self.resolve_module(url, &i.specifier)
                && i.needed
            {
                needed.push(module_key(&self.upgraded_module(url, dep), i.kind));
            }
        }
        // (Several inline modules share the URL of their document.)
        self.module_imports
            .borrow_mut()
            .entry(url.to_owned())
            .or_default()
            .extend(needed);
        for i in imports {
            self.prefetch_module(url, &i.specifier, i.kind);
        }
    }

    /// The URL module `url`, imported by `referrer`, is requested from.
    fn upgraded_module(&self, referrer: &str, url: String) -> String {
        let owner = integrity::owner_of_script(&self.env, referrer);
        if csp::settle(&self.env)
            && let Some(u) = csp::upgraded(&self.env, owner, &url)
        {
            return u;
        }
        url
    }

    /// Whether the deferred scripts are all here and so short that running
    /// them takes no longer than a few frames.
    fn deferred_scripts_quick(&self) -> bool {
        let st = self.state.borrow();
        if !st.deferred.iter().all(PendingScript::fetched) {
            return false;
        }
        let imports = self.module_imports.borrow();
        let modules = self.modules.borrow();
        let own = |p: &PendingScript| p.source.as_ref().map_or(0, String::len);
        let mut size: usize = st.deferred.iter().map(own).sum();
        // What the module scripts import runs with them.
        let mut open: Vec<&str> = st
            .deferred
            .iter()
            .filter(|p| p.module)
            .map(|p| p.url.as_str())
            .collect();
        let mut seen: std::collections::HashSet<&str> = open.iter().copied().collect();
        while let Some(m) = open.pop() {
            for dep in imports.get(m).into_iter().flatten() {
                if seen.insert(dep) {
                    if st.module_fetches.iter().any(|(_, u)| u == dep) {
                        return false;
                    }
                    size += modules
                        .get(dep)
                        .and_then(Option::as_ref)
                        .map_or(0, String::len);
                    open.push(dep);
                }
            }
        }
        size <= crate::QUICK_SCRIPTS
    }

    /// Whether a module is still being fetched that the one with the
    /// [`module_key`] `entry` needs, or that one itself.
    fn module_pending(&self, entry: &str) -> bool {
        let st = self.state.borrow();
        if st.module_fetches.is_empty() {
            return false;
        }
        let imports = self.module_imports.borrow();
        let mut seen = std::collections::HashSet::from([entry]);
        let mut open = vec![entry];
        while let Some(m) = open.pop() {
            if st.module_fetches.iter().any(|(_, u)| u == m) {
                return true;
            }
            for dep in imports.get(m).into_iter().flatten() {
                if seen.insert(dep) {
                    open.push(dep);
                }
            }
        }
        false
    }

    /// Whether `import(specifier)` in `referrer` (the VM calls it `id`) has
    /// to wait for modules, which are requested here: loading them one by
    /// one where the VM needs them would hold up the page for the time of
    /// all these requests.
    /// <https://html.spec.whatwg.org/multipage/webappapis.html#hostloadimportedmodule>
    pub(crate) fn import_waits(
        &self,
        referrer: &str,
        specifier: &str,
        kind: ModuleType,
        id: u64,
    ) -> bool {
        // (A worker's creator hears of the requests as they are made.)
        if self.creator_guard.borrow().is_some() {
            return false;
        }
        let Ok(url) = self.resolve_module(referrer, specifier) else {
            return false;
        };
        let entry = module_key(&self.upgraded_module(referrer, url), kind);
        self.prefetch_module(referrer, specifier, kind);
        let waits = self.module_pending(&entry);
        if waits {
            self.state.borrow_mut().waiting_imports.push((id, entry));
        }
        waits
    }

    /// Queues the `import()`s that have their modules now.
    fn promote_ready_imports(&self) {
        let waiting = std::mem::take(&mut self.state.borrow_mut().waiting_imports);
        let (waiting, ready): (Vec<_>, Vec<_>) = waiting
            .into_iter()
            .partition(|(_, entry)| self.module_pending(entry));
        let mut st = self.state.borrow_mut();
        st.waiting_imports = waiting;
        st.tasks
            .extend(ready.into_iter().map(|(id, _)| Task::Import(id)));
    }

    /// Starts prefetching the module `spec` that the one at `url` imports,
    /// and what that one imports, unless it is known already.
    fn prefetch_module(&self, url: &str, spec: &str, kind: ModuleType) {
        let Ok(mut dep) = self.resolve_module(url, spec) else {
            return;
        };
        let owner = integrity::owner_of_script(&self.env, url);
        let policy = csp::settle(&self.env);
        if policy && let Some(u) = csp::upgraded(&self.env, owner, &dep) {
            dep = u;
        }
        let entry = module_key(&dep, kind);
        let known = self.modules.borrow().contains_key(&entry)
            || self
                .state
                .borrow()
                .module_fetches
                .iter()
                .any(|(_, u)| *u == entry);
        if known {
            return;
        }
        let metadata = self.integrity_of_module(&dep);
        // (What the policy blocks is reported when it is imported.)
        let mut guard = None;
        if policy {
            let effective = module_directive(kind);
            let request = self.metadata_of_import(url, &metadata);
            if csp::would_block(&self.env, owner, effective, &request, &dep) {
                return;
            }
            guard = csp::guard(&self.env, owner, None, effective, &request);
            self.note_script(&dep, request);
        }
        let blocked = kind == ModuleType::Script
            && integrity::would_block(
                &self.env,
                owner,
                integrity::Destination::Script,
                &dep,
                true,
                &metadata,
            );
        if blocked {
            return;
        }
        // What it imports belongs to the same document.
        if let Some(realm) = rustomium_bindings::frames::script_realm(&self.env, url) {
            rustomium_bindings::frames::register_script_realm(&self.env, &dep, realm);
        }
        let (src, _, fetch) = self.start_fetch_with(
            owner,
            &dep,
            kind,
            crate::CorsSetting::Anonymous,
            &metadata,
            guard.as_deref(),
        );
        match (src, fetch) {
            (Some(src), _) => {
                self.modules.borrow_mut().insert(entry, Some(src.clone()));
                if kind == ModuleType::Script {
                    self.prefetch_imports(&dep, &src);
                }
            }
            (None, Some(id)) => self.state.borrow_mut().module_fetches.push((id, entry)),
            (None, None) => {
                self.modules.borrow_mut().insert(entry, None);
            }
        }
    }
}

/// The [`rustomium_bindings::ScriptHooks`] of a page.
#[derive(Debug)]
pub(crate) struct PageHooks {
    shared: Weak<Shared>,
}

impl PageHooks {
    pub(crate) fn new(shared: &Rc<Shared>) -> Self {
        Self {
            shared: Rc::downgrade(shared),
        }
    }
}

impl rustomium_bindings::ScriptHooks for PageHooks {
    fn trace_nodes(&self, report: &mut dyn FnMut(NodeId)) {
        let Some(s) = self.shared.upgrade() else {
            return;
        };
        let Ok(st) = s.state.try_borrow() else {
            return;
        };
        for p in st
            .blocking
            .iter()
            .chain(&st.deferred)
            .chain(&st.waiting_async)
        {
            report(p.element);
        }
        for t in &st.tasks {
            match t {
                Task::Script(p) => report(p.element),
                Task::FrameLoad(n) | Task::FrameDocLoad(n, ..) | Task::FrameWritten(n, _) => {
                    report(*n);
                }
                Task::Load
                | Task::Net(..)
                | Task::FrameCommit(..)
                | Task::TheEnd
                | Task::Import(_) => {}
            }
        }
        for &n in &st.current_script {
            report(n);
        }
        for (_, frame, _) in &st.frame_fetches {
            report(*frame);
        }
    }

    fn gc_blocked(&self) -> bool {
        self.shared
            .upgrade()
            .is_some_and(|s| s.state.try_borrow().is_err())
    }

    fn document_write(&self, vm: &mut Vm, document: NodeId, text: &str) -> JsResult<()> {
        let Some(s) = self.shared.upgrade() else {
            return Ok(());
        };
        if document != s.document {
            return write_frame_document(vm, &s, document, text);
        }
        let (insertion_point, blocked, ended) = {
            let st = s.state.borrow();
            (
                st.script_nesting > 0,
                st.blocking.is_some(),
                st.parsing_done,
            )
        };
        let has_parser = s.parser.borrow().is_some();
        if !has_parser || (!insertion_point && ended) {
            // No insertion point: an implicit document.open().
            open_document(vm, &s);
        } else if !insertion_point {
            // A parser is active but no script is running (e.g. a timer
            // while the network is slow): ignore, as browsers do for
            // documents still loading with a blocked parser.
            let mut p = s.parser.borrow_mut();
            if let Some(p) = p.as_mut() {
                p.push(text);
            }
            return Ok(());
        }
        {
            let mut p = s.parser.borrow_mut();
            let Some(parser) = p.as_mut() else {
                return Ok(());
            };
            if blocked {
                // A pending parsing-blocking script: just insert.
                parser.push(text);
                return Ok(());
            }
        }
        let first = {
            let mut p = s.parser.borrow_mut();
            match p.as_mut() {
                Some(parser) => parser.write(text),
                None => return Ok(()),
            }
        };
        run_parser_from(vm, &s, first)
    }

    fn document_open(&self, vm: &mut Vm, document: NodeId) -> JsResult<()> {
        let Some(s) = self.shared.upgrade() else {
            return Ok(());
        };
        if document != s.document {
            open_frame_document(vm, &s, document);
            return Ok(());
        }
        if s.state.borrow().script_nesting > 0 {
            return Ok(());
        }
        open_document(vm, &s);
        Ok(())
    }

    fn document_close(&self, vm: &mut Vm, document: NodeId) -> JsResult<()> {
        let Some(s) = self.shared.upgrade() else {
            return Ok(());
        };
        if document != s.document {
            return close_frame_document(vm, &s, document);
        }
        if s.state.borrow().script_nesting > 0 {
            return Ok(());
        }
        let outcome = {
            let mut p = s.parser.borrow_mut();
            match p.as_mut() {
                Some(parser) => parser.end(),
                None => return Ok(()),
            }
        };
        run_parser_from(vm, &s, outcome)
    }

    fn script_connected(&self, vm: &mut Vm, script: NodeId) -> JsResult<()> {
        let Some(s) = self.shared.upgrade() else {
            return Ok(());
        };
        prepare_script(vm, &s, script, false)
    }

    fn ready_state(&self, document: NodeId) -> &'static str {
        match self.shared.upgrade() {
            Some(s) if s.document == document => s.ready_state(),
            _ => "complete",
        }
    }

    fn current_script(&self, document: NodeId) -> Option<NodeId> {
        let s = self.shared.upgrade()?;
        let st = s.state.borrow();
        let dom = s.env.dom.borrow();
        // The innermost executing script of that document (the stack holds
        // the scripts of every document of this page, frames included).
        st.current_script
            .iter()
            .rev()
            .copied()
            .find(|&el| dom.node_document(el) == document)
    }

    fn load_frame(&self, vm: &mut Vm, frame: NodeId, url: &str) -> rustomium_bindings::FrameLoad {
        use rustomium_bindings::FrameLoad;
        let Some(s) = self.shared.upgrade() else {
            return FrameLoad::Failed;
        };
        let url = s.resolve(url.trim());
        let initial = rustomium_bindings::frames::frame_is_initial(vm, frame);
        let provisional = rustomium_bindings::frames::frame_is_provisional(&s.env, frame);
        let id = {
            let mut st = s.state.borrow_mut();
            // A new navigation of the frame cancels the one still loading
            // (its document is never installed), and the `load` event of a
            // provisional document.
            let st = &mut *st;
            st.frame_fetches.retain(|(_, f, _)| *f != frame);
            let fetches = &st.frame_fetches;
            st.frame_begun
                .retain(|id, _| fetches.iter().any(|(i, _, _)| i == id));
            if provisional {
                st.tasks.retain(|t| {
                    !matches!(t, Task::FrameLoad(f) | Task::FrameDocLoad(f, _, _) if *f == frame)
                });
            }
            st.next_fetch += 1;
            FetchId(st.next_fetch)
        };
        let options = crate::FrameOptions {
            csp: csp::frame_guard(&s.env, frame),
            ancestors: csp::ancestor_origins(&s.env, frame),
            submission: s.env.state.borrow().frame_submission.clone(),
        };
        let at = loadtiming::start_clock(&s.env);
        let begun = {
            let st = s.env.state.borrow();
            FrameBegun {
                at,
                resource: st.frame_attributes,
                kind: st.frame_navigation,
                submission: st.frame_submission.clone(),
            }
        };
        let response = s.host.borrow_mut().fetch_frame_with(&url, id, options);
        let timing = s.host.borrow_mut().take_timing();
        let response = match response {
            FetchResponse::Document(mut doc) => {
                doc.timing = doc.timing.or(timing);
                FetchResponse::Document(doc)
            }
            FetchResponse::Ready(src) => {
                let mut doc = crate::FrameDocument::new(url.clone(), src);
                doc.timing = timing;
                FetchResponse::Document(Box::new(doc))
            }
            FetchResponse::Failed => {
                s.frame_timed(frame, None, timing, &begun);
                FetchResponse::Failed
            }
            other => other,
        };
        match response {
            // The first document of a frame (replacing its initial
            // `about:blank`) is installed right away, so scripts that run
            // after inserting the frame see it (and its WindowProxy-less
            // Window keeps its identity); later navigations complete in a
            // later task.
            FetchResponse::Document(mut doc) if initial => {
                let outcome = frame_outcome(&s, frame, &doc, begun.resource);
                let node = (outcome == FrameOutcome::Shown).then(|| parse_frame_document(&s, &doc));
                s.frame_timed(frame, node, doc.timing.take(), &begun);
                match (node, outcome) {
                    (Some(node), _) => FrameLoad::Document(node),
                    (_, FrameOutcome::Refused) => FrameLoad::Refused,
                    (_, FrameOutcome::Failed) => FrameLoad::Failed,
                    _ => FrameLoad::Nothing,
                }
            }
            FetchResponse::Document(doc) => {
                let mut st = s.state.borrow_mut();
                st.frame_begun.insert(id, begun);
                st.frame_fetches.push((id, frame, url));
                st.tasks.push_back(Task::FrameCommit(id, doc));
                FrameLoad::Pending
            }
            FetchResponse::Pending(id) => {
                let mut st = s.state.borrow_mut();
                st.frame_begun.insert(id, begun);
                st.frame_fetches.push((id, frame, url.clone()));
                FrameLoad::Pending
            }
            // (`Ready` was turned into a `Document` above.)
            FetchResponse::Ready(_) | FetchResponse::Failed => FrameLoad::Failed,
        }
    }

    fn error_page(&self, url: &str) -> Option<String> {
        self.shared.upgrade()?.host.borrow().error_page(url)
    }

    fn frame_document_ready(&self, vm: &mut Vm, frame: NodeId, scripting: bool) {
        if let Some(s) = self.shared.upgrade() {
            let _ = run_frame_document(vm, &s, frame, scripting);
        }
    }

    fn frame_loaded(&self, _vm: &mut Vm, frame: NodeId) {
        if let Some(s) = self.shared.upgrade() {
            s.state.borrow_mut().tasks.push_back(Task::FrameLoad(frame));
        }
    }

    fn frame_load_dropped(&self, frame: NodeId) {
        let Some(s) = self.shared.upgrade() else {
            return;
        };
        let mut st = s.state.borrow_mut();
        let st = &mut *st;
        st.frame_fetches.retain(|(_, f, _)| *f != frame);
        let fetches = &st.frame_fetches;
        st.frame_begun
            .retain(|id, _| fetches.iter().any(|(i, _, _)| i == id));
    }
}

/// What becomes of a frame its document was requested for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameOutcome {
    Shown,
    /// `frame-ancestors` forbids it.
    Refused,
    /// An error page, or the fallback content of an `<object>`.
    Failed,
    Nothing,
    Download,
    Stays,
}

/// What becomes of `frame` when `doc` arrives. `own`: it was asked for by
/// the element's attributes.
fn frame_outcome(
    s: &Rc<Shared>,
    frame: NodeId,
    doc: &crate::FrameDocument,
    own: bool,
) -> FrameOutcome {
    let is = |name| s.env.dom.borrow().is_html_element(frame, name);
    match doc.content {
        FrameContent::Error => return FrameOutcome::Failed,
        FrameContent::Stays => return FrameOutcome::Stays,
        // (These two only try what they can show.)
        FrameContent::Download if own && is("object") => return FrameOutcome::Failed,
        FrameContent::Download if own && is("embed") => return FrameOutcome::Nothing,
        FrameContent::Download => return FrameOutcome::Download,
        FrameContent::Page | FrameContent::Made | FrameContent::Nothing => {}
    }
    if framing_refused(s, frame, doc) {
        FrameOutcome::Refused
    } else if own && doc.error_status && is("object") {
        FrameOutcome::Failed
    } else if doc.content == FrameContent::Nothing {
        FrameOutcome::Nothing
    } else {
        FrameOutcome::Shown
    }
}

/// Whether the policies of `doc` forbid showing it in `frame`
/// (`frame-ancestors`).
fn framing_refused(s: &Rc<Shared>, frame: NodeId, doc: &crate::FrameDocument) -> bool {
    !doc.policies.csp.is_empty()
        && csp::framing_refused(
            &s.env,
            &doc.policies.csp,
            &doc.url,
            &csp::ancestor_origins(&s.env, frame),
        )
}

/// Whether `essence` is an XML MIME type (HTML: "XML MIME type").
fn is_xml_mime(essence: &str) -> bool {
    matches!(essence, "text/xml" | "application/xml") || essence.ends_with("+xml")
}

/// Parses a frame's document: XML for an XML MIME type, HTML for another
/// type; without one, XML or HTML by file extension.
fn parse_frame_document(s: &Rc<Shared>, frame_doc: &crate::FrameDocument) -> NodeId {
    let doc = {
        let (url, source) = (frame_doc.url.as_str(), frame_doc.source.as_str());
        let path = url.split(['?', '#']).next().unwrap_or(url);
        let made = frame_doc.content == FrameContent::Made;
        let ct = if made {
            None
        } else if let Some(ct) = frame_doc.content_type.as_deref() {
            is_xml_mime(ct).then_some(ct)
        } else if path.ends_with(".xml") {
            Some("application/xml")
        } else if path.ends_with(".xhtml") || path.ends_with(".xht") {
            Some("application/xhtml+xml")
        } else if path.ends_with(".svg") {
            Some("image/svg+xml")
        } else {
            None
        };
        let mut dom = s.env.dom.borrow_mut();
        let doc = match ct {
            Some(ct) => match &frame_doc.decode_error {
                Some(e) => rustomium_dom::parse_xml_document_with_error(&mut dom, source, ct, e).0,
                None => rustomium_dom::parse_xml_document(&mut dom, source, ct).0,
            },
            None => rustomium_dom::parse_document(
                &mut dom,
                source,
                rustomium_dom::ParseOptions::default(),
            ),
        };
        if let Some(d) = dom.document_data_mut(doc) {
            d.url = Some(url.into());
            d.xml_document_interface = false;
            d.encoding = frame_doc.encoding;
            if made {
                d.content_type = frame_doc.content_type.as_deref().map(Into::into);
            }
        }
        doc
    };
    if frame_doc.content == FrameContent::Made && !frame_doc.policies.is_empty() {
        csp::exempt_content(&s.env, doc);
    }
    rustomium_bindings::policies::set_policies(&s.env, Some(doc), frame_doc.policies.clone());
    doc
}

/// Runs a frame document's scripts in the frame's realm (in tree order;
/// external classic scripts are fetched synchronously), fires
/// `DOMContentLoaded` and the window's `load`, then queues the frame
/// element's `load` event.
fn run_frame_document(vm: &mut Vm, s: &Rc<Shared>, frame: NodeId, scripting: bool) -> JsResult<()> {
    let Some(w) = rustomium_bindings::frames::window_for_frame(&s.env, frame) else {
        return Ok(());
    };
    let Some(doc) = w.document.get() else {
        return Ok(());
    };
    let saved = vm.realm;
    vm.realm = w.realm;
    let r = (|| -> JsResult<()> {
        rustomium_bindings::dom::custom_elements::upgrade_parsed(vm, doc);
        if scripting && s.scripting {
            let scripts: Vec<NodeId> = {
                let dom = s.env.dom.borrow();
                dom.descendants(doc)
                    .filter(|&n| is_script(&dom, n))
                    .collect()
            };
            let base = s
                .env
                .dom
                .borrow()
                .document_data(doc)
                .and_then(|d| d.url.as_deref().map(str::to_owned))
                .filter(|u| !u.starts_with("about:"))
                .unwrap_or_else(|| s.url.clone());
            let doc_url = s
                .env
                .dom
                .borrow()
                .document_data(doc)
                .and_then(|d| d.url.as_deref().map(str::to_owned))
                .unwrap_or_else(|| "about:blank".into());
            for el in scripts {
                let before = csp::set_parsing(&s.env, Some(el));
                s.running.borrow_mut().push(doc);
                let run = run_frame_script(vm, s, el, &base, &doc_url, w.realm);
                s.running.borrow_mut().pop();
                csp::set_parsing(&s.env, before);
                run?;
            }
        }
        let d = rustomium_bindings::rt::wrap_node(vm, doc);
        events::fire_event(vm, d, "DOMContentLoaded", true, false)?;
        microtask_checkpoint(vm, s)
    })();
    vm.realm = saved;
    // A newer document supersedes a pending `load` of an earlier one.
    let mut st = s.state.borrow_mut();
    st.tasks
        .retain(|t| !matches!(t, Task::FrameLoad(f) | Task::FrameDocLoad(f, _, _) if *f == frame));
    let gated = st.frame_gate.is_some() || s.frames_delay(&st, doc);
    if r.is_err() {
        st.tasks.push_back(Task::FrameLoad(frame));
        drop(st);
        return r;
    }
    if gated {
        // `load` once the document's subresources loaded.
        st.tasks
            .push_back(Task::FrameDocLoad(frame, doc, std::time::Instant::now()));
        drop(st);
        return r;
    }
    drop(st);
    frame_document_load(vm, s, frame, doc)
}

/// Fires the window `load` of frame document `doc` (if frame element
/// `frame` still shows it) and queues the frame element's `load`.
fn frame_document_load(vm: &mut Vm, s: &Rc<Shared>, frame: NodeId, doc: NodeId) -> JsResult<()> {
    let Some(w) = rustomium_bindings::frames::window_for_frame(&s.env, frame) else {
        return Ok(());
    };
    if w.document.get() != Some(doc) {
        return Ok(());
    }
    let r = fire_frame_load(vm, s, &w);
    let mut st = s.state.borrow_mut();
    st.tasks
        .retain(|t| !matches!(t, Task::FrameLoad(f) if *f == frame));
    st.tasks.push_back(Task::FrameLoad(frame));
    drop(st);
    r
}

/// Fires `load` and `pageshow` at the window `w` of a frame.
fn fire_frame_load(
    vm: &mut Vm,
    s: &Rc<Shared>,
    w: &rustomium_bindings::state::WindowInfo,
) -> JsResult<()> {
    let saved = std::mem::replace(&mut vm.realm, w.realm);
    let r = events::fire_event(vm, w.global, "load", false, false)
        .and_then(|_| microtask_checkpoint(vm, s))
        .and_then(|_| events::fire_pageshow(vm, w.global))
        .and_then(|_| microtask_checkpoint(vm, s));
    vm.realm = saved;
    r
}

fn run_frame_script(
    vm: &mut Vm,
    s: &Rc<Shared>,
    el: NodeId,
    base: &str,
    doc_url: &str,
    realm: oxide_js::vm::RealmId,
) -> JsResult<()> {
    csp::settle(&s.env);
    let (src, text, kind, cors, integrity, owner) = {
        let dom = s.env.dom.borrow();
        if !dom.contains(el) || !dom.is_connected(el) {
            return Ok(());
        }
        (
            script_src(&dom, el),
            script_text(&dom, el),
            script_kind(&dom, el),
            crate::CorsSetting::from_attribute(dom.get_attribute(el, "crossorigin")),
            integrity_attribute(&dom, el).unwrap_or_default(),
            dom.node_document(el),
        )
    };
    let Some(module) = kind else {
        return Ok(());
    };
    if !s.env.state.borrow_mut().started_scripts.insert(el) {
        return Ok(());
    }
    let cors = if module { cors.for_module() } else { cors };
    if src.is_none() && s.inline_blocked(el, &text, true) {
        return Ok(());
    }
    let resolve = |src: &str| {
        rustomium_url::Url::parse(base)
            .ok()
            .and_then(|b| b.join(src.trim()).ok())
            .map(|u| u.href())
    };
    let (source, url) = match &src {
        Some(src) => {
            let Some(mut url) = resolve(src) else {
                return fire_element_event(vm, el, "error");
            };
            let fetched = match s.check_element(el, &mut url, cors, &integrity, true) {
                Err(()) => None,
                Ok(guard) => s.fetch_now(
                    Some(owner),
                    &url,
                    ModuleType::Script,
                    cors,
                    &integrity,
                    guard.as_deref(),
                ),
            };
            match fetched {
                Some(body) => (body, url),
                None => return fire_element_event(vm, el, "error"),
            }
        }
        None => (text, doc_url.to_owned()),
    };
    rustomium_bindings::frames::register_script_realm(&s.env, &url, realm);
    if module {
        execute_module(vm, s, el, &source, &url, src.is_none())?;
    } else {
        execute_script(vm, s, el, &source, &url, false)?;
    }
    if src.is_some() {
        fire_element_event(vm, el, "load")?;
    }
    Ok(())
}

/// The window of a same-origin frame document of this page (not the
/// page's own document).
fn frame_window(s: &Shared, doc: NodeId) -> Option<rustomium_bindings::state::WindowInfo> {
    rustomium_bindings::frames::window_for_document(&s.env, doc).filter(|w| w.frame.is_some())
}

/// `document.open()` on a frame's document: replaces its children and
/// starts a script-created parser for it. Ignored while that parser runs
/// one of the document's scripts.
fn open_frame_document(vm: &mut Vm, s: &Rc<Shared>, doc: NodeId) {
    if frame_window(s, doc).is_none() || s.frame_writes.borrow().contains_key(&doc) {
        return;
    }
    let children: Vec<NodeId> = s.env.dom.borrow().children(doc).collect();
    for c in children {
        rustomium_bindings::dom::mutation::remove(vm, c);
    }
    let sink = GenericDomSink::new(EnvDom(s.env.clone()), doc).with_declarative_shadow_roots(true);
    let opts = TreeBuilderOptions {
        scripting: s.scripting,
        iframe_srcdoc: false,
        pause_on_scripts: s.scripting,
    };
    // Those around it wait until it is closed, as in Chrome. (Not for what
    // its own scripts write while it loads: its end is the document's.)
    if !s.running.borrow().contains(&doc) {
        let mut opened = s.opened.borrow_mut();
        opened.retain(|d| frame_window(s, *d).is_some());
        opened.insert(doc);
    }
    s.frame_parsers
        .borrow_mut()
        .insert(doc, HtmlParser::for_document(sink, opts));
}

/// `document.write()` on a frame's document (e.g. a harness writing a
/// whole test document into an `about:blank` iframe): parses the text
/// with the document's script-created parser (an implicit `open()` first)
/// and runs the scripts it completes, in the frame's realm.
fn write_frame_document(vm: &mut Vm, s: &Rc<Shared>, doc: NodeId, text: &str) -> JsResult<()> {
    let Some(w) = frame_window(s, doc) else {
        return Ok(());
    };
    // Written by one of the document's own scripts: inserted when it ends.
    if let Some(buf) = s.frame_writes.borrow_mut().get_mut(&doc) {
        buf.push_str(text);
        return Ok(());
    }
    if !s.frame_parsers.borrow().contains_key(&doc) {
        open_frame_document(vm, s, doc);
    }
    let Some(mut parser) = s.frame_parsers.borrow_mut().remove(&doc) else {
        return Ok(());
    };
    let outcome = parser.write(text);
    drive_frame_parser(vm, s, doc, &w, parser, outcome)
}

/// `document.close()` on a frame's document: ends its script-created
/// parser (the document then fires `DOMContentLoaded` and `load`).
fn close_frame_document(vm: &mut Vm, s: &Rc<Shared>, doc: NodeId) -> JsResult<()> {
    let Some(w) = frame_window(s, doc) else {
        return Ok(());
    };
    if s.frame_writes.borrow().contains_key(&doc) {
        return Ok(());
    }
    let Some(mut parser) = s.frame_parsers.borrow_mut().remove(&doc) else {
        return Ok(());
    };
    let outcome = parser.end();
    drive_frame_parser(vm, s, doc, &w, parser, outcome)
}

/// Where a frame document's scripts run.
struct FrameScripts<'a> {
    doc: NodeId,
    realm: oxide_js::vm::RealmId,
    base: &'a str,
    doc_url: &'a str,
}

/// Processes a frame document's parser output until it needs input or
/// finishes: each script it pauses on runs with the rest of the input
/// held, and the text the script wrote is parsed (scripts included)
/// before that input, at the insertion point.
fn pump_frame_parser(
    vm: &mut Vm,
    s: &Rc<Shared>,
    f: &FrameScripts<'_>,
    parser: &mut Parser,
    mut outcome: RunOutcome,
) -> JsResult<RunOutcome> {
    loop {
        csp::settle(&s.env);
        rustomium_bindings::frames::connect_frames_in(vm, f.doc);
        rustomium_bindings::dom::custom_elements::upgrade_parsed(vm, f.doc);
        if outcome != RunOutcome::Paused {
            return Ok(outcome);
        }
        rustomium_bindings::media::connect_media_in(vm, f.doc);
        if let Some(el) = parser.builder_mut().take_pending_script() {
            note_script_start(s, el, parser);
            let held = parser.hold();
            let r = run_frame_script(vm, s, el, f.base, f.doc_url, f.realm);
            let written = s
                .frame_writes
                .borrow_mut()
                .get_mut(&f.doc)
                .map(std::mem::take)
                .unwrap_or_default();
            let r = r.and_then(|()| {
                if written.is_empty() {
                    return Ok(());
                }
                let o = parser.write(&written);
                pump_frame_parser(vm, s, f, parser, o).map(drop)
            });
            parser.release(held);
            r?;
        }
        outcome = parser.resume();
    }
}

/// Runs a frame document's script-created parser until it needs input
/// or finishes, executing the scripts it pauses on.
fn drive_frame_parser(
    vm: &mut Vm,
    s: &Rc<Shared>,
    doc: NodeId,
    w: &rustomium_bindings::state::WindowInfo,
    mut parser: Parser,
    outcome: RunOutcome,
) -> JsResult<()> {
    let base = s
        .env
        .dom
        .borrow()
        .document_data(doc)
        .and_then(|d| d.url.as_deref().map(str::to_owned))
        .filter(|u| !u.starts_with("about:"))
        .unwrap_or_else(|| s.url.clone());
    let doc_url = s
        .env
        .dom
        .borrow()
        .document_data(doc)
        .and_then(|d| d.url.as_deref().map(str::to_owned))
        .unwrap_or_else(|| "about:blank".into());
    s.frame_writes.borrow_mut().insert(doc, String::new());
    let saved = vm.realm;
    vm.realm = w.realm;
    let ctx = FrameScripts {
        doc,
        realm: w.realm,
        base: &base,
        doc_url: &doc_url,
    };
    let r = pump_frame_parser(vm, s, &ctx, &mut parser, outcome)
        .map(|o| matches!(o, RunOutcome::Finished));
    s.frame_writes.borrow_mut().remove(&doc);
    let finished = match r {
        Ok(f) => f,
        Err(e) => {
            vm.realm = saved;
            return Err(e);
        }
    };
    if !finished {
        vm.realm = saved;
        s.frame_parsers.borrow_mut().insert(doc, parser);
        return Ok(());
    }
    s.opened.borrow_mut().remove(&doc);
    let d = rustomium_bindings::rt::wrap_node(vm, doc);
    let r = events::fire_event(vm, d, "DOMContentLoaded", true, false)
        .and_then(|_| microtask_checkpoint(vm, s));
    vm.realm = saved;
    r?;
    let mut st = s.state.borrow_mut();
    if let Some(frame) = w.frame
        && s.frames_delay(&st, doc)
    {
        st.tasks.push_back(Task::FrameWritten(frame, doc));
        return Ok(());
    }
    drop(st);
    fire_frame_load(vm, s, w)
}

/// `document.open()`: replaces the document's children and starts a new
/// script-created parser.
fn open_document(vm: &mut Vm, s: &Rc<Shared>) {
    let doc = s.document;
    let children: Vec<NodeId> = s.env.dom.borrow().children(doc).collect();
    for c in children {
        rustomium_bindings::dom::mutation::remove(vm, c);
    }
    let had_parser = s.parser.borrow().is_some();
    let sink = GenericDomSink::new(EnvDom(s.env.clone()), doc).with_declarative_shadow_roots(true);
    let opts = TreeBuilderOptions {
        scripting: s.scripting,
        iframe_srcdoc: false,
        pause_on_scripts: s.scripting,
    };
    *s.parser.borrow_mut() = Some(HtmlParser::for_document(sink, opts));
    if !had_parser {
        s.env.state.borrow_mut().parsing += 1;
    }
    let mut st = s.state.borrow_mut();
    st.parsing_done = false;
    st.input_ended = false;
}

/// Registers an import map (`<script type="importmap">`): its `imports`
/// entries, with addresses resolved against the document URL, and its
/// `integrity` metadata by module URL (an earlier map's entry for a URL
/// stays). `scopes` are ignored.
fn register_import_map(vm: &mut Vm, s: &Rc<Shared>, text: &str) -> JsResult<()> {
    use oxide_js::vm::PropertyKey;
    let global = Value::Object(vm.current_realm().global);
    let json = vm.get_v(&global, &PropertyKey::from_static("JSON"))?;
    let parse = vm.get_v(&json, &PropertyKey::from_static("parse"))?;
    let map = match vm.call(&parse, json, &[Value::str(text)]) {
        Ok(v) => v,
        Err(Throw::Halt(h)) => return Err(Throw::Halt(h)),
        Err(t) => return events::report_exception(vm, t),
    };
    let mut strings = |name: &'static str| -> JsResult<Vec<(String, String)>> {
        let list = vm.get_v(&map, &PropertyKey::from_static(name))?;
        let Value::Object(o) = list else {
            return Ok(Vec::new());
        };
        let mut entries = Vec::new();
        for k in vm.own_property_keys(o)? {
            if let Value::String(v) = vm.get(o, &k, &list)? {
                entries.push((k.to_js_string().to_rust_string(), v.to_rust_string()));
            }
        }
        Ok(entries)
    };
    let imports = strings("imports")?;
    let integrity = strings("integrity")?;
    s.import_map
        .borrow_mut()
        .extend(imports.into_iter().map(|(k, v)| (k, s.resolve(v.trim()))));
    let mut known = s.module_integrity.borrow_mut();
    for (key, metadata) in integrity {
        // (A bare specifier is no URL: such an entry means nothing.)
        if let Ok(url) = resolve_module_with(&[], &s.url, &key)
            && !known.iter().any(|(u, _)| *u == url)
        {
            known.push((url, metadata));
        }
    }
    Ok(())
}

/// The `integrity` attribute of a script element.
fn integrity_attribute(dom: &Dom, el: NodeId) -> Option<String> {
    dom.get_attribute(el, "integrity").map(str::to_owned)
}

/// `Some(false)` for classic scripts, `Some(true)` for module scripts,
/// `None` for data blocks.
fn script_kind(dom: &Dom, el: NodeId) -> Option<bool> {
    if dom
        .get_attribute(el, "type")
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("module"))
    {
        return Some(true);
    }
    is_classic_script(dom, el).then_some(false)
}

/// <https://html.spec.whatwg.org/multipage/speculative-loading.html>
fn speculation_rules(dom: &Dom, el: NodeId) -> bool {
    dom.get_attribute(el, "type")
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("speculationrules"))
}

fn is_classic_script(dom: &Dom, el: NodeId) -> bool {
    let ty = dom.get_attribute(el, "type");
    let lang = dom.get_attribute(el, "language");
    let ok_type = |t: &str| {
        let t = t.trim().to_ascii_lowercase();
        matches!(
            t.as_str(),
            "" | "text/javascript"
                | "application/javascript"
                | "application/ecmascript"
                | "application/x-ecmascript"
                | "application/x-javascript"
                | "text/ecmascript"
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
    };
    match (ty, lang) {
        (Some(t), _) if !t.is_empty() => ok_type(t),
        (_, Some(l)) if !l.is_empty() => ok_type(&format!("text/{l}")),
        _ => true,
    }
}

fn is_script(dom: &Dom, el: NodeId) -> bool {
    dom.is_html_element(el, "script") || is_svg_script(dom, el)
}

fn is_svg_script(dom: &Dom, el: NodeId) -> bool {
    dom.element(el).is_some_and(|e| {
        &*e.local_name == "script" && e.namespace == Some(rustomium_dom::Namespace::Svg)
    })
}

/// The URL attribute of a script element: `src`, or for an SVG one `href`
/// (or `xlink:href`).
fn script_src(dom: &Dom, el: NodeId) -> Option<String> {
    let e = dom.element(el)?;
    let src = if is_svg_script(dom, el) {
        e.attribute_ns(None, "href")
            .or_else(|| e.attribute_ns(Some(&rustomium_dom::Namespace::XLink), "href"))
    } else {
        e.attribute("src")
    };
    src.map(str::to_owned)
}

fn script_text(dom: &Dom, el: NodeId) -> String {
    dom.children(el)
        .filter_map(|c| match dom.data(c) {
            rustomium_dom::NodeData::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect()
}

/// "Prepare the script element".
fn prepare_script(vm: &mut Vm, s: &Rc<Shared>, el: NodeId, parser_inserted: bool) -> JsResult<()> {
    if !s.scripting {
        return Ok(());
    }
    {
        let dom = s.env.dom.borrow();
        if !dom.contains(el)
            || !dom.is_connected(el)
            || s.env.state.borrow().started_scripts.contains(&el)
        {
            return Ok(());
        }
        // Scripting is disabled in documents without a browsing context
        // (`new Document()`, `createHTMLDocument()`, clones).
        let doc = dom.node_document(el);
        if doc != s.document
            && rustomium_bindings::frames::window_for_document(&s.env, doc).is_none()
        {
            return Ok(());
        }
    }
    let text = script_text(&s.env.dom.borrow(), el);
    let text = rustomium_bindings::trusted_types::script_text(vm, el, text, parser_inserted)?;
    let Some(text) = text else {
        return Ok(());
    };
    // (A default policy that was asked may have changed the element.)
    let (kind, src, is_async, is_defer, cors, integrity) = {
        let dom = s.env.dom.borrow();
        if !dom.contains(el) || !dom.is_connected(el) {
            return Ok(());
        }
        let import_map = dom.node_document(el) == s.document
            && dom
                .get_attribute(el, "type")
                .is_some_and(|t| t.trim().eq_ignore_ascii_case("importmap"));
        let kind = if import_map {
            Some(None)
        } else {
            script_kind(&dom, el).map(Some)
        };
        (
            kind,
            script_src(&dom, el),
            dom.get_attribute(el, "async").is_some(),
            dom.get_attribute(el, "defer").is_some(),
            crate::CorsSetting::from_attribute(dom.get_attribute(el, "crossorigin")),
            integrity_attribute(&dom, el),
        )
    };
    // (Speculation rules only advise: they are read for their errors, and
    // nothing is loaded ahead.)
    if kind.is_none() && src.is_none() && speculation_rules(&s.env.dom.borrow(), el) {
        if s.env.state.borrow_mut().started_scripts.insert(el)
            && let Err(e) = rustomium_bindings::browser::check_speculation_rules(&text)
        {
            let message = format!("Speculation rules are not a JSON object: {e}");
            rustomium_bindings::dom::window::console_message(vm, "warn", &message);
        }
        return Ok(());
    }
    // (An import map is one even without text.)
    let Some(kind) = kind.filter(|k| k.is_none() || src.is_some() || !text.is_empty()) else {
        return Ok(());
    };
    if !s.env.state.borrow_mut().started_scripts.insert(el) {
        return Ok(());
    }
    let Some(module) = kind else {
        // (An import map is inline code to the policy.)
        if csp::inline_script(&s.env, el, parser_inserted, &text) {
            return Ok(());
        }
        return register_import_map(vm, s, &text);
    };
    if src.is_none() && s.inline_blocked(el, &text, parser_inserted) {
        return Ok(());
    }
    if module {
        // Module scripts are deferred (or async); inline ones keep their
        // text, external ones are fetched. Their static imports are
        // prefetched before they run.
        let mut url = match &src {
            Some(src) => s.resolve(src.trim()),
            None => s.url.clone(),
        };
        let (source, failed, fetch) = match &src {
            Some(_) => {
                let integrity = integrity.unwrap_or_else(|| s.integrity_of_module(&url));
                s.start_element_fetch(el, &mut url, cors.for_module(), &integrity, parser_inserted)
            }
            None => (Some(text), false, None),
        };
        if let Some(src) = &source {
            s.prefetch_imports(&url, src);
        }
        let pending = PendingScript {
            element: el,
            url,
            source,
            failed,
            fetch,
            module: true,
            inline: src.is_none(),
        };
        let mut st = s.state.borrow_mut();
        if parser_inserted && !is_async {
            st.deferred.push_back(pending);
        } else {
            st.waiting_async.push(pending);
        }
        drop(st);
        promote_ready_modules(s);
        return Ok(());
    }
    let Some(src) = src else {
        vm.script_start = csp::script_start(&s.env, el);
        return execute_script(vm, s, el, &text, &s.url.clone(), parser_inserted);
    };
    if src.trim().is_empty() {
        fire_element_event(vm, el, "error")?;
        return Ok(());
    }
    let mut url = s.resolve(src.trim());
    let (source, failed, fetch) = s.start_element_fetch(
        el,
        &mut url,
        cors,
        &integrity.unwrap_or_default(),
        parser_inserted,
    );
    let pending = PendingScript {
        element: el,
        url,
        source,
        failed,
        fetch,
        module: false,
        inline: false,
    };
    if parser_inserted && is_defer && !is_async {
        s.state.borrow_mut().deferred.push_back(pending);
        return Ok(());
    }
    if parser_inserted && !is_async {
        if pending.source.is_some() || pending.failed {
            return run_pending(vm, s, pending, true);
        }
        s.state.borrow_mut().blocking = Some(pending);
        return Ok(());
    }
    let mut st = s.state.borrow_mut();
    if pending.source.is_some() || pending.failed {
        st.tasks.push_back(Task::Script(pending));
    } else {
        st.waiting_async.push(pending);
    }
    Ok(())
}

fn fire_element_event(vm: &mut Vm, el: NodeId, ty: &str) -> JsResult<()> {
    let w = rustomium_bindings::rt::wrap_node(vm, el);
    events::fire_event(vm, w, ty, false, false).map(drop)
}

/// Moves async / dynamically inserted module scripts whose source and
/// imports are available to the task queue.
fn promote_ready_modules(s: &Rc<Shared>) {
    let ready: Vec<NodeId> = {
        let st = s.state.borrow();
        st.waiting_async
            .iter()
            .filter(|p| p.module && p.fetched() && !s.module_pending(&p.url))
            .map(|p| p.element)
            .collect()
    };
    let mut st = s.state.borrow_mut();
    let mut i = 0;
    while i < st.waiting_async.len() {
        if ready.contains(&st.waiting_async[i].element) {
            let p = st.waiting_async.remove(i);
            st.tasks.push_back(Task::Script(p));
        } else {
            i += 1;
        }
    }
}

/// Runs a module script: links and evaluates its graph (imports come from
/// the prefetch cache or a blocking fetch); errors are reported. False
/// when a module of the graph could not be fetched: that is no exception,
/// the element gets an `error` event only
/// (<https://html.spec.whatwg.org/multipage/webappapis.html#fetch-the-descendants-of-and-link-a-module-script>).
///
/// An external module script whose URL is already in the module map (an
/// earlier `<script type=module>` with the same `src`, a static import or
/// `import()`) uses that module, which is evaluated once
/// (<https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-single-module-script>
/// step 3: the module map is keyed by URL).
fn execute_module(
    vm: &mut Vm,
    s: &Rc<Shared>,
    el: NodeId,
    source: &str,
    url: &str,
    inline: bool,
) -> JsResult<bool> {
    let w = rustomium_bindings::rt::wrap_node(vm, el);
    vm.root(&Value::Object(w));
    vm.script_path = url.to_owned();
    let realm = vm.realm;
    s.module_unfetched.set(false);
    let result = if inline {
        // An inline module gets a unique path so that it is not mistaken
        // for another inline module of the same document (or for a module
        // at the document's URL).
        vm.run_module(format!("{url}#inline-module-{}", el.to_bits()), source)
    } else if let Some(m) = vm
        .modules
        .iter()
        .position(|m| m.path == url && m.realm == realm)
    {
        let m = m as u32;
        vm.module_loaded(m)
            .and_then(|()| vm.link_module(m))
            .and_then(|()| vm.evaluate_module(m))
    } else {
        vm.run_module(url.to_owned(), source)
    };
    match result {
        Ok(promise) => {
            rustomium_bindings::rejections::report_evaluation(vm, &promise);
            microtask_checkpoint(vm, s)?;
            Ok(true)
        }
        Err(Throw::Halt(h)) => Err(Throw::Halt(h)),
        Err(_) if s.module_unfetched.get() => Ok(false),
        Err(t) => events::report_exception(vm, t).map(|()| true),
    }
}

fn run_pending(
    vm: &mut Vm,
    s: &Rc<Shared>,
    p: PendingScript,
    insertion_point: bool,
) -> JsResult<()> {
    if p.module {
        return match p.source {
            Some(src) => {
                let mut span = trace::span(Category::Js, "Evaluate module");
                span.arg_with("url", || p.url.clone());
                let fetched = execute_module(vm, s, p.element, &src, &p.url, p.inline)?;
                drop(span);
                if !fetched {
                    return fire_element_event(vm, p.element, "error");
                }
                // External scripts fire `load`, also when their source
                // was ready (cached) when they were prepared.
                if !p.inline {
                    fire_element_event(vm, p.element, "load")?;
                }
                Ok(())
            }
            None => fire_element_event(vm, p.element, "error"),
        };
    }
    match p.source {
        Some(src) => {
            mute_errors(s, p.element, &p.url);
            execute_script(vm, s, p.element, &src, &p.url, insertion_point)?;
            fire_element_event(vm, p.element, "load")
        }
        None => fire_element_event(vm, p.element, "error"),
    }
}

/// Notes whether the errors of the external classic script `el` at `url`
/// are muted.
/// <https://html.spec.whatwg.org/#muted-errors>
fn mute_errors(s: &Rc<Shared>, el: NodeId, url: &str) {
    let (cors, doc) = {
        let dom = s.env.dom.borrow();
        (
            crate::CorsSetting::from_attribute(dom.get_attribute(el, "crossorigin")),
            dom.node_document(el),
        )
    };
    let muted = cors == crate::CorsSetting::NoCors
        && url.starts_with("http")
        && rustomium_bindings::frames::origin_of_url(url, None)
            != rustomium_bindings::frames::document_origin(&s.env, doc);
    rustomium_bindings::rejections::set_muted(&s.env, url, muted);
}

/// Executes a classic script for `el`.
fn execute_script(
    vm: &mut Vm,
    s: &Rc<Shared>,
    el: NodeId,
    source: &str,
    url: &str,
    insertion_point: bool,
) -> JsResult<()> {
    {
        let mut st = s.state.borrow_mut();
        st.script_nesting += 1;
        st.current_script.push(el);
    }
    let held = if insertion_point {
        s.parser.borrow_mut().as_mut().map(|p| p.hold())
    } else {
        None
    };
    // Keep the element alive while its script runs.
    let w = rustomium_bindings::rt::wrap_node(vm, el);
    vm.root(&Value::Object(w));
    // The script runs in the realm of its document's window.
    let saved_realm = vm.realm;
    let doc = s.env.dom.borrow().node_document(el);
    if let Some(win) = rustomium_bindings::frames::window_for_document(&s.env, doc) {
        vm.realm = win.realm;
    }
    // A script the parser runs is a task of its own (one inside a task of
    // the event loop is part of it).
    let outermost = rustomium_bindings::timeline::begin_task(vm);
    let r = run_classic(vm, source, url);
    let r = rustomium_bindings::timeline::end_task(vm, outermost).and(r);
    vm.realm = saved_realm;
    // "Clean up after running script" performs the microtask checkpoint
    // inside "execute the script element", before `currentScript` is
    // restored: promise jobs queued by the script still see it (bundlers
    // such as Turbopack read `document.currentScript` from a microtask).
    // The parser still has its insertion point then: `document.write()` in
    // a promise job writes there.
    // https://html.spec.whatwg.org/#execute-the-script-element
    let nesting = s.state.borrow().script_nesting;
    let r = match r {
        Ok(()) if nesting == 1 => microtask_checkpoint(vm, s),
        other => other,
    };
    if let Some(h) = held
        && let Some(p) = s.parser.borrow_mut().as_mut()
    {
        p.release(h);
    }
    let mut st = s.state.borrow_mut();
    st.script_nesting -= 1;
    st.current_script.pop();
    r
}

/// Evaluates a classic script, reporting exceptions (halts propagate).
fn run_classic(vm: &mut Vm, source: &str, url: &str) -> JsResult<()> {
    let mut span = trace::span(Category::Js, "Evaluate script");
    span.arg_with("url", || trace::short(url, 2048));
    span.arg("bytes", source.len());
    vm.script_path = url.to_owned();
    let realm = vm.realm;
    let r = vm.eval_script_in(source, realm);
    // (It did not get to run.)
    vm.script_start = None;
    match r {
        Ok(_) => Ok(()),
        Err(ScriptError::Syntax(msg)) => {
            let e = vm.make_error(ErrorType::Syntax, &msg);
            events::report_exception(vm, Throw::Value(e))
        }
        Err(ScriptError::Throw(t)) => events::report_exception(vm, t),
    }
}

/// Runs a microtask checkpoint (promise jobs, `queueMicrotask`, mutation
/// observers).
pub(crate) fn microtask_checkpoint(vm: &mut Vm, _s: &Rc<Shared>) -> JsResult<()> {
    let _span = if trace::enabled() && vm.has_pending_jobs() {
        trace::span(Category::Js, "Microtasks")
    } else {
        trace::Span::none()
    };
    loop {
        match vm.run_jobs() {
            Ok(()) => {
                rustomium_bindings::rejections::notify(vm);
                return Ok(());
            }
            Err(Throw::Halt(h)) => return Err(Throw::Halt(h)),
            Err(t) => events::report_exception(vm, t)?,
        }
    }
}

/// Notes where in the document the text of the script `el`, which `parser`
/// just read, starts.
fn note_script_start(s: &Rc<Shared>, el: NodeId, parser: &Parser) {
    let start = parser.script_start();
    csp::set_script_start(&s.env, el, (start.line, start.column));
}

/// Runs the parser from an initial outcome until it needs input, is
/// blocked or finishes, executing parser-inserted scripts.
fn run_parser_from(vm: &mut Vm, s: &Rc<Shared>, mut outcome: RunOutcome) -> JsResult<()> {
    loop {
        match outcome {
            RunOutcome::Paused => {
                // (Scripts see no nonces.)
                csp::settle(&s.env);
                rustomium_bindings::frames::connect_frames_in(vm, s.document);
                rustomium_bindings::media::connect_media_in(vm, s.document);
                rustomium_bindings::dom::custom_elements::upgrade_parsed(vm, s.document);
                let script = s.parser.borrow_mut().as_mut().and_then(|p| {
                    let el = p.builder_mut().take_pending_script()?;
                    note_script_start(s, el, p);
                    Some(el)
                });
                if let Some(el) = script {
                    prepare_script(vm, s, el, true)?;
                }
                if s.state.borrow().blocking.is_some() {
                    return Ok(());
                }
            }
            RunOutcome::NeedInput => {
                rustomium_bindings::dom::custom_elements::upgrade_parsed(vm, s.document);
                return Ok(());
            }
            RunOutcome::Finished => {
                rustomium_bindings::dom::custom_elements::upgrade_parsed(vm, s.document);
                let nested = s.state.borrow().script_nesting > 0;
                if !nested {
                    return end_of_parsing(vm, s);
                }
                return Ok(());
            }
        }
        outcome = {
            let mut p = s.parser.borrow_mut();
            match p.as_mut() {
                Some(parser) => parser.resume(),
                None => return Ok(()),
            }
        };
    }
}

fn pump(vm: &mut Vm, s: &Rc<Shared>) -> JsResult<()> {
    if s.state.borrow().blocking.is_some() {
        return Ok(());
    }
    let outcome = {
        let mut p = s.parser.borrow_mut();
        match p.as_mut() {
            Some(parser) => parser.resume(),
            None => return Ok(()),
        }
    };
    run_parser_from(vm, s, outcome)
}

pub(crate) fn feed(vm: &mut Vm, s: &Rc<Shared>, chunk: &str) -> JsResult<()> {
    let blocked = s.state.borrow().blocking.is_some();
    let outcome = {
        let mut p = s.parser.borrow_mut();
        let Some(parser) = p.as_mut() else {
            return Ok(());
        };
        if blocked {
            // Buffer only; parsing resumes when the blocking script arrives.
            parser.push(chunk);
            return Ok(());
        }
        parser.feed(chunk)
    };
    run_parser_from(vm, s, outcome)
}

pub(crate) fn finish(vm: &mut Vm, s: &Rc<Shared>) -> JsResult<()> {
    s.state.borrow_mut().input_ended = true;
    if s.state.borrow().blocking.is_some() {
        return Ok(());
    }
    let outcome = {
        let mut p = s.parser.borrow_mut();
        match p.as_mut() {
            Some(parser) => parser.end(),
            None => return Ok(()),
        }
    };
    run_parser_from(vm, s, outcome)
}

/// "The end": deferred scripts, `DOMContentLoaded`, then `load`.
fn end_of_parsing(vm: &mut Vm, s: &Rc<Shared>) -> JsResult<()> {
    csp::settle(&s.env);
    rustomium_bindings::frames::connect_frames_in(vm, s.document);
    rustomium_bindings::media::connect_media_in(vm, s.document);
    {
        let mut st = s.state.borrow_mut();
        if !st.parsing_done {
            st.parsing_done = true;
            st.ready_state = "interactive";
            drop(st);
            if s.parser.borrow_mut().take().is_some() {
                s.env.state.borrow_mut().parsing -= 1;
            }
            fire_document_event(vm, s, "readystatechange", false)?;
        }
    }
    continue_the_end(vm, s)
}

fn fire_document_event(vm: &mut Vm, s: &Rc<Shared>, ty: &str, bubbles: bool) -> JsResult<()> {
    let w = rustomium_bindings::rt::wrap_node(vm, s.document);
    events::fire_event(vm, w, ty, bubbles, false)?;
    microtask_checkpoint(vm, s)
}

fn continue_the_end(vm: &mut Vm, s: &Rc<Shared>) -> JsResult<()> {
    // The event loop spins before each deferred script, and
    // `DOMContentLoaded` is a task: frames may come between them, and the
    // first ones should (<https://html.spec.whatwg.org/#the-end>). Not
    // around scripts that are quick: the page shows as they leave it, not
    // once before and once after what they change.
    if s.state.borrow().unpainted.is_some() && !s.deferred_scripts_quick() {
        s.state.borrow_mut().queue_the_end();
        return Ok(());
    }
    the_end(vm, s, false)
}

/// The rest of "the end": deferred scripts that are ready (with `split`,
/// only one while no content was painted), then `DOMContentLoaded`.
fn the_end(vm: &mut Vm, s: &Rc<Shared>, split: bool) -> JsResult<()> {
    loop {
        let next = {
            // (A module script waits for what it imports, too.)
            let waits = s
                .state
                .borrow()
                .deferred
                .front()
                .is_some_and(|p| !p.fetched() || (p.module && s.module_pending(&p.url)));
            let mut st = s.state.borrow_mut();
            match st.deferred.front() {
                Some(_) if !waits => st.deferred.pop_front(),
                Some(_) => return Ok(()), // wait for the fetch
                None => None,
            }
        };
        match next {
            Some(p) => run_pending(vm, s, p, false)?,
            None => break,
        }
        let mut st = s.state.borrow_mut();
        if split && st.unpainted.is_some() {
            st.queue_the_end();
            return Ok(());
        }
    }
    let fire_dcl = {
        let mut st = s.state.borrow_mut();
        let f = !st.dcl_fired;
        st.dcl_fired = true;
        f
    };
    if fire_dcl {
        fire_document_event(vm, s, "DOMContentLoaded", true)?;
        s.state.borrow_mut().tasks.push_back(Task::Load);
    }
    Ok(())
}

/// A frame document arrived (or failed). Returns whether the answer is a
/// download that may start.
pub(crate) fn frame_complete(
    vm: &mut Vm,
    s: &Rc<Shared>,
    id: FetchId,
    result: Option<crate::FrameDocument>,
) -> JsResult<bool> {
    let frame = {
        let mut st = s.state.borrow_mut();
        let i = st.frame_fetches.iter().position(|(f, _, _)| *f == id);
        i.map(|i| st.frame_fetches.remove(i))
    };
    let (begun, timing) = {
        let mut st = s.state.borrow_mut();
        (st.frame_begun.remove(&id), st.frame_timings.remove(&id))
    };
    let Some((_, frame, url)) = frame else {
        return Ok(false);
    };
    let begun = begun.unwrap_or_default();
    let own = begun.resource;
    let answered = result.is_some();
    let mut frame_doc = result.unwrap_or_else(|| crate::FrameDocument::error(url, ""));
    let mut timing = frame_doc.timing.take().or(timing);
    if !answered && timing.is_none() {
        timing = Some(Box::new(loadtiming::failed(&frame_doc.url, begun.at)));
    }
    let outcome = frame_outcome(s, frame, &frame_doc, own);
    let doc = (outcome == FrameOutcome::Shown).then(|| parse_frame_document(s, &frame_doc));
    s.frame_timed(frame, doc, timing, &begun);
    if let Some(doc) = doc {
        rustomium_bindings::frames::navigate_frame(vm, frame, doc, &frame_doc.url);
        return Ok(false);
    }
    let url = &frame_doc.url;
    match outcome {
        FrameOutcome::Refused => {
            rustomium_bindings::frames::fail_frame(vm, frame, url, None, own);
        }
        FrameOutcome::Failed => {
            let page = Some(&*frame_doc.source).filter(|p| !p.is_empty());
            rustomium_bindings::frames::fail_frame(vm, frame, url, page, own);
        }
        FrameOutcome::Stays => {
            if !(own && rustomium_bindings::frames::object_load_failed(vm, frame)) {
                s.state.borrow_mut().tasks.push_back(Task::FrameLoad(frame));
            }
        }
        FrameOutcome::Nothing if own => {
            rustomium_bindings::frames::object_load_failed(vm, frame);
        }
        FrameOutcome::Download => {
            return Ok(rustomium_bindings::frames::download_allowed(vm, frame));
        }
        FrameOutcome::Nothing | FrameOutcome::Shown => {}
    }
    Ok(false)
}

/// See [`crate::Page::frame_redirected`].
pub(crate) fn frame_redirected(
    vm: &mut Vm,
    s: &Rc<Shared>,
    id: FetchId,
    url: &str,
    keeps_body: bool,
) -> JsResult<()> {
    let asked = {
        let mut st = s.state.borrow_mut();
        let i = st.frame_fetches.iter().position(|(f, _, _)| *f == id);
        i.map(|i| (st.frame_fetches.remove(i).1, st.frame_begun.remove(&id)))
    };
    let Some((frame, begun)) = asked else {
        return Ok(());
    };
    let submission = begun
        .and_then(|b| b.submission)
        .and_then(|s| s.redirected(keeps_body));
    let Some(submission) = submission else {
        rustomium_bindings::frames::fail_frame(vm, frame, url, None, false);
        return Ok(());
    };
    let params = rustomium_bindings::navigation::NavParams {
        source: "form",
        continued: true,
        form: Some(Rc::new(submission)),
        ..Default::default()
    };
    rustomium_bindings::frames::navigate_frame_with(vm, frame, url, &params);
    Ok(())
}

pub(crate) fn fetch_complete(
    vm: &mut Vm,
    s: &Rc<Shared>,
    id: FetchId,
    body: Option<String>,
) -> JsResult<()> {
    s.state.borrow_mut().script_owners.remove(&id);
    // A frame document.
    let frame = {
        let mut st = s.state.borrow_mut();
        let i = st.frame_fetches.iter().position(|(f, _, _)| *f == id);
        i.map(|i| st.frame_fetches.remove(i))
    };
    if let Some((_, frame, url)) = frame {
        let begun = s.state.borrow_mut().frame_begun.remove(&id);
        match body {
            Some(src) => {
                let doc = parse_frame_document(s, &crate::FrameDocument::new(url.clone(), src));
                rustomium_bindings::frames::navigate_frame(vm, frame, doc, &url);
            }
            None => {
                let own = begun.is_some_and(|b| b.resource);
                rustomium_bindings::frames::fail_frame(vm, frame, &url, None, own);
            }
        }
        return Ok(());
    }
    // A module prefetch.
    let prefetch = {
        let mut st = s.state.borrow_mut();
        let i = st.module_fetches.iter().position(|(f, _)| *f == id);
        i.map(|i| st.module_fetches.remove(i).1)
    };
    if let Some(url) = prefetch {
        s.modules.borrow_mut().insert(url.clone(), body.clone());
        if let Some(src) = &body
            && !url.ends_with(JSON_ENTRY)
            && !url.ends_with(TEXT_ENTRY)
        {
            s.prefetch_imports(&url, src);
        }
        promote_ready_modules(s);
        s.promote_ready_imports();
        if s.state.borrow().parsing_done {
            continue_the_end(vm, s)?;
        }
        return Ok(());
    }
    let mut module_source: Option<(String, String)> = None;
    let fill = |p: &mut PendingScript| {
        if p.fetch == Some(id) {
            p.failed = body.is_none();
            p.source.clone_from(&body);
            true
        } else {
            false
        }
    };
    let blocking_ready = {
        let mut st = s.state.borrow_mut();
        let b = st.blocking.as_mut().is_some_and(fill);
        for p in st.deferred.iter_mut() {
            fill(p);
        }
        if let Some(i) = st.waiting_async.iter_mut().position(fill) {
            if st.waiting_async[i].module {
                if let Some(src) = &st.waiting_async[i].source {
                    module_source = Some((st.waiting_async[i].url.clone(), src.clone()));
                }
            } else {
                let p = st.waiting_async.remove(i);
                st.tasks.push_back(Task::Script(p));
            }
        }
        if let Some(p) = st.deferred.iter().find(|p| p.module && p.fetch == Some(id))
            && let Some(src) = &p.source
        {
            module_source = Some((p.url.clone(), src.clone()));
        }
        b
    };
    if let Some((url, src)) = module_source {
        s.prefetch_imports(&url, &src);
        promote_ready_modules(s);
    }
    if blocking_ready {
        let p = s.state.borrow_mut().blocking.take();
        if let Some(p) = p {
            run_pending(vm, s, p, true)?;
        }
        pump(vm, s)?;
        let (ended, done) = {
            let st = s.state.borrow();
            (st.input_ended, st.parsing_done)
        };
        if ended && !done && s.state.borrow().blocking.is_none() {
            finish(vm, s)?;
        }
    } else if s.state.borrow().parsing_done {
        continue_the_end(vm, s)?;
    }
    Ok(())
}

/// Runs one task: a queued task, else the earliest due timer. Returns
/// whether anything ran.
pub(crate) fn run_one_task(vm: &mut Vm, s: &Rc<Shared>) -> JsResult<bool> {
    // Results and events from the storage service become tasks.
    rustomium_bindings::storage::pump(vm);
    // Messages from workers and other agents become tasks.
    rustomium_bindings::workers::pump(vm);
    // Violations of a policy were queued before what follows from them: a
    // refused frame's `load`, whose handler may navigate it again and again.
    if rustomium_bindings::reporting::has_reports(&s.env)
        && rustomium_bindings::reporting::deliver(vm)?
    {
        microtask_checkpoint(vm, s)?;
        return Ok(true);
    }
    let task = {
        let mut st = s.state.borrow_mut();
        // `load` waits for async scripts, the embedder's subresources and
        // frames; other tasks and timers keep running meanwhile.
        let pos = st.tasks.iter().position(|t| s.runnable(&st, t));
        pos.and_then(|i| st.tasks.remove(i))
    };
    if let Some(task) = task {
        let mut span = trace::span(
            Category::Js,
            match &task {
                Task::Script(_) => "Task: script",
                Task::FrameLoad(_) => "Task: frame load event",
                Task::FrameDocLoad(..) | Task::FrameWritten(..) => {
                    "Task: frame document load event"
                }
                Task::FrameCommit(..) => "Task: frame document",
                Task::Net(..) => "Task: network response",
                Task::Load => "Task: load event",
                Task::TheEnd => "Task: end of parsing",
                Task::Import(_) => "Task: import()",
            },
        );
        if let Task::Script(p) = &task {
            span.arg_with("url", || p.url.clone());
        }
        match task {
            Task::Script(p) => run_pending(vm, s, p, false)?,
            Task::FrameLoad(frame) => {
                rustomium_bindings::frames::frame_load_fired(&s.env, frame);
                if s.env.dom.borrow().contains(frame) {
                    let w = rustomium_bindings::rt::wrap_node(vm, frame);
                    events::fire_event(vm, w, "load", false, false)?;
                }
            }
            Task::Net(id, result) => {
                rustomium_bindings::view::deliver_net_response(vm, id, result)?;
            }
            Task::FrameDocLoad(frame, doc, _) => frame_document_load(vm, s, frame, doc)?,
            Task::FrameWritten(frame, doc) => {
                let w = rustomium_bindings::frames::window_for_frame(&s.env, frame);
                if let Some(w) = w.filter(|w| w.document.get() == Some(doc)) {
                    fire_frame_load(vm, s, &w)?;
                }
            }
            Task::FrameCommit(id, doc) => {
                frame_complete(vm, s, id, Some(*doc))?;
            }
            Task::TheEnd => the_end(vm, s, true)?,
            Task::Import(id) => vm.continue_import(id),
            Task::Load => {
                s.state.borrow_mut().ready_state = "complete";
                fire_document_event(vm, s, "readystatechange", false)?;
                if let Some(g) = s.env.global.get() {
                    events::fire_event(vm, g, "load", false, false)?;
                    microtask_checkpoint(vm, s)?;
                    events::fire_pageshow(vm, g)?;
                }
            }
        }
        microtask_checkpoint(vm, s)?;
        return Ok(true);
    }
    if rustomium_bindings::view::deliver_net_failures(vm)? {
        microtask_checkpoint(vm, s)?;
        return Ok(true);
    }
    // The cleanup of a FinalizationRegistry whose targets a collection
    // freed: a task of the JavaScript engine task source
    // (HostEnqueueFinalizationRegistryCleanupJob), one registry at a time.
    if vm.pending_finalization_cleanups() > 0 {
        let _span = trace::span(Category::Js, "Task: FinalizationRegistry cleanup");
        match vm.run_finalization_cleanup() {
            Ok(_) => {}
            Err(Throw::Halt(h)) => return Err(Throw::Halt(h)),
            Err(t) => events::report_exception(vm, t)?,
        }
        microtask_checkpoint(vm, s)?;
        return Ok(true);
    }
    // Timers.
    let timer = {
        let mut st = s.env.state.borrow_mut();
        let now = st.now;
        // Hidden pages align their timers (see `LoopState::timer_alignment`).
        let align = st.timer_alignment;
        let best = st
            .timers
            .iter()
            .enumerate()
            .filter(|(_, t)| t.run_at(align) <= now)
            .min_by(|a, b| {
                a.1.priority
                    .cmp(&b.1.priority)
                    .then(a.1.due.total_cmp(&b.1.due))
                    .then(a.1.seq.cmp(&b.1.seq))
            })
            .map(|(i, _)| i);
        match best {
            Some(i) => {
                let t = st.timers[i].clone();
                if let Some(interval) = t.repeat {
                    st.timer_seq += 1;
                    let seq = st.timer_seq;
                    // Every run of an interval is one level deeper, so a
                    // short one gets the minimum delay of nested timers.
                    let nesting = t.nesting.saturating_add(1);
                    let interval = rustomium_bindings::state::nested_delay(interval, nesting);
                    let next = &mut st.timers[i];
                    next.nesting = nesting;
                    next.due = now + interval.max(1.0);
                    next.seq = seq;
                } else {
                    st.timers.remove(i);
                }
                st.timer_nesting = t.nesting;
                Some(t)
            }
            None => None,
        }
    };
    let Some(t) = timer else {
        return Ok(false);
    };
    let mut span = trace::span(Category::Js, "Task: timer");
    if span.is_recording() {
        if let Some((name, url)) = vm.function_origin(&t.callback) {
            span.arg("function", name).arg("url", url.to_string());
        }
        span.arg("repeat", t.repeat.is_some());
    }
    vm.root(&t.callback);
    for a in &t.args {
        vm.root(a);
    }
    let r = match &t.callback {
        Value::String(src) => {
            // (In the window it was set on.)
            let window = t.realm.and_then(|r| {
                let windows = s.env.windows.borrow();
                windows.iter().find(|w| w.realm == r).cloned()
            });
            let url = window
                .as_ref()
                .filter(|w| w.frame.is_some())
                .and_then(|w| w.document.get())
                .map_or_else(|| s.url.clone(), |d| integrity::url_of(&s.env, Some(d)));
            let realm = window.map_or(vm.realm, |w| w.realm);
            let saved = std::mem::replace(&mut vm.realm, realm);
            let r = run_classic(vm, &src.to_rust_string(), &url);
            vm.realm = saved;
            r
        }
        f => match vm.call(f, Value::Undefined, &t.args) {
            Ok(_) => Ok(()),
            Err(e) => events::report_exception(vm, e),
        },
    };
    s.env.state.borrow_mut().timer_nesting = 0;
    r?;
    microtask_checkpoint(vm, s)?;
    Ok(true)
}

pub(crate) fn run_animation_frame(vm: &mut Vm, s: &Rc<Shared>, now: f64) -> JsResult<()> {
    let callbacks = std::mem::take(&mut s.env.state.borrow_mut().animation_frame_callbacks);
    let mut span = trace::span(Category::Js, "Animation frame callbacks");
    span.arg("callbacks", callbacks.len());
    for (_, cb) in &callbacks {
        vm.root(cb);
    }
    for (_, cb) in callbacks {
        // The frame's start time, the same for every callback, relative to
        // the time origin of the callback's document (a nested document's
        // `performance.now()` counts from its creation; `now` is on the
        // top-level document's clock).
        let origin = match &cb {
            Value::Object(f) => vm
                .get_function_realm(*f)
                .ok()
                .and_then(|realm| s.env.state.borrow().time_origins.get(&realm).copied())
                .unwrap_or(0.0),
            _ => 0.0,
        };
        if let Err(e) = vm.call(&cb, Value::Undefined, &[Value::Number(now - origin)]) {
            events::report_exception(vm, e)?;
        }
    }
    microtask_checkpoint(vm, s)
}

pub(crate) fn eval_global(
    vm: &mut Vm,
    s: &Rc<Shared>,
    source: &str,
    name: &str,
) -> JsResult<Result<(), String>> {
    vm.script_path = name.to_owned();
    let realm = vm.realm;
    let r = match vm.eval_script_in(source, realm) {
        Ok(_) => Ok(()),
        Err(ScriptError::Syntax(m)) => Err(format!("SyntaxError: {m}")),
        Err(ScriptError::Throw(Throw::Halt(h))) => return Err(Throw::Halt(h)),
        Err(ScriptError::Throw(Throw::Value(v))) => Err(events::describe(vm, &v)),
    };
    microtask_checkpoint(vm, s)?;
    Ok(r)
}

/// Loads an XML document (XHTML, SVG, …): parses it completely, then runs
/// its scripts in tree order and finishes loading.
pub(crate) fn load_xml(
    vm: &mut Vm,
    s: &Rc<Shared>,
    source: &str,
    content_type: &str,
) -> JsResult<()> {
    let doc = s.document;
    {
        let mut dom = s.env.dom.borrow_mut();
        let (tmp, _) = rustomium_dom::parse_xml_document(&mut dom, source, content_type);
        let children: Vec<NodeId> = dom.children(tmp).collect();
        for c in children {
            dom.remove(c);
            dom.adopt(c, doc);
            let _ = dom.append_child(doc, c);
        }
        if let Some(d) = dom.document_data_mut(doc) {
            d.xml = true;
            d.content_type = Some(content_type.into());
            d.xml_document_interface = true;
        }
    }
    if s.parser.borrow_mut().take().is_some() {
        s.env.state.borrow_mut().parsing -= 1;
    }
    let scripts: Vec<NodeId> = {
        let dom = s.env.dom.borrow();
        dom.descendants(doc)
            .filter(|&n| is_script(&dom, n))
            .collect()
    };
    for el in scripts {
        prepare_script_xml(vm, s, el)?;
    }
    s.state.borrow_mut().input_ended = true;
    end_of_parsing(vm, s)
}

fn prepare_script_xml(vm: &mut Vm, s: &Rc<Shared>, el: NodeId) -> JsResult<()> {
    let (src, text, cors, integrity) = {
        let dom = s.env.dom.borrow();
        if !dom.contains(el) || !dom.is_connected(el) {
            return Ok(());
        }
        let src = script_src(&dom, el);
        let integrity = integrity_attribute(&dom, el).unwrap_or_default();
        let cors = crate::CorsSetting::from_attribute(dom.get_attribute(el, "crossorigin"));
        (src, script_text(&dom, el), cors, integrity)
    };
    if !s.env.state.borrow_mut().started_scripts.insert(el) {
        return Ok(());
    }
    match src {
        Some(src) => {
            let mut url = s.resolve(src.trim());
            let (source, failed, fetch) =
                s.start_element_fetch(el, &mut url, cors, &integrity, true);
            run_pending(
                vm,
                s,
                PendingScript {
                    element: el,
                    url,
                    source,
                    failed: failed || fetch.is_some(),
                    fetch,
                    module: false,
                    inline: false,
                },
                false,
            )
        }
        None if s.inline_blocked(el, &text, true) => Ok(()),
        None => execute_script(vm, s, el, &text, &s.url.clone(), false),
    }
}
