//! Per-runtime binding state ([`Env`]), shared by every native function
//! through [`oxide_js::vm::Vm::embedder`].

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use oxide_js::vm::{JsResult, Value, Vm};
use rustomium_dom::{Dom, NodeId};

/// Hooks implemented by the script runtime (`rustomium-script`): the parts
/// of DOM APIs that need the HTML parser or the event loop.
pub trait ScriptHooks: std::fmt::Debug {
    /// `document.write(text)` / `writeln` on `document`.
    fn document_write(&self, vm: &mut Vm, document: NodeId, text: &str) -> JsResult<()>;
    /// `document.open()`.
    fn document_open(&self, _vm: &mut Vm, _document: NodeId) -> JsResult<()> {
        Ok(())
    }
    /// `document.close()`.
    fn document_close(&self, _vm: &mut Vm, _document: NodeId) -> JsResult<()> {
        Ok(())
    }
    /// A `script` element became connected (for dynamically inserted
    /// scripts).
    fn script_connected(&self, _vm: &mut Vm, _script: NodeId) -> JsResult<()> {
        Ok(())
    }
    /// The document's `readyState`.
    fn ready_state(&self, _document: NodeId) -> &'static str {
        "complete"
    }
    /// The classic script element of `document` that is executing, if any
    /// (`document.currentScript`: each document has its own, so a frame's
    /// script sees itself while its parent's script is executing too).
    fn current_script(&self, _document: NodeId) -> Option<NodeId> {
        None
    }
    /// Starts loading the document of an `iframe` (or `frame`) at `url`
    /// (absolute). The result is a document right away, a load that
    /// completes later with [`crate::frames::navigate_frame`], or that
    /// there is none.
    fn load_frame(&self, _vm: &mut Vm, _frame: NodeId, _url: &str) -> FrameLoad {
        FrameLoad::Failed
    }
    /// The markup of the page a frame shows instead of the document at
    /// `url`, which a policy keeps from it (`None`: an empty one).
    fn error_page(&self, _url: &str) -> Option<String> {
        None
    }
    /// A frame's new document is in place: run its scripts (in the frame's
    /// realm, when `scripting`), fire `DOMContentLoaded` and the window's
    /// `load`, then queue the frame element's `load` event.
    fn frame_document_ready(&self, _vm: &mut Vm, _frame: NodeId, _scripting: bool) {}
    /// Queue the frame element's `load` event as a task.
    fn frame_loaded(&self, _vm: &mut Vm, _frame: NodeId) {}
    /// The document the frame was waiting for ([`FrameLoad::Pending`]) is
    /// not wanted any more: the frame goes elsewhere, or was stopped.
    fn frame_load_dropped(&self, _frame: NodeId) {}
    /// Runs `callback(args)` as a task (`postMessage`).
    fn queue_task(&self, _vm: &mut Vm, _callback: Value, _args: Vec<Value>) {}
    /// Reports the nodes the script runtime keeps between tasks (pending
    /// script elements, frames being loaded) so the garbage collector keeps
    /// them (and their wrappers) alive.
    fn trace_nodes(&self, _report: &mut dyn FnMut(NodeId)) {}
    /// Whether that state is being modified, so it cannot be traced now
    /// (the collection is then skipped).
    fn gc_blocked(&self) -> bool {
        false
    }
}

/// The result of [`ScriptHooks::load_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameLoad {
    /// The document was loaded synchronously.
    Document(NodeId),
    /// The load continues asynchronously.
    Pending,
    /// The answer is no document (`204`, a download): the one that is there
    /// stays, and nobody hears of it.
    Nothing,
    /// The load failed.
    Failed,
    /// The document may not be shown there (`frame-ancestors`).
    Refused,
}

/// `sandbox` attribute flags of a nested browsing context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Sandbox {
    /// The `sandbox` attribute is present.
    pub active: bool,
    /// `allow-scripts`.
    pub scripts: bool,
    /// `allow-same-origin` (otherwise the document gets an opaque origin).
    pub same_origin: bool,
    /// `allow-forms`.
    pub forms: bool,
    /// `allow-popups`.
    pub popups: bool,
    /// `allow-top-navigation`.
    pub top_navigation: bool,
    /// `allow-top-navigation-by-user-activation`.
    pub top_navigation_by_user: bool,
    /// `allow-downloads`.
    pub downloads: bool,
}

impl Sandbox {
    /// Parses a `sandbox` attribute value (`None`: no attribute).
    pub fn parse(value: Option<&str>) -> Sandbox {
        let Some(v) = value else {
            return Sandbox::default();
        };
        let has = |t: &str| {
            v.split_ascii_whitespace()
                .any(|x| x.eq_ignore_ascii_case(t))
        };
        Sandbox {
            active: true,
            scripts: has("allow-scripts"),
            same_origin: has("allow-same-origin"),
            forms: has("allow-forms"),
            popups: has("allow-popups"),
            top_navigation: has("allow-top-navigation"),
            top_navigation_by_user: has("allow-top-navigation-by-user-activation"),
            downloads: has("allow-downloads"),
        }
    }

    /// What both allow.
    pub fn and(self, other: Sandbox) -> Sandbox {
        if !self.active {
            return other;
        }
        if !other.active {
            return self;
        }
        Sandbox {
            active: true,
            scripts: self.scripts && other.scripts,
            same_origin: self.same_origin && other.same_origin,
            forms: self.forms && other.forms,
            popups: self.popups && other.popups,
            top_navigation: self.top_navigation && other.top_navigation,
            top_navigation_by_user: self.top_navigation_by_user && other.top_navigation_by_user,
            downloads: self.downloads && other.downloads,
        }
    }

    /// Whether forms may be submitted.
    pub fn allows_forms(self) -> bool {
        !self.active || self.forms
    }

    /// Whether scripts may run.
    pub fn allows_scripts(self) -> bool {
        !self.active || self.scripts
    }

    /// Whether downloads may start.
    pub fn allows_downloads(self) -> bool {
        !self.active || self.downloads
    }
}

/// Whether an out-of-process frame is on its way to a document.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RemoteLoad {
    /// It is: the documents around it wait with their `load`.
    pub busy: bool,
    /// How many navigations the browser was asked for from here since the
    /// frame has a process (it says how many of them it knows when it says
    /// that the frame is done).
    pub asked: u64,
}

/// A window: a realm with its global object and document.
#[derive(Debug, Clone)]
pub struct WindowInfo {
    /// The window's realm.
    pub realm: oxide_js::vm::RealmId,
    /// The global (`Window`) object.
    pub global: oxide_js::vm::ObjRef,
    /// The window's document.
    pub document: Cell<Option<NodeId>>,
    /// The `iframe` element of a nested browsing context.
    pub frame: Option<NodeId>,
    /// The parent window's global object.
    pub parent: Option<oxide_js::vm::ObjRef>,
    /// The origin of the window's document (ASCII serialization; opaque
    /// origins are `null#<n>`, unique per window).
    pub origin: RefCell<String>,
    /// `sandbox` flags in effect for the current document.
    pub sandbox: Cell<Sandbox>,
    /// The document replaced the initial `about:blank` and its frame's
    /// `load` event has not fired yet: a navigation started now replaces
    /// it in the same Window (in browsers it would not have been installed
    /// yet; hosts may deliver a frame's first document synchronously).
    pub provisional: Cell<bool>,
    /// The window's id across renderer processes (0: not allocated yet;
    /// see [`crate::oopif`]).
    pub id: Cell<u64>,
    /// The window id of an out-of-process frame (0: the frame's document
    /// is in this renderer): its document runs in another process.
    pub remote: Cell<u64>,
    /// The URL an out-of-process frame was last sent to from here (its own
    /// navigations are not known).
    pub remote_url: RefCell<String>,
    /// What an out-of-process frame loads (`remote` is not 0).
    pub remote_load: Cell<RemoteLoad>,
    /// The task that runs the `javascript:` URL the frame was last sent to.
    pub script_url: Cell<Option<oxide_js::vm::ObjRef>>,
    /// It shows the error document of a refused navigation: any other
    /// navigation loads something, also to another place of the same URL.
    pub refused: Cell<bool>,
    /// An `<object>` whose data could not be shown as a document: it shows
    /// its fallback content, and its document is neither exposed nor
    /// rendered.
    pub fallback: Cell<bool>,
    /// The domain of the document's origin set by `document.domain` (with
    /// the document it applies to; another document of the window has
    /// a fresh origin, without a domain).
    ///
    /// <https://html.spec.whatwg.org/multipage/browsers.html#concept-origin-domain>
    pub domain: RefCell<Option<(NodeId, String)>>,
}

/// A console message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleMessage {
    /// `log`, `info`, `warn`, `error`, `debug`, …
    pub level: &'static str,
    /// The formatted text.
    pub text: String,
    /// Where the script that logged it was (URL, 1-based line and
    /// column), if a script was running.
    pub source: Option<(String, u32, u32)>,
}

/// A pending timer (`setTimeout` / `setInterval`).
#[derive(Debug, Clone)]
pub struct Timer {
    /// The handle returned to scripts.
    pub id: u32,
    /// When it is due (host clock, ms).
    pub due: f64,
    /// Insertion sequence (orders timers due at the same time).
    pub seq: u64,
    /// The callback (a function, or a string to evaluate).
    pub callback: Value,
    /// Extra arguments.
    pub args: Vec<Value>,
    /// Repeat interval for `setInterval`.
    pub repeat: Option<f64>,
    /// Nesting level (for clamping).
    pub nesting: u32,
    /// A `setTimeout` / `setInterval` timer (throttled in hidden pages,
    /// see [`LoopState::timer_alignment`]); `false` for tasks queued as
    /// timers (`postMessage`, storage results).
    pub throttle: bool,
    /// The realm of the window the task belongs to: discarding the window
    /// (its frame was removed or navigated) drops it. `None` for tasks of
    /// the page as a whole.
    pub realm: Option<oxide_js::vm::RealmId>,
    /// Its priority in the event loop (0 highest; see
    /// [`crate::scheduler`]): among the tasks due, those of the highest
    /// priority run first. [`crate::scheduler::PRIORITY_NORMAL`] for all
    /// but `scheduler.postTask()` tasks and `scheduler.yield()`
    /// continuations.
    pub priority: u8,
}

/// The delay (ms) of a timer at a nesting level: timers nested deeper than
/// five levels, which includes the later runs of an interval, wait at least
/// 4 ms (HTML, timer initialization steps).
pub fn nested_delay(delay: f64, nesting: u32) -> f64 {
    if nesting > 5 { delay.max(4.0) } else { delay }
}

impl Timer {
    /// When the timer may run: its due time, or with `alignment` (ms,
    /// hidden pages) for a throttled timer, the next multiple of it.
    pub fn run_at(&self, alignment: f64) -> f64 {
        if self.throttle && alignment > 0.0 && self.due.is_finite() {
            (self.due / alignment).ceil() * alignment
        } else {
            self.due
        }
    }
}

/// State of the event loop that native functions touch.
#[derive(Debug, Default)]
pub struct LoopState {
    /// Out-of-process iframes (see [`crate::oopif`]).
    pub oopif: crate::oopif::Oopif,
    /// The target name of this renderer's top-level navigable (or of the
    /// out-of-process frame it shows) once set by `window.name` (or kept
    /// from the previous document, see [`crate::frames::set_top_name`]).
    pub top_name: Option<String>,
    /// Target names set by `window.name` in in-process nested navigables,
    /// by container element: the container's `name` attribute when it was
    /// set, and the name. A later change of the attribute takes over.
    pub frame_names: std::collections::HashMap<NodeId, (Option<String>, String)>,
    /// Resource Timing entries on their way to the script side (see
    /// [`crate::loadtiming`]).
    pub load_entries: Vec<crate::loadtiming::Entry>,
    /// The windows with a style sheet whose response their scripts may not
    /// read: what it loads is a secret.
    pub opaque_sheets: std::collections::HashSet<oxide_js::vm::RealmId>,
    /// The `<link>` and `<style>` elements that scripts inserted: they do
    /// not block rendering unless they ask to.
    pub scripted_sheets: std::collections::HashSet<NodeId>,
    /// The classic scripts of other origins loaded without CORS (see
    /// [`crate::rejections::set_muted`]).
    pub muted_scripts: std::collections::HashSet<String>,
    /// A frame is being navigated by the attributes of its element: the
    /// document around it gets a Resource Timing entry.
    pub frame_attributes: bool,
    /// What the navigation of a frame that is starting is.
    pub frame_navigation: crate::loadtiming::NavigationType,
    /// What its request says, if it is a form submission.
    pub frame_submission: Option<std::rc::Rc<crate::submission::Submission>>,
    /// Form submissions whose task did not run yet.
    pub planned: Vec<crate::submission::Planned>,
    /// The number of the last one.
    pub next_planned: u64,
    /// The next `fetch()` is `sendBeacon`'s.
    pub beacon_next: bool,
    /// The navigations that made documents whose window does not show them
    /// yet.
    pub navigations: std::collections::HashMap<NodeId, Box<crate::loadtiming::Navigation>>,
    /// Requests of `XMLHttpRequest` objects under way: the URL, when each
    /// started, and the realm that asked.
    pub net_starts: std::collections::HashMap<u64, crate::loadtiming::Started>,
    /// Current host time in ms (set by the event loop).
    pub now: f64,
    /// The last value of the high-resolution clock (`performance.now()`,
    /// event time stamps), which never goes back.
    pub now_offset: f64,
    /// When `now` was last set: the high-resolution clock advances in real
    /// time from there (scripts measure their own work, also on a
    /// virtual clock).
    pub now_set_at: Option<std::time::Instant>,
    /// Timers count from when they are set, in real time, and not from the
    /// start of the task that sets them (`now`): browsers. Off, timers
    /// only depend on the times the host sets (tests).
    pub real_time_timers: bool,
    /// Unix time in ms (fractional) of the high-resolution clock's zero,
    /// fixed at its first reading (`performance.timeOrigin` is this plus
    /// the realm's time origin; see `events::time_origin`).
    pub clock_unix_zero: Option<f64>,
    /// The time origin of each realm on the high-resolution clock
    /// (`performance.now()` counts from the start of the navigation that
    /// made the window: before 0 for the top-level one, see
    /// [`crate::loadtiming::navigated`]).
    pub time_origins: std::collections::HashMap<oxide_js::vm::RealmId, f64>,
    /// Pending timers.
    pub timers: Vec<Timer>,
    /// Next timer id.
    pub next_timer_id: u32,
    /// Timer sequence counter.
    pub timer_seq: u64,
    /// Nesting level of the currently running timer.
    pub timer_nesting: u32,
    /// Wake-up alignment of `setTimeout` / `setInterval` timers in ms (0:
    /// none). The embedder sets it while the page is hidden: like other
    /// browsers, timers of a hidden page then run at most once per
    /// alignment period, all together (HTML allows "an implementation-
    /// defined length of time" before a timer task runs).
    pub timer_alignment: f64,
    /// The page's visibility (`document.visibilityState` is `hidden`):
    /// the system visibility state of its top-level traversable, for the
    /// top-level document and its nested (same-process) documents.
    pub hidden: bool,
    /// `requestAnimationFrame` callbacks.
    pub animation_frame_callbacks: Vec<(u32, Value)>,
    /// Next animation frame handle.
    pub next_frame_id: u32,
    /// Console output.
    pub console: Vec<ConsoleMessage>,
    /// Echo console output to stderr.
    pub console_to_stderr: bool,
    /// The DevTools protocol state of the page (object handles, events;
    /// see [`crate::inspector`]).
    pub inspector: crate::inspector::Inspector,
    /// Mutation observers with pending records (scheduled for the next
    /// microtask checkpoint).
    pub pending_mutation_observers: Vec<Value>,
    /// A mutation observer microtask is queued.
    pub mutation_microtask_queued: bool,
    /// All live mutation observers (`MutationObserver` objects) with the
    /// targets of their registrations. The list holds them weakly: an
    /// observer stays alive while it is reachable from JS, has pending
    /// records, or observes a live node (see `rt::gc`).
    pub mutation_observers: Vec<(Value, Vec<NodeId>)>,
    /// Live intersection and resize observers (see [`crate::observers`]),
    /// in creation order, with their realm and observation targets. Held
    /// weakly like [`LoopState::mutation_observers`]: an observer lives
    /// while it is reachable from JS or observes a live node.
    pub layout_observers: Vec<crate::observers::LayoutObserver>,
    /// The next rendering opportunity must run the observation steps
    /// (`observe()` was called, the page scrolled).
    pub observations_due: bool,
    /// The DOM version the observation steps last ran for.
    pub observed_version: u64,
    /// The performance timeline (see [`crate::timeline`]).
    pub timeline: crate::timeline::TimelineState,
    /// The DOM version the timeline last saw at a rendering opportunity.
    pub timeline_version: u64,
    /// The last resize steps skipped observations (the loop error): they
    /// are delivered at the next rendering opportunity.
    pub resize_skipped: bool,
    /// Number of active HTML parsers (nodes are not reclaimed meanwhile).
    pub parsing: u32,
    /// Nodes kept alive by the embedder.
    pub pinned: Vec<NodeId>,
    /// Nodes whose wrappers got an event listener or handler since the
    /// last collection. They are roots of the next minor collection: the
    /// events of an element that nothing refers to are often fired by the
    /// host later, from a bare node id (the `load` of `new Image()`, the
    /// `change` of a file input made for one `click()`), and the wrapper
    /// with its listeners must still be there. A wrapper that survives is
    /// old, and from then on only a full collection decides, as it always
    /// did for wrappers.
    pub listening: Vec<NodeId>,
    /// Nodes that got a `wheel` / `mousewheel` listener that may cancel
    /// the event (not passive, or an event handler) — some may have lost
    /// it since (see `dom::events::blocking_wheel_targets`) — and whether a
    /// window did: the browser's compositor leaves the scrollers around or
    /// inside them to the main thread.
    pub wheel_blockers: Vec<NodeId>,
    /// A window got such a listener.
    pub wheel_blocking_window: bool,
    /// Exceptions reported while no `error` listener handled them.
    pub reported_errors: Vec<String>,
    /// Script elements whose "already started" flag is set.
    pub started_scripts: HashSet<NodeId>,
    /// `moveBefore()` is moving a node (its insertion runs no scripts).
    pub moving_nodes: bool,
    /// The "script text" of script elements that got one from a trusted
    /// source, where a policy asks (see [`crate::trusted_types`]).
    pub(crate) trusted_scripts: std::collections::HashMap<NodeId, String>,
    /// Script elements whose content a script changed, where a policy asks.
    pub(crate) changed_scripts: HashSet<NodeId>,
    /// An argument that came as a trusted value (its type and text), for
    /// the sink it goes to.
    pub(crate) trusted_argument: Option<(&'static str, String)>,
    /// Forms whose "firing submission events" flag is set (the `invalid`
    /// and `submit` events of a submission are being fired; a re-entrant
    /// submission of the same form does nothing).
    pub firing_submission_events: HashSet<NodeId>,
    /// Last network request id (`fetch()` / XHR).
    pub next_net_id: u64,
    /// Callbacks of pending network requests.
    pub net_callbacks: Vec<(u64, Value)>,
    /// Requests that failed before reaching the embedder (delivered as a
    /// task).
    pub net_failures: Vec<(u64, String)>,
    /// Integrity policies (see `integrity.rs`).
    pub integrity: crate::integrity::PolicyState,
    /// Content Security Policies (see `csp.rs`).
    pub(crate) csp: crate::csp::CspState,
    /// Reports on their way to observers and endpoints (see
    /// `reporting.rs`).
    pub(crate) reporting: crate::reporting::ReportingState,
    /// The focused element (`document.activeElement`).
    pub focused: Option<NodeId>,
    /// Bumped by the embedder when layout inputs other than the DOM change
    /// (viewport, stylesheets), so cached computed styles are refreshed.
    pub layout_generation: u64,
    /// Functions of the script prelude called by the embedder (input
    /// dispatch, viewport changes).
    pub prelude_hooks: Vec<(String, Value)>,
    /// Unimplemented members already reported to the console.
    pub unimplemented: HashSet<&'static str>,
    /// Functions registered per realm by the frames prelude
    /// (`crossOriginWindow`, `receiveMessage`).
    pub realm_hooks: Vec<(oxide_js::vm::RealmId, String, Value)>,
    /// Web Locks requests in flight or held, by request id: the realm
    /// that made them (see `locks.rs`).
    pub lock_requests: std::collections::HashMap<u64, oxide_js::vm::RealmId>,
    /// The media session state last sent to the browser.
    pub media_session: Option<crate::mediasession::MediaSessionState>,
    /// The realms (documents) holding a screen wake lock.
    pub wake_locks: std::collections::HashSet<oxide_js::vm::RealmId>,
    /// The realms (documents) waiting for a position, and whether each
    /// asked for high accuracy (see `geolocation.rs`).
    pub geolocation: std::collections::HashMap<oxide_js::vm::RealmId, bool>,
    /// The video in Picture-in-Picture (see `pip.rs`).
    pub pip: Option<crate::pip::Pip>,
    /// Speech synthesis (see `speech.rs`).
    pub speech: crate::speech::SpeechState,
    /// `EyeDropper` and `IdleDetector` (see `desktop.rs`).
    pub desktop: crate::desktop::DesktopState,
    /// The embedder shows windows for them.
    pub video_windows: bool,
    /// Whether the browser was asked for gamepad snapshots (see
    /// `gamepad.rs`).
    pub gamepads_watched: bool,
    /// Media jobs (recordings) by id (see `mediajobs.rs`).
    pub(crate) media_jobs: std::collections::HashMap<u64, crate::mediajobs::JobEntry>,
    /// Live media-process sources the pages feed (canvas and element
    /// capture, see `capture.rs`).
    pub(crate) pushed_sources: usize,
    /// The session history of each navigable as the Navigation API keeps
    /// it (`None`: the top-level one, else the frame element), so a frame's
    /// next document continues it (see `navigation.rs`).
    pub nav_sessions: std::collections::HashMap<Option<NodeId>, String>,
    /// Windows a realm got a cross-origin wrapper for (see
    /// [`crate::frames::window_value`]): once accessible through
    /// `document.domain`, the realm keeps getting the same wrapper (which
    /// forwards), so `WindowProxy` identity holds. Only compared, never
    /// dereferenced.
    pub cross_origin_wrapped: Vec<(oxide_js::vm::RealmId, oxide_js::vm::ObjRef)>,
    /// Nesting depth of editing commands (re-entrancy guard).
    pub editing_depth: u32,
    /// Documents with a `selectionchange` event queued.
    pub selection_change_queued: Vec<NodeId>,
    /// Script URLs of nested browsing contexts and their realm (to find the
    /// incumbent window of `postMessage` from the stack).
    pub script_realms: Vec<(String, oxide_js::vm::RealmId)>,
}

/// Answers that are walks of a whole document without a cache.
#[derive(Debug, Default)]
pub(crate) struct LookupCaches {
    /// Named access on the window.
    pub(crate) window_names: RefCell<Option<crate::dom::idmap::IdMap>>,
    /// `Document`'s named getter: every property a script reads from
    /// `document` that the prototype chain does not have asks it (feature
    /// tests).
    pub(crate) document_names: RefCell<Option<crate::dom::idmap::IdMap>>,
    /// The `base` element that sets the document's base URL.
    pub(crate) base: RefCell<Vec<crate::view::BaseCache>>,
}

/// The binding state of one JS runtime: the DOM arena, the windows and
/// event-loop data.
#[derive(Debug)]
pub struct Env {
    /// The DOM arena. Never hold a borrow across a call into JS.
    pub dom: RefCell<Dom>,
    /// The (main) Window's associated document.
    pub document: Cell<Option<NodeId>>,
    /// Event loop state.
    pub state: RefCell<LoopState>,
    /// Hooks into the script runtime.
    pub hooks: RefCell<Option<Rc<dyn ScriptHooks>>>,
    /// Whether the next collection may reclaim DOM nodes (only at
    /// quiescent points, when no native code holds node ids).
    pub(crate) quiescent: Cell<bool>,
    /// Nodes marked during the current collection.
    pub(crate) gc_marks: RefCell<NodeMarks>,
    /// The nodes host objects reported to the collector since the last
    /// full collection began: every node an *old* host object may hold.
    /// Minor collections do not trace old objects, so these nodes are
    /// roots of theirs (see [`crate::rt::gc`]). By slot index: a node that
    /// takes the slot of a freed one counts as held too, which only keeps
    /// it until the next full collection.
    pub(crate) gc_held: RefCell<NodeMarks>,
    /// The nodes that got a wrapper since the last collection ended: the
    /// only wrappers a minor collection can collect (see
    /// [`crate::rt::gc`], "Minor collections inside scripts").
    pub(crate) young_wrappers: RefCell<Vec<NodeId>>,
    /// Verify mode of DOM collections ([`crate::set_dom_gc_verify`]).
    pub(crate) gc_verify: Cell<bool>,
    /// Verify mode: what the DOM collection that just ran would have
    /// freed, to be checked against a full marking pass.
    pub(crate) gc_check: RefCell<Option<GcCheck>>,
    /// The document URL used for `location` and `document.URL`.
    pub url: RefCell<String>,
    /// The (main) global object.
    pub global: Cell<Option<oxide_js::vm::ObjRef>>,
    /// All windows (the main window first, then nested browsing contexts).
    pub windows: RefCell<Vec<WindowInfo>>,
    /// The embedder's layout, navigation and network services.
    pub view: RefCell<Option<Rc<dyn crate::view::ViewHost>>>,
    /// Custom element registries, reactions and slot change signals.
    pub(crate) custom: RefCell<crate::dom::custom_elements::CeState>,
    /// The editing undo / redo stacks.
    pub(crate) undo: RefCell<crate::editing::UndoState>,
    /// Bitmaps of `<canvas>` elements (see [`crate::canvas`]).
    pub canvases: RefCell<crate::canvas::CanvasRegistry>,
    /// A canvas bitmap changed since the embedder last looked
    /// ([`crate::canvas::take_canvas_changes`]).
    pub canvas_dirty: Cell<bool>,
    /// WebGL contexts of the realm (see `webgl`).
    pub webgl: RefCell<crate::webgl::WebGlRegistry>,
    /// The media elements (see [`crate::media`]).
    pub media: RefCell<crate::media::MediaRegistry>,
    /// Lookups cached against versions of `dom` (so they are this page's
    /// only: the next page's DOM may reach the same version).
    pub(crate) lookups: LookupCaches,
    /// The runtime's WebSockets (see [`crate::websocket`]).
    pub websockets: RefCell<crate::websocket::Sockets>,
    /// The runtime's streamed requests (see [`crate::netstream`]).
    pub net_streams: RefCell<crate::netstream::Streams>,
    /// The runtime's peer connections (see [`crate::webrtc`]).
    pub webrtc: RefCell<crate::webrtc::Peers>,
    /// The audio contexts (see [`crate::webaudio`]).
    pub webaudio: RefCell<crate::webaudio::WebAudio>,
}

impl Env {
    /// The hooks, if installed (cloned so no borrow is held while calling).
    pub fn hooks(&self) -> Option<Rc<dyn ScriptHooks>> {
        self.hooks.borrow().clone()
    }

    /// The main Window's document.
    pub fn document(&self) -> Option<NodeId> {
        self.document.get()
    }
}

/// The binding state of `vm`.
///
/// # Panics
/// If `vm` was not set up by [`crate::install`] (only binding natives call
/// this, and they exist only in such runtimes).
pub fn env(vm: &Vm) -> Rc<Env> {
    vm.embedder::<Env>()
        .expect("the DOM bindings are installed in this runtime")
}

/// What a DOM (minor) collection decided, kept in verify mode until the
/// full collection that checks it.
#[derive(Debug, Default)]
pub(crate) struct GcCheck {
    /// The nodes it left unmarked (it frees them when not verifying).
    pub dead: Vec<NodeId>,
    /// The nodes whose wrappers it collected.
    pub lost: Vec<NodeId>,
}

/// A set of nodes of the arena as a bitset by node index (the nodes marked
/// during a collection: no node is freed until its end, so an index names
/// one node).
#[derive(Debug, Default)]
pub(crate) struct NodeMarks {
    bits: Vec<u64>,
}

impl NodeMarks {
    /// Empties the set, keeping its storage.
    pub(crate) fn clear(&mut self) {
        self.bits.fill(0);
    }

    /// Adds `id`; returns whether it was not in the set.
    pub(crate) fn insert(&mut self, id: NodeId) -> bool {
        let (word, bit) = ((id.index() / 64) as usize, id.index() % 64);
        if self.bits.len() <= word {
            self.bits.resize(word + 1, 0);
        }
        let had = self.bits[word] & (1 << bit) != 0;
        self.bits[word] |= 1 << bit;
        !had
    }

    /// Whether `id`'s index is in the set.
    pub(crate) fn contains(&self, id: &NodeId) -> bool {
        let (word, bit) = ((id.index() / 64) as usize, id.index() % 64);
        self.bits.get(word).is_some_and(|w| w & (1 << bit) != 0)
    }

    /// The indices in the set, in order.
    pub(crate) fn indices(&self) -> impl Iterator<Item = u32> + '_ {
        self.bits
            .iter()
            .enumerate()
            .filter(|(_, w)| **w != 0)
            .flat_map(|(i, &w)| {
                let base = i as u32 * 64;
                (0..64u32)
                    .filter(move |b| w & (1 << b) != 0)
                    .map(move |b| base + b)
            })
    }
}

impl LoopState {
    /// When a timer of `delay` ms set now is due.
    pub(crate) fn timer_due(&self, delay: f64) -> f64 {
        // (Timers without a delay are due at once, in order.)
        let worked = match self.now_set_at {
            Some(at) if self.real_time_timers && delay > 0.0 => at.elapsed().as_secs_f64() * 1000.0,
            _ => 0.0,
        };
        self.now + worked + delay
    }
}
