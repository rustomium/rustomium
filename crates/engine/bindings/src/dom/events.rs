//! `EventTarget`, `Event`, `CustomEvent`, `AbortController` /
//! `AbortSignal`, event handlers and the event dispatch algorithm.
//!
//! <https://dom.spec.whatwg.org/#events>

use std::cell::Cell;
use std::rc::Rc;

use rustomium_dom::NodeId;

use crate::Imp;
use crate::generated::{
    ABORT_SIGNAL_CLASS, ABORT_SIGNAL_SPEC, AbortControllerMethods, AbortSignalMethods,
    CUSTOM_EVENT_CLASS, CustomEventMethods, ERROR_EVENT_CLASS, ERROR_EVENT_SPEC, EVENT_CLASS,
    EVENT_SPEC, EVENT_TARGET_CLASS, EventMethods, EventTargetMethods, dicts, unions,
};
use crate::rt::{
    self, CallCtx, HostClass, HostData, HostPayload, JsResult, ObjRef, ObjectKind, PropertyKey,
    Throw, Value, Vm,
};
use crate::state::env;

/// An event listener.
#[derive(Debug)]
pub struct Listener {
    /// Event type.
    pub type_: String,
    /// Callback (function or object with `handleEvent`); `Null` for the
    /// event handler listener.
    pub callback: Value,
    /// Capture flag.
    pub capture: bool,
    /// Passive flag.
    pub passive: bool,
    /// Once flag.
    pub once: bool,
    /// Removed flag (shared with in-flight dispatch snapshots).
    pub removed: Cell<bool>,
}

/// Event target state, the payload of every event target host object.
#[derive(Debug, Default)]
pub struct EventTargetData {
    /// The node, when the event target is a node's wrapper. The id lives
    /// here and not in [`HostData::external`] so that a wrapper is an
    /// ordinary young object to minor collections: it survives one only
    /// when something refers to it or its node is reachable (see
    /// [`crate::rt::gc`]).
    pub node: Option<NodeId>,
    /// The event listener list.
    pub listeners: Vec<Rc<Listener>>,
    /// Event handlers (`onclick` …) by event type.
    pub handlers: Vec<(String, Value)>,
    /// AbortSignal: listeners to remove on abort, with their targets.
    pub abort_algorithms: Vec<(Value, Rc<Listener>)>,
    /// AbortSignal: functions of the preludes to call on abort, before the
    /// event.
    pub abort_steps: Vec<Value>,
}

impl HostPayload for EventTargetData {
    fn trace(&self, mark: &mut dyn FnMut(&Value)) {
        for l in &self.listeners {
            mark(&l.callback);
        }
        for (_, h) in &self.handlers {
            mark(h);
        }
        for (t, l) in &self.abort_algorithms {
            mark(t);
            mark(&l.callback);
        }
        self.abort_steps.iter().for_each(mark);
    }
    fn externals(&self, report: &mut dyn FnMut(u64)) {
        if let Some(n) = self.node {
            report(n.to_bits());
        }
    }
}

/// Event state, the payload of every event object.
#[derive(Debug, Default)]
pub struct EventData {
    /// `type`
    pub type_: String,
    /// `bubbles`
    pub bubbles: bool,
    /// `cancelable`
    pub cancelable: bool,
    /// `composed`
    pub composed: bool,
    /// `isTrusted`
    pub is_trusted: bool,
    /// `timeStamp`
    pub time_stamp: f64,
    /// `eventPhase`
    pub phase: u16,
    /// Stop propagation flag.
    pub stop_propagation: bool,
    /// Stop immediate propagation flag.
    pub stop_immediate: bool,
    /// Canceled flag.
    pub canceled: bool,
    /// In passive listener flag.
    pub in_passive: bool,
    /// Initialized flag.
    pub initialized: bool,
    /// Dispatch flag.
    pub dispatching: bool,
    /// `target`
    pub target: Value,
    /// `currentTarget`
    pub current_target: Value,
    /// `relatedTarget` (and similar) for UI events.
    pub related_target: Value,
    /// The event path (for `composedPath()`).
    pub path: Vec<Value>,
    /// Per path entry: (root-of-closed-tree, slot-in-closed-tree).
    pub path_flags: Vec<(bool, bool)>,
    /// Fields of event subclasses (`detail`, `clientX`, …).
    pub fields: Vec<(String, Value)>,
}

impl EventData {
    /// Sets `relatedTarget` (also the stored init field that UI event
    /// getters read).
    pub fn set_related_target(&mut self, v: Value) {
        if let Some((_, f)) = self.fields.iter_mut().find(|(n, _)| n == "relatedTarget") {
            *f = v.clone();
        }
        self.related_target = v;
    }
}

impl HostPayload for EventData {
    fn trace(&self, mark: &mut dyn FnMut(&Value)) {
        mark(&self.target);
        mark(&self.current_target);
        mark(&self.related_target);
        for v in &self.path {
            mark(v);
        }
        for (_, v) in &self.fields {
            mark(v);
        }
    }
}

fn event_data(vm: &Vm, o: ObjRef) -> Option<&EventData> {
    vm.host_data(o)?.payload::<EventData>()
}

pub(crate) fn event_data_mut(vm: &mut Vm, o: ObjRef) -> Option<&mut EventData> {
    vm.host_data_mut(o)?.payload_mut::<EventData>()
}

fn target_data_mut(vm: &mut Vm, o: ObjRef) -> Option<&mut EventTargetData> {
    vm.host_data_mut(o)?.payload_mut::<EventTargetData>()
}

fn target_data(vm: &Vm, o: ObjRef) -> Option<&EventTargetData> {
    vm.host_data(o)?.payload::<EventTargetData>()
}

/// The current high-resolution time relative to the time origin (ms): the
/// event loop's clock plus the real time elapsed since it was last set,
/// coarsened to 100 µs (the resolution for documents that are not
/// cross-origin isolated) and monotonic.
/// <https://w3c.github.io/hr-time/#dfn-coarsen-time>
pub fn now(vm: &Vm) -> f64 {
    const RESOLUTION_MS: f64 = 0.1;
    let shared = clock(vm);
    let origin = clock_origin(vm);
    (((shared - origin) / RESOLUTION_MS).floor() * RESOLUTION_MS).max(RESOLUTION_MS)
}

/// The time origin of the current realm on [`clock`] (ms).
pub fn clock_origin(vm: &Vm) -> f64 {
    let env = env(vm);
    let st = env.state.borrow();
    st.time_origins.get(&vm.realm).copied().unwrap_or(0.0)
}

/// The shared high-resolution clock of the event loop (ms, monotonic): its
/// clock plus the real time elapsed since it was last set.
pub fn clock(vm: &Vm) -> f64 {
    env_clock(&env(vm))
}

/// [`clock`] of an environment.
pub fn env_clock(env: &crate::state::Env) -> f64 {
    let mut st = env.state.borrow_mut();
    // Without a host clock, real time counts from the first reading.
    let set_at = *st.now_set_at.get_or_insert_with(std::time::Instant::now);
    let elapsed = set_at.elapsed().as_secs_f64() * 1000.0;
    // `now_offset` holds the last value returned.
    let t = (st.now + elapsed).max(st.now_offset);
    st.now_offset = t;
    if st.clock_unix_zero.is_none() {
        st.clock_unix_zero = Some(unix_now_ms() - t);
    }
    t
}

/// The current Unix time in ms, with its fraction.
fn unix_now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

/// `performance.timeOrigin` of the current realm: the Unix time (ms) of
/// its time origin — the navigation that created its browsing context
/// (for a worker, its creation) — coarsened like `performance.now()`. The
/// event loop's clock is mapped to Unix time once, at its first reading,
/// so this stays constant and `timeOrigin + now()` tracks `Date.now()`
/// as long as the clock runs in real time.
/// <https://w3c.github.io/hr-time/#dom-performance-timeorigin>
pub fn time_origin(vm: &Vm) -> f64 {
    const RESOLUTION_MS: f64 = 0.1;
    let shared = clock(vm);
    let env = env(vm);
    let st = env.state.borrow();
    let origin = st.time_origins.get(&vm.realm).copied().unwrap_or(0.0);
    let zero = st.clock_unix_zero.unwrap_or_else(|| unix_now_ms() - shared);
    ((zero + origin) / RESOLUTION_MS).floor() * RESOLUTION_MS
}

/// Creates an event object of `class` with prototype `proto`.
pub fn new_event_object(
    vm: &mut Vm,
    class: &'static HostClass,
    proto: ObjRef,
    type_: &str,
    bubbles: bool,
    cancelable: bool,
) -> ObjRef {
    let mut hd = HostData::new(class);
    hd.payload = Some(Box::new(EventData {
        type_: type_.to_owned(),
        bubbles,
        cancelable,
        initialized: true,
        time_stamp: now(vm),
        target: Value::Null,
        current_target: Value::Null,
        related_target: Value::Null,
        ..EventData::default()
    }));
    let e = vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(hd)));
    rt::install::define_unforgeables(vm, e, &EVENT_SPEC);
    e
}

/// Creates a trusted `Event` (as the user agent does for `load` etc.).
pub fn new_trusted_event(vm: &mut Vm, type_: &str, bubbles: bool, cancelable: bool) -> ObjRef {
    let proto = rt::interface_proto(vm, &EVENT_SPEC);
    let e = new_event_object(vm, &EVENT_CLASS, proto, type_, bubbles, cancelable);
    if let Some(d) = event_data_mut(vm, e) {
        d.is_trusted = true;
    }
    e
}

/// Constructs an event subclass from its init dictionary (converted to a JS
/// object): `bubbles`, `cancelable` and `composed` go to the event, every
/// other member becomes a stored field read by the subclass getters.
pub fn construct(
    vm: &mut Vm,
    proto: ObjRef,
    class: &'static HostClass,
    type_: String,
    init: Value,
) -> JsResult<ObjRef> {
    let e = new_event_object(vm, class, proto, &type_, false, false);
    vm.root(&Value::Object(e));
    if let Value::Object(init) = init {
        let keys = vm.own_property_keys(init)?;
        let mut fields = Vec::new();
        let (mut bubbles, mut cancelable, mut composed) = (false, false, false);
        for k in keys {
            let v = vm.get(init, &k, &Value::Object(init))?;
            let name = k.to_js_string().to_rust_string();
            match name.as_str() {
                "bubbles" => bubbles = v.to_boolean(),
                "cancelable" => cancelable = v.to_boolean(),
                "composed" => composed = v.to_boolean(),
                _ => fields.push((name, v)),
            }
        }
        if let Some(d) = event_data_mut(vm, e) {
            d.bubbles = bubbles;
            d.cancelable = cancelable;
            d.composed = composed;
            if let Some((_, rt)) = fields.iter().find(|(n, _)| n == "relatedTarget") {
                d.related_target = rt.clone();
            }
            d.fields = fields;
        }
    }
    Ok(e)
}

/// Conversion of stored event fields back to Rust values.
pub trait FromStored: Sized {
    /// Converts a stored value (`None` = absent); `None` if impossible.
    fn from_stored(vm: &Vm, v: Option<&Value>) -> Option<Self>;
}

impl FromStored for bool {
    fn from_stored(_vm: &Vm, v: Option<&Value>) -> Option<Self> {
        Some(v.is_some_and(Value::to_boolean))
    }
}

macro_rules! stored_num {
    ($($t:ty),*) => {$(
        impl FromStored for $t {
            fn from_stored(_vm: &Vm, v: Option<&Value>) -> Option<Self> {
                Some(match v {
                    Some(Value::Number(n)) => *n as $t,
                    _ => 0 as $t,
                })
            }
        }
    )*};
}
stored_num!(i8, u8, i16, u16, i32, u32, i64, u64, f64);

impl FromStored for String {
    fn from_stored(_vm: &Vm, v: Option<&Value>) -> Option<Self> {
        Some(match v {
            Some(Value::String(s)) => s.to_rust_string(),
            _ => String::new(),
        })
    }
}

impl FromStored for Value {
    fn from_stored(_vm: &Vm, v: Option<&Value>) -> Option<Self> {
        Some(v.cloned().unwrap_or(Value::Undefined))
    }
}

impl FromStored for ObjRef {
    fn from_stored(_vm: &Vm, v: Option<&Value>) -> Option<Self> {
        match v {
            Some(Value::Object(o)) => Some(*o),
            _ => None,
        }
    }
}

impl FromStored for NodeId {
    fn from_stored(vm: &Vm, v: Option<&Value>) -> Option<Self> {
        rt::wrap::node_of_value(vm, v?)
    }
}

impl<T: FromStored> FromStored for Option<T> {
    fn from_stored(vm: &Vm, v: Option<&Value>) -> Option<Self> {
        match v {
            None | Some(Value::Null | Value::Undefined) => Some(None),
            Some(x) => Some(T::from_stored(vm, Some(x))),
        }
    }
}

/// A stored field of an event subclass.
pub fn stored<T: FromStored>(vm: &mut Vm, this: ObjRef, name: &str) -> JsResult<T> {
    let v = event_data(vm, this).and_then(|d| {
        d.fields
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
    });
    match T::from_stored(vm, v.as_ref()) {
        Some(x) => Ok(x),
        None => Err(vm.type_error(&format!("The event has no '{name}'."))),
    }
}

/// Whether an event of type `type_` dispatched at `node` (bubbling) could
/// reach a listener or an event handler: one registered on the node, an
/// ancestor (shadow hosts included) or the window, or an `on<type>`
/// content attribute there. Lets the embedder skip events nothing can
/// observe (`transitionend` for every element of a transitioned list).
pub fn may_reach_listener(vm: &Vm, node: NodeId, type_: &str) -> bool {
    let env = env(vm);
    let dom = env.dom.borrow();
    if !dom.contains(node) {
        return false;
    }
    let listens = |o: ObjRef| {
        target_data(vm, o).is_some_and(|d| {
            d.listeners
                .iter()
                .any(|l| l.type_ == type_ && !l.removed.get())
                || d.handlers
                    .iter()
                    .any(|(t, h)| t == type_ && !matches!(h, Value::Null))
        })
    };
    let attr = format!("on{type_}");
    let mut cur = Some(node);
    let mut root = node;
    while let Some(n) = cur {
        if dom.element(n).is_some_and(|e| e.attribute(&attr).is_some()) {
            return true;
        }
        if let Some(rustomium_dom::Reflector(bits)) = dom.reflector(n) {
            let o = ObjRef::from_bits(bits);
            if vm
                .host_data(o)
                .is_some_and(|h| rt::wrap::external_of(h) == Some(n.to_bits()))
                && listens(o)
            {
                return true;
            }
        }
        root = n;
        cur = dom.parent(n).or_else(|| dom.shadow_host(n));
    }
    drop(dom);
    crate::frames::window_ids_for_document(&env, root).is_none_or(|(_, g)| listens(g))
}

/// Whether window global `global` has a listener or event handler for one
/// of `types`, or its document's body element has an `on<type>` content
/// attribute (forwarded to the window). Works for a discarded window too.
pub fn window_listens(vm: &Vm, global: ObjRef, types: &[&str]) -> bool {
    let has = target_data(vm, global).is_some_and(|d| {
        d.listeners
            .iter()
            .any(|l| types.contains(&l.type_.as_str()) && !l.removed.get())
            || d.handlers
                .iter()
                .any(|(t, h)| types.contains(&t.as_str()) && !matches!(h, Value::Null))
    });
    if has {
        return true;
    }
    let Some(doc) = crate::frames::window_document(vm, global) else {
        return false;
    };
    let env = env(vm);
    let dom = env.dom.borrow();
    let Some(root) = dom.document_element(doc) else {
        return false;
    };
    dom.children(root).into_iter().any(|c| {
        (dom.is_html_element(c, "body") || dom.is_html_element(c, "frameset"))
            && dom.element(c).is_some_and(|e| {
                types
                    .iter()
                    .any(|t| e.attribute(&format!("on{t}")).is_some())
            })
    })
}

/// Whether `o` is an event target host object.
pub fn is_event_target(vm: &Vm, o: ObjRef) -> bool {
    target_data(vm, o).is_some()
}

/// The event handler value for `event` on `o`.
pub fn get_event_handler(vm: &mut Vm, o: ObjRef, event: &str) -> Value {
    target_data(vm, o)
        .and_then(|d| {
            d.handlers
                .iter()
                .find(|(t, _)| t == event)
                .map(|(_, h)| h.clone())
        })
        .unwrap_or(Value::Null)
}

/// Sets the event handler for `event` on `o` (registering the event
/// handler listener the first time).
pub fn set_event_handler(vm: &mut Vm, o: ObjRef, event: &str, handler: Value) {
    let Some(d) = target_data_mut(vm, o) else {
        return;
    };
    if let Some(h) = d.handlers.iter_mut().find(|(t, _)| t == event) {
        h.1 = handler;
        return;
    }
    if handler.is_nullish() {
        return;
    }
    d.handlers.push((event.to_owned(), handler));
    d.listeners.push(Rc::new(Listener {
        type_: event.to_owned(),
        callback: Value::Null,
        capture: false,
        passive: false,
        once: false,
        removed: Cell::new(false),
    }));
    let node = d.node;
    note_listening(vm, node);
    // (The listener of a handler is passive by default on the window, the
    // document and its root and body, as for `addEventListener`.)
    let passive = default_passive(vm, o, event);
    note_wheel_blocker(vm, o, node, event, passive);
}

/// Records a target that got a listener for `type_` (see
/// `LoopState::wheel_blockers`) if it is a cancelable wheel listener.
fn note_wheel_blocker(vm: &Vm, target: ObjRef, node: Option<NodeId>, type_: &str, passive: bool) {
    if passive || !matches!(type_, "wheel" | "mousewheel") {
        return;
    }
    let env = env(vm);
    match node {
        Some(n) => {
            let mut st = env.state.borrow_mut();
            if !st.wheel_blockers.contains(&n) {
                st.wheel_blockers.push(n);
            }
        }
        None if crate::frames::window_for_global(&env, target).is_some() => {
            env.state.borrow_mut().wheel_blocking_window = true;
        }
        None => {}
    }
}

/// The targets of `wheel` / `mousewheel` listeners that may cancel the
/// event: whether a window has one (once a window had one, it counts for
/// good), and the nodes that still have one (live nodes whose wrapper
/// has a non-passive listener or an event handler).
pub fn blocking_wheel_targets(vm: &Vm) -> (bool, Vec<NodeId>) {
    let env = env(vm);
    let (window, candidates) = {
        let st = env.state.borrow();
        (st.wheel_blocking_window, st.wheel_blockers.clone())
    };
    if candidates.is_empty() {
        return (window, candidates);
    }
    let blocks = |o: ObjRef| {
        target_data(vm, o).is_some_and(|d| {
            d.listeners.iter().any(|l| {
                matches!(l.type_.as_str(), "wheel" | "mousewheel") && !l.passive && !l.removed.get()
            })
        })
    };
    let live: Vec<NodeId> = {
        let dom = env.dom.borrow();
        candidates
            .into_iter()
            .filter(|&n| {
                dom.contains(n)
                    && dom
                        .reflector(n)
                        .is_some_and(|rustomium_dom::Reflector(bits)| {
                            let o = ObjRef::from_bits(bits);
                            vm.host_data(o)
                                .is_some_and(|h| rt::wrap::external_of(h) == Some(n.to_bits()))
                                && blocks(o)
                        })
            })
            .collect()
    };
    env.state.borrow_mut().wheel_blockers = live.clone();
    (window, live)
}

/// A listener was added to the wrapper of `node` (see
/// `LoopState::listening`).
fn note_listening(vm: &Vm, node: Option<NodeId>) {
    if let Some(n) = node
        && let Some(env) = vm.embedder_ref::<crate::Env>()
    {
        env.state.borrow_mut().listening.push(n);
    }
}

/// The default passive value: `touchstart`, `touchmove`, `wheel` and
/// `mousewheel` listeners on the window, the document, its document element
/// or its body are passive.
fn default_passive(vm: &Vm, target: ObjRef, type_: &str) -> bool {
    if !matches!(type_, "touchstart" | "touchmove" | "wheel" | "mousewheel") {
        return false;
    }
    let env = env(vm);
    if crate::frames::window_for_global(&env, target).is_some() {
        return true;
    }
    let Some(node) = rt::wrap::node_of_value(vm, &Value::Object(target)) else {
        return false;
    };
    let dom = env.dom.borrow();
    if !dom.contains(node) {
        return false;
    }
    let doc = dom.node_document(node);
    if node == doc || dom.document_element(doc) == Some(node) {
        return true;
    }
    dom.is_html_element(node, "body")
        && dom
            .parent(node)
            .is_some_and(|p| dom.document_element(doc) == Some(p))
}

/// Events of `body`/`frameset` content attributes that set handlers on the
/// window.
const WINDOW_FORWARDED: &[&str] = &[
    "afterprint",
    "beforeprint",
    "beforeunload",
    "hashchange",
    "languagechange",
    "message",
    "messageerror",
    "offline",
    "online",
    "pagehide",
    "pagereveal",
    "pageshow",
    "pageswap",
    "popstate",
    "rejectionhandled",
    "storage",
    "unhandledrejection",
    "unload",
    "blur",
    "error",
    "focus",
    "load",
    "resize",
    "scroll",
];

/// Event handler content attributes of every element besides those of
/// `HTMLElement` in the interface definitions: of other specifications, and
/// those that browsers have in addition.
const MORE_HANDLERS: &[&str] = &[
    "animationcancel",
    "animationend",
    "animationiteration",
    "animationstart",
    "beforecopy",
    "beforecut",
    "beforepaste",
    "contentvisibilityautostatechange",
    "focusin",
    "focusout",
    "mousewheel",
    "scrollsnapchange",
    "scrollsnapchanging",
    "touchcancel",
    "touchend",
    "touchmove",
    "touchstart",
    "transitioncancel",
    "transitionend",
    "transitionrun",
    "transitionstart",
    "webkitfullscreenchange",
    "webkitfullscreenerror",
];

/// The event that the attribute `name` (in no namespace) of `e` is the
/// handler of, if it is an event handler content attribute: `onfoo` is an
/// attribute like any other.
///
/// <https://html.spec.whatwg.org/#event-handler-content-attributes>
pub(crate) fn handler_attribute<'a>(
    e: &rustomium_dom::ElementData,
    name: &'a str,
) -> Option<&'a str> {
    use rustomium_dom::Namespace;
    let event = name.strip_prefix("on")?;
    let tag = &*e.local_name;
    let own = match e.namespace {
        Some(Namespace::Html) => match tag {
            "body" | "frameset" => WINDOW_FORWARDED.contains(&event),
            "audio" | "video" => matches!(event, "encrypted" | "waitingforkey"),
            "input" => event == "search",
            _ => false,
        },
        Some(Namespace::Svg) => {
            matches!(
                tag,
                "animate" | "animateMotion" | "animateTransform" | "set"
            ) && matches!(event, "begin" | "end" | "repeat")
        }
        Some(Namespace::MathMl) => false,
        _ => return None,
    };
    let global = || {
        let shared = crate::generated::HTML_ELEMENT_SPEC.attributes;
        shared.iter().any(|a| a.name == name) || MORE_HANDLERS.contains(&event)
    };
    (own || global()).then_some(event)
}

/// The object whose handler a content attribute `on<event>` on `el` sets
/// (the element, or the window for forwarded `body` handlers).
fn content_handler_target(vm: &mut Vm, el: NodeId, event: &str) -> Option<ObjRef> {
    let env = env(vm);
    let (forwarded, doc) = {
        let dom = env.dom.borrow();
        let e = dom.element(el)?;
        let html = e.namespace == Some(rustomium_dom::Namespace::Html);
        let body_like = html && matches!(&*e.local_name, "body" | "frameset");
        (
            body_like && WINDOW_FORWARDED.contains(&event),
            dom.node_document(el),
        )
    };
    if forwarded {
        return crate::frames::window_ids_for_document(&env, doc).map(|(_, g)| g);
    }
    Some(rt::wrap_node(vm, el))
}

/// For `body`/`frameset` elements, window event handlers live on the
/// window.
pub fn forwarded_handler_target(vm: &mut Vm, o: ObjRef, event: &str) -> ObjRef {
    if !WINDOW_FORWARDED.contains(&event) {
        return o;
    }
    match rt::wrap::node_of_value(vm, &Value::Object(o)) {
        Some(el) => content_handler_target(vm, el, event).unwrap_or(o),
        None => o,
    }
}

/// Compiles the content attribute event handler `source` for `el`.
fn compile_handler(
    vm: &mut Vm,
    el: NodeId,
    event: &str,
    source: &str,
    window_error: bool,
) -> Value {
    let params = if window_error {
        "event, source, lineno, colno, error"
    } else {
        "event"
    };
    let wrapper = format!(
        "(function(__d, __f) {{ with (__d) with (__f) with (this) return function on{event}({params}) {{\n{source}\n}}; }})"
    );
    // The handler is a script of the element's document, not of whatever
    // script ran last (handlers compile lazily, e.g. when an iframe's
    // `load` fires right after the frame's own scripts ran). The path
    // tells `postMessage` its incumbent window.
    let doc = crate::dom::node::with_dom(vm, |d| d.node_document(el));
    let realm =
        crate::frames::window_realm_for_document(&crate::state::env(vm), doc).unwrap_or(vm.realm);
    let saved_path = vm.script_path.clone();
    if let Some(path) = crate::frames::script_path_for_document(vm, doc) {
        vm.script_path = path;
    }
    let f = match vm.eval_script_in(&wrapper, realm) {
        Ok(f) => f,
        Err(oxide_js::vm::eval::ScriptError::Syntax(msg)) => {
            vm.script_path = saved_path;
            let e = vm.make_error(oxide_js::vm::ErrorType::Syntax, &msg);
            let _ = report_exception(vm, Throw::Value(e));
            return Value::Null;
        }
        Err(oxide_js::vm::eval::ScriptError::Throw(_)) => {
            vm.script_path = saved_path;
            return Value::Null;
        }
    };
    vm.script_path = saved_path;
    vm.root(&f);
    let (doc, form) = {
        let env = env(vm);
        let dom = env.dom.borrow();
        let doc = dom.node_document(el);
        let form = std::iter::once(el)
            .chain(dom.ancestors(el))
            .find(|&n| dom.is_html_element(n, "form"));
        (doc, form)
    };
    let d = Value::Object(rt::wrap_node(vm, doc));
    vm.root(&d);
    let fo = match form {
        Some(f) => Value::Object(rt::wrap_node(vm, f)),
        None => Value::Object(vm.new_object()),
    };
    vm.root(&fo);
    let this = Value::Object(rt::wrap_node(vm, el));
    vm.call(&f, this, &[d, fo]).unwrap_or(Value::Null)
}

/// Re-reads the content attribute `on<event>` of `el` into its handler, if
/// it is one.
///
/// <https://html.spec.whatwg.org/#event-handler-attributes>
pub fn content_handler_changed(vm: &mut Vm, el: NodeId, event: &str) {
    let known = crate::dom::node::with_dom(vm, |d| {
        d.element(el)
            .is_some_and(|e| handler_attribute(e, &format!("on{event}")).is_some())
    });
    if !known {
        return;
    }
    let Some(target) = content_handler_target(vm, el, event) else {
        return;
    };
    let source = crate::dom::node::with_dom(vm, |d| {
        d.element(el)
            .and_then(|e| e.attribute_ns(None, &format!("on{event}")))
            .map(str::to_owned)
    });
    // (What a policy refuses leaves the handler there is.)
    if source.is_some() && crate::csp::handler_refused(vm, el, event) {
        return;
    }
    let window_error =
        event == "error" && crate::frames::window_for_global(&env(vm), target).is_some();
    let handler = match source {
        Some(s) => compile_handler(vm, el, event, &s, window_error),
        None => Value::Null,
    };
    set_event_handler(vm, target, event, handler);
}

/// Before dispatching `type_` at a node: compiles a content attribute
/// handler set by the parser that was not compiled yet.
fn ensure_content_handler(vm: &mut Vm, item: ObjRef, type_: &str) {
    let node = match rt::wrap::node_of_value(vm, &Value::Object(item)) {
        Some(n) => n,
        // A window: its forwarded handlers come from the content
        // attributes of the body element (`<body onload>`).
        None => match forwarded_body(vm, item, type_) {
            Some(n) => n,
            None => return,
        },
    };
    let has_attr = crate::dom::node::with_dom(vm, |d| {
        d.contains(node)
            && d.element(node).is_some_and(|e| {
                e.attributes.iter().any(|a| {
                    a.namespace.is_none()
                        && a.local_name.strip_prefix("on") == Some(type_)
                        && handler_attribute(e, &a.local_name).is_some()
                })
            })
    });
    if !has_attr {
        return;
    }
    let known = target_data(vm, item).is_some_and(|d| d.handlers.iter().any(|(t, _)| t == type_));
    if !known {
        content_handler_changed(vm, node, type_);
    }
}

/// The body element (a `body` or `frameset` child of the document element)
/// of the document of window global `global`, when `type_` is a handler
/// it forwards to the window.
fn forwarded_body(vm: &mut Vm, global: ObjRef, type_: &str) -> Option<NodeId> {
    if !WINDOW_FORWARDED.contains(&type_) {
        return None;
    }
    let env = env(vm);
    let doc = crate::frames::window_for_global(&env, global)?
        .document
        .get()?;
    let dom = env.dom.borrow();
    let root = dom.document_element(doc)?;
    dom.children(root)
        .into_iter()
        .find(|&c| dom.is_html_element(c, "body") || dom.is_html_element(c, "frameset"))
}

/// Adds a listener ("add an event listener").
#[allow(clippy::too_many_arguments)]
pub fn add_listener(
    vm: &mut Vm,
    target: ObjRef,
    type_: String,
    callback: Value,
    capture: bool,
    passive: Option<bool>,
    once: bool,
    signal: Option<ObjRef>,
) -> JsResult<()> {
    if let Some(s) = signal
        && signal_aborted(vm, s)
    {
        return Ok(());
    }
    if callback.is_nullish() {
        return Ok(());
    }
    let Some(d) = target_data_mut(vm, target) else {
        return Ok(());
    };
    if d.listeners.iter().any(|l| {
        l.type_ == type_
            && l.capture == capture
            && oxide_js::vm::conv::same_value(&l.callback, &callback)
    }) {
        return Ok(());
    }
    let l = Rc::new(Listener {
        type_,
        callback,
        capture,
        passive: passive.unwrap_or(false),
        once,
        removed: Cell::new(false),
    });
    d.listeners.push(l.clone());
    let node = d.node;
    note_listening(vm, node);
    note_wheel_blocker(vm, target, node, &l.type_, l.passive);
    crate::gamepad::listener_added(vm, &l.type_);
    if let Some(s) = signal
        && let Some(sd) = target_data_mut(vm, s)
    {
        sd.abort_algorithms.push((Value::Object(target), l));
    }
    Ok(())
}

fn remove_listener_rc(vm: &mut Vm, target: ObjRef, l: &Rc<Listener>) {
    if let Some(d) = target_data_mut(vm, target) {
        l.removed.set(true);
        d.listeners.retain(|x| !Rc::ptr_eq(x, l));
    }
}

impl EventTargetMethods for Imp {
    fn constructor(vm: &mut Vm, proto: ObjRef) -> JsResult<ObjRef> {
        let mut hd = HostData::new(&EVENT_TARGET_CLASS);
        hd.payload = Some(Box::new(EventTargetData::default()));
        Ok(vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(hd))))
    }

    fn add_event_listener(
        vm: &mut Vm,
        this: ObjRef,
        type_: String,
        callback: Value,
        options: unions::AddEventListenerOptionsOrBoolean,
    ) -> JsResult<()> {
        let (capture, passive, once, signal) = match options {
            unions::AddEventListenerOptionsOrBoolean::Boolean(b) => (b, None, false, None),
            unions::AddEventListenerOptionsOrBoolean::AddEventListenerOptions(o) => {
                (o.capture, o.passive, o.once, o.signal)
            }
        };
        let passive = passive.or_else(|| default_passive(vm, this, &type_).then_some(true));
        add_listener(vm, this, type_, callback, capture, passive, once, signal)
    }

    fn remove_event_listener(
        vm: &mut Vm,
        this: ObjRef,
        type_: String,
        callback: Value,
        options: unions::EventListenerOptionsOrBoolean,
    ) -> JsResult<()> {
        let capture = match options {
            unions::EventListenerOptionsOrBoolean::Boolean(b) => b,
            unions::EventListenerOptionsOrBoolean::EventListenerOptions(o) => o.capture,
        };
        if let Some(d) = target_data_mut(vm, this) {
            d.listeners.retain(|l| {
                let hit = l.type_ == type_
                    && l.capture == capture
                    && !l.callback.is_nullish()
                    && oxide_js::vm::conv::same_value(&l.callback, &callback);
                if hit {
                    l.removed.set(true);
                }
                !hit
            });
        }
        Ok(())
    }

    fn dispatch_event(vm: &mut Vm, this: ObjRef, event: ObjRef) -> JsResult<bool> {
        let ok = event_data(vm, event).map(|d| (d.dispatching, d.initialized));
        match ok {
            Some((false, true)) => {}
            Some(_) => {
                return Err(rt::dom_exception(
                    vm,
                    "InvalidStateError",
                    "The event is already being dispatched or was not initialized.",
                ));
            }
            None => return Err(vm.type_error("parameter 1 is not of type 'Event'.")),
        }
        if let Some(d) = event_data_mut(vm, event) {
            d.is_trusted = false;
        }
        dispatch(vm, this, event)
    }
}

/// The event path: `target` and its ancestors' wrappers (plus the Window
/// for a document in the window).
fn event_path(vm: &mut Vm, target: ObjRef, event_type: &str) -> Vec<ObjRef> {
    let mut path = vec![target];
    let Some(node) = rt::wrap::node_of_value(vm, &Value::Object(target)) else {
        return path;
    };
    let env = env(vm);
    let (ancestors, root) = {
        let dom = env.dom.borrow();
        if !dom.contains(node) {
            return path;
        }
        let a: Vec<NodeId> = dom.ancestors(node).collect();
        let root = a.last().copied().unwrap_or(node);
        (a, root)
    };
    let window = crate::frames::window_ids_for_document(&env, root).map(|(_, g)| g);
    for a in ancestors {
        let w = rt::wrap_node(vm, a);
        vm.root(&Value::Object(w));
        path.push(w);
    }
    if event_type != "load"
        && let Some(g) = window
    {
        path.push(g);
    }
    path
}

/// Sets the composed flag.
pub fn set_composed(vm: &mut Vm, e: ObjRef) {
    if let Some(d) = event_data_mut(vm, e) {
        d.composed = true;
    }
}

/// The "dispatch" algorithm. Returns false if the event was canceled.
/// Trusted input events are timed for Event Timing (see
/// `crate::timeline::event_dispatched`).
pub fn dispatch(vm: &mut Vm, target: ObjRef, event: ObjRef) -> JsResult<bool> {
    let timed = event_data(vm, event).and_then(|d| {
        (d.is_trusted && crate::timeline::EVENT_TYPES.contains(&d.type_.as_str()))
            .then(|| (d.type_.clone(), d.time_stamp, d.cancelable))
    });
    let Some((type_, start, cancelable)) = timed else {
        return dispatch_untimed(vm, target, event);
    };
    let Some(node) = rt::wrap::node_of_value(vm, &Value::Object(target)) else {
        return dispatch_untimed(vm, target, event);
    };
    let key = if type_.starts_with("key") {
        let k = PropertyKey::from_static("key");
        match vm.get(event, &k, &Value::Object(event)) {
            Ok(Value::String(s)) => Some(s.to_rust_string()),
            _ => None,
        }
    } else {
        None
    };
    let processing_start = now(vm);
    let r = dispatch_untimed(vm, target, event);
    let processing_end = now(vm);
    crate::timeline::event_dispatched(
        vm,
        node,
        &type_,
        key,
        start,
        processing_start,
        processing_end,
        cancelable,
    );
    r
}

/// [`dispatch`] without Event Timing.
fn dispatch_untimed(vm: &mut Vm, target: ObjRef, event: ObjRef) -> JsResult<bool> {
    crate::rt::stats::hit("event:dispatch");
    vm.root(&Value::Object(target));
    vm.root(&Value::Object(event));
    let type_ = match event_data_mut(vm, event) {
        Some(d) => {
            d.dispatching = true;
            d.target = Value::Object(target);
            d.type_.clone()
        }
        None => return Ok(true),
    };
    let bubbles = event_data(vm, event).is_some_and(|d| d.bubbles);
    let composed = event_data(vm, event).is_some_and(|d| d.composed);
    let related = event_data(vm, event)
        .map(|d| d.related_target.clone())
        .unwrap_or_default();
    let shadow = crate::dom::node::with_dom(vm, |d| d.has_shadow_roots());
    let target_node = rt::wrap::node_of_value(vm, &Value::Object(target));
    let retargeted = if shadow {
        crate::dom::shadow::retarget_value(vm, &related, target_node)
    } else {
        related.clone()
    };
    // Dispatch is skipped when the target is its own (retargeted) related
    // target, unless the event's relatedTarget is the target itself.
    let same_object = |a: &Value, b: ObjRef| matches!(a, Value::Object(o) if *o == b);
    let skip = same_object(&retargeted, target) && !same_object(&related, target);
    let items: Vec<crate::dom::shadow::PathItem> = if skip {
        Vec::new()
    } else if shadow {
        crate::dom::shadow::event_path(vm, target, &type_, composed, &related)
    } else {
        event_path(vm, target, &type_)
            .into_iter()
            .enumerate()
            .map(|(i, o)| crate::dom::shadow::PathItem {
                item: o,
                target: (i == 0).then_some(o),
                root_closed: false,
                slot_closed: false,
                related: related.clone(),
            })
            .collect()
    };
    let path: Vec<ObjRef> = items.iter().map(|i| i.item).collect();
    // The shadow-adjusted target in effect at each path index.
    let mut targets: Vec<ObjRef> = Vec::with_capacity(items.len());
    let mut last_target = target;
    for i in &items {
        if let Some(t) = i.target {
            last_target = t;
        }
        targets.push(last_target);
    }
    if let Some(d) = event_data_mut(vm, event) {
        d.path = path.iter().map(|o| Value::Object(*o)).collect();
        d.path_flags = items
            .iter()
            .map(|i| (i.root_closed, i.slot_closed))
            .collect();
    }
    // Activation behavior for `click` mouse events.
    let is_activation = type_ == "click"
        && vm
            .host_data(event)
            .is_some_and(|h| h.class.is_a(&crate::generated::MOUSE_EVENT_CLASS));
    let mut activation: Option<(NodeId, crate::dom::html::activation::Saved)> = None;
    if is_activation {
        for (i, o) in path.iter().enumerate() {
            if i > 0 && !bubbles {
                break;
            }
            if let Some(n) = rt::wrap::node_of_value(vm, &Value::Object(*o))
                && crate::dom::html::activation::has_activation_behavior(vm, n)
            {
                let mut saved = crate::dom::html::activation::pre_activate(vm, n);
                if event_data(vm, event).is_some_and(|d| d.is_trusted) {
                    crate::dom::html::activation::embedder_follows_links(&mut saved);
                }
                activation = Some((n, saved));
                break;
            }
        }
    }
    // "clearTargets" is decided before any listener runs.
    let clear_targets = skip
        || items
            .iter()
            .rev()
            .find(|i| i.target.is_some())
            .is_some_and(|i| {
                crate::dom::shadow::in_shadow_tree(vm, &Value::Object(i.target.unwrap_or(target)))
                    || crate::dom::shadow::in_shadow_tree(vm, &i.related)
            });
    let set_target = |vm: &mut Vm, i: usize| {
        let rel = items[i].related.clone();
        if let Some(d) = event_data_mut(vm, event) {
            d.target = Value::Object(targets[i]);
            d.set_related_target(rel);
        }
    };
    let mut result = Ok(());
    for (i, &item) in path.iter().enumerate().rev() {
        let phase = if items[i].target.is_some() { 2 } else { 1 };
        set_target(vm, i);
        if let Err(e) = invoke(vm, item, event, &type_, phase, true) {
            result = Err(e);
            break;
        }
    }
    if result.is_ok() {
        for (i, &item) in path.iter().enumerate() {
            let phase = if items[i].target.is_some() {
                2
            } else if bubbles {
                3
            } else {
                continue;
            };
            set_target(vm, i);
            if let Err(e) = invoke(vm, item, event, &type_, phase, false) {
                result = Err(e);
                break;
            }
        }
    }
    let canceled = match event_data_mut(vm, event) {
        Some(d) => {
            d.phase = 0;
            d.current_target = Value::Null;
            d.path.clear();
            d.path_flags.clear();
            if clear_targets {
                d.target = Value::Null;
                d.set_related_target(Value::Null);
            }
            d.dispatching = false;
            d.stop_propagation = false;
            d.stop_immediate = false;
            d.canceled
        }
        None => false,
    };
    result?;
    if let Some((n, saved)) = activation {
        if canceled {
            crate::dom::html::activation::cancel(vm, n, saved);
        } else {
            let t = rt::wrap::node_of_value(vm, &Value::Object(target));
            crate::dom::html::activation::activate_with_target(vm, n, t, saved)?;
        }
    }
    Ok(!canceled)
}

/// "Inner invoke" at one path item. `type_` is the event's type, which
/// cannot change while it is dispatched (`initEvent` does nothing then).
fn invoke(
    vm: &mut Vm,
    item: ObjRef,
    event: ObjRef,
    type_: &str,
    phase: u16,
    capturing: bool,
) -> JsResult<()> {
    crate::rt::stats::hit("event:invoke");
    let stopped = event_data(vm, event).is_none_or(|d| d.stop_propagation);
    if stopped {
        return Ok(());
    }
    match event_data_mut(vm, event) {
        Some(d) => {
            d.phase = phase;
            d.current_target = Value::Object(item);
        }
        None => return Ok(()),
    }
    ensure_content_handler(vm, item, type_);
    // The snapshot of the listener list keeps only the listeners of this
    // type and phase: type and capture never change, listeners added
    // during the dispatch are not in the snapshot either way, and removal
    // is seen through the shared flag. (A target such as React's root
    // has a listener for every event type; copying them all, with a
    // reference count each, was most of an invoke.)
    let listeners: Vec<Rc<Listener>> = match target_data(vm, item) {
        Some(d) => d
            .listeners
            .iter()
            .filter(|l| l.capture == capturing && l.type_ == type_)
            .cloned()
            .collect(),
        None => return Ok(()),
    };
    for l in listeners {
        if l.removed.get() {
            continue;
        }
        if l.once {
            remove_listener_rc(vm, item, &l);
        }
        vm.root(&l.callback);
        if l.passive
            && let Some(d) = event_data_mut(vm, event)
        {
            d.in_passive = true;
        }
        let r = call_listener(vm, item, event, &l, type_);
        if let Some(d) = event_data_mut(vm, event) {
            d.in_passive = false;
        }
        if let Err(t) = r {
            report_exception(vm, t)?;
        }
        if event_data(vm, event).is_none_or(|d| d.stop_immediate) {
            break;
        }
    }
    Ok(())
}

fn call_listener(
    vm: &mut Vm,
    item: ObjRef,
    event: ObjRef,
    l: &Listener,
    type_: &str,
) -> JsResult<()> {
    let env = env(vm);
    let saved_event = crate::dom::window::swap_current_event(vm, Value::Object(event));
    let r = (|| -> JsResult<()> {
        if l.callback.is_nullish() {
            // The event handler listener.
            let handler = get_event_handler(vm, item, type_);
            if !vm.is_callable(&handler) {
                return Ok(());
            }
            let is_error_event = type_ == "error"
                && crate::frames::window_for_global(&env, item).is_some()
                && vm
                    .host_data(event)
                    .is_some_and(|h| h.class.is_a(&ERROR_EVENT_CLASS));
            let ret = if is_error_event {
                let get = |vm: &mut Vm, k: &str| {
                    event_data(vm, event)
                        .and_then(|d| {
                            d.fields
                                .iter()
                                .find(|(n, _)| n == k)
                                .map(|(_, v)| v.clone())
                        })
                        .unwrap_or(Value::Undefined)
                };
                let args = [
                    get(vm, "message"),
                    get(vm, "filename"),
                    get(vm, "lineno"),
                    get(vm, "colno"),
                    get(vm, "error"),
                ];
                let r = vm.call(&handler, Value::Object(item), &args)?;
                if r.to_boolean() && matches!(r, Value::Bool(true)) {
                    cancel(vm, event);
                }
                return Ok(());
            } else {
                vm.call(&handler, Value::Object(item), &[Value::Object(event)])?
            };
            let before_unload = type_ == "beforeunload"
                && vm
                    .host_data(event)
                    .is_some_and(|h| h.class.is_a(&crate::generated::BEFORE_UNLOAD_EVENT_CLASS));
            if before_unload {
                // `OnBeforeUnloadEventHandler`: what it returns is the
                // message (browsers show their own).
                if !ret.is_nullish() {
                    cancel(vm, event);
                    if !before_unload_value(vm, event) {
                        let text = vm.to_string(&ret)?.to_rust_string();
                        set_field(vm, event, "returnValue", Value::str(&text));
                    }
                }
            } else if matches!(ret, Value::Bool(false)) {
                cancel(vm, event);
            }
            return Ok(());
        }
        if vm.is_callable(&l.callback) {
            vm.call(&l.callback, Value::Object(item), &[Value::Object(event)])?;
        } else {
            let f = vm.get_v(&l.callback, &PropertyKey::from_static("handleEvent"))?;
            if !vm.is_callable(&f) {
                return Err(vm.type_error("The listener's handleEvent is not callable."));
            }
            vm.call(&f, l.callback.clone(), &[Value::Object(event)])?;
        }
        Ok(())
    })();
    crate::dom::window::swap_current_event(vm, saved_event);
    r
}

/// Whether the `BeforeUnloadEvent` has a `returnValue`.
pub(crate) fn before_unload_value(vm: &Vm, event: ObjRef) -> bool {
    event_data(vm, event)
        .and_then(|d| d.fields.iter().find(|(n, _)| n == "returnValue"))
        .is_some_and(|(_, v)| v.to_boolean())
}

fn cancel(vm: &mut Vm, event: ObjRef) {
    if let Some(d) = event_data_mut(vm, event)
        && d.cancelable
        && !d.in_passive
    {
        d.canceled = true;
    }
}

/// "Report the exception": fires `error` at the window; logs it if not
/// handled. Uncatchable halts propagate.
pub fn report_exception(vm: &mut Vm, t: Throw) -> JsResult<()> {
    let v = match t {
        Throw::Halt(h) => return Err(Throw::Halt(h)),
        Throw::Value(v) => v,
    };
    vm.root(&v);
    let saved = vm.steps_left;
    let message = describe(vm, &v);
    let frames = vm.thrown_value_frames(&v);
    let (filename, lineno, colno) = top_frame_location(vm, &v);
    let env = env(vm);
    let Some(global) = crate::frames::current_window(vm)
        .map(|w| w.global)
        .or(env.global.get())
    else {
        env.state.borrow_mut().reported_errors.push(message);
        return Ok(());
    };
    thread_local! {
        static REPORTING: Cell<u32> = const { Cell::new(0) };
    }
    if REPORTING.with(Cell::get) > 4 {
        env.state.borrow_mut().reported_errors.push(message);
        return Ok(());
    }
    REPORTING.with(|r| r.set(r.get() + 1));
    let proto = rt::interface_proto(vm, &ERROR_EVENT_SPEC);
    let e = new_event_object(vm, &ERROR_EVENT_CLASS, proto, "error", false, true);
    if let Some(d) = event_data_mut(vm, e) {
        d.is_trusted = true;
        d.fields = vec![
            ("message".into(), Value::str(&message)),
            ("filename".into(), Value::str(&filename)),
            ("lineno".into(), Value::Number(f64::from(lineno))),
            ("colno".into(), Value::Number(f64::from(colno))),
            ("error".into(), v.clone()),
        ];
    }
    let r = dispatch(vm, global, e);
    REPORTING.with(|r| r.set(r.get() - 1));
    let not_handled = matches!(r, Ok(true));
    // A dedicated worker reports unhandled errors to its `Worker` object.
    if not_handled && !crate::workers::forward_uncaught(vm, &message, &filename, lineno, colno) {
        env.state
            .borrow_mut()
            .reported_errors
            .push(format!("Uncaught {message}"));
        crate::inspector::exception_thrown(vm, &v, "Uncaught");
        crate::inspector::in_console_call(vm, || {
            crate::dom::window::console_message(
                vm,
                "error",
                &format!("Uncaught {message}{frames}"),
            );
        });
    }
    let _ = saved;
    r.map(drop)
}

/// Reports an error that has a message but no exception object (HTML
/// "report an exception" for errors the platform raises, such as the
/// ResizeObserver loop error): fires a trusted `error` event (`error`
/// `null`) at the current window and, unless it is cancelled, logs the
/// message to the console.
pub(crate) fn report_error_message(vm: &mut Vm, message: &str) -> JsResult<()> {
    let env = env(vm);
    let Some(global) = crate::frames::current_window(vm)
        .map(|w| w.global)
        .or(env.global.get())
    else {
        return Ok(());
    };
    let proto = rt::interface_proto(vm, &ERROR_EVENT_SPEC);
    let e = new_event_object(vm, &ERROR_EVENT_CLASS, proto, "error", false, true);
    if let Some(d) = event_data_mut(vm, e) {
        d.is_trusted = true;
        d.fields = vec![
            ("message".into(), Value::str(message)),
            ("filename".into(), Value::str("")),
            ("lineno".into(), Value::Number(0.0)),
            ("colno".into(), Value::Number(0.0)),
            ("error".into(), Value::Null),
        ];
    }
    if matches!(dispatch(vm, global, e), Ok(true)) {
        env.state
            .borrow_mut()
            .reported_errors
            .push(message.to_owned());
        crate::dom::window::console_message(vm, "error", message);
    }
    Ok(())
}

/// Script URL, line and column where thrown value `v` was created (error
/// objects) or thrown.
pub(crate) fn top_frame_location(vm: &Vm, v: &Value) -> (String, u32, u32) {
    let st = match v {
        Value::Object(o) if matches!(vm.obj_for_kind(*o).kind, ObjectKind::Error(_)) => {
            vm.error_stack_frames(*o)
        }
        _ => vm.last_throw_stack.as_deref(),
    };
    // The innermost frame of page script (frames of the bindings' own
    // preludes, e.g. `importScripts()`, are skipped).
    let frame = st.and_then(|s| {
        s.frames
            .iter()
            .find(|f| {
                !f.path
                    .as_deref()
                    .is_some_and(|p| p.starts_with("rustomium:"))
            })
            .or_else(|| s.frames.first())
    });
    match frame {
        Some(f) => {
            let (l, c) = f.line_col();
            (f.path.as_deref().unwrap_or("").to_owned(), l, c)
        }
        None => (String::new(), 0, 0),
    }
}

/// A short description of a thrown value (`TypeError: msg`).
pub fn describe(vm: &mut Vm, v: &Value) -> String {
    let saved = vm.steps_left;
    if vm.steps_left != u64::MAX {
        vm.steps_left = vm.steps_left.max(10_000);
    }
    let s = match v {
        Value::Object(_) => {
            let name = vm
                .get_v(v, &PropertyKey::from_static("name"))
                .ok()
                .and_then(|n| vm.to_string(&n).ok())
                .map(|s| s.to_rust_string())
                .unwrap_or_default();
            let msg = vm
                .get_v(v, &PropertyKey::from_static("message"))
                .ok()
                .and_then(|n| vm.to_string(&n).ok())
                .map(|s| s.to_rust_string())
                .unwrap_or_default();
            if name.is_empty() {
                msg
            } else {
                format!("{name}: {msg}")
            }
        }
        other => vm
            .to_string(other)
            .map(|s| s.to_rust_string())
            .unwrap_or_default(),
    };
    vm.steps_left = saved;
    s
}

/// `Event` constructor helper.
fn init_from_dict(vm: &mut Vm, e: ObjRef, init: &dicts::EventInit) {
    if let Some(d) = event_data_mut(vm, e) {
        d.bubbles = init.bubbles;
        d.cancelable = init.cancelable;
        d.composed = init.composed;
    }
}

impl EventMethods for Imp {
    fn constructor(
        vm: &mut Vm,
        proto: ObjRef,
        type_: String,
        event_init_dict: dicts::EventInit,
    ) -> JsResult<ObjRef> {
        let e = new_event_object(vm, &EVENT_CLASS, proto, &type_, false, false);
        init_from_dict(vm, e, &event_init_dict);
        Ok(e)
    }
    fn type_(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        Ok(event_data(vm, this)
            .map(|d| d.type_.clone())
            .unwrap_or_default())
    }
    fn target(vm: &mut Vm, this: ObjRef) -> JsResult<Option<ObjRef>> {
        Ok(event_data(vm, this).and_then(|d| d.target.as_object()))
    }
    fn src_element(vm: &mut Vm, this: ObjRef) -> JsResult<Option<ObjRef>> {
        <Imp as EventMethods>::target(vm, this)
    }
    fn current_target(vm: &mut Vm, this: ObjRef) -> JsResult<Option<ObjRef>> {
        Ok(event_data(vm, this).and_then(|d| d.current_target.as_object()))
    }
    fn event_phase(vm: &mut Vm, this: ObjRef) -> JsResult<u16> {
        Ok(event_data(vm, this).map_or(0, |d| d.phase))
    }
    fn cancel_bubble(vm: &mut Vm, this: ObjRef) -> JsResult<bool> {
        Ok(event_data(vm, this).is_some_and(|d| d.stop_propagation))
    }
    fn set_cancel_bubble(vm: &mut Vm, this: ObjRef, value: bool) -> JsResult<()> {
        if value && let Some(d) = event_data_mut(vm, this) {
            d.stop_propagation = true;
        }
        Ok(())
    }
    fn bubbles(vm: &mut Vm, this: ObjRef) -> JsResult<bool> {
        Ok(event_data(vm, this).is_some_and(|d| d.bubbles))
    }
    fn cancelable(vm: &mut Vm, this: ObjRef) -> JsResult<bool> {
        Ok(event_data(vm, this).is_some_and(|d| d.cancelable))
    }
    fn return_value(vm: &mut Vm, this: ObjRef) -> JsResult<bool> {
        Ok(!event_data(vm, this).is_some_and(|d| d.canceled))
    }
    fn set_return_value(vm: &mut Vm, this: ObjRef, value: bool) -> JsResult<()> {
        if !value {
            cancel(vm, this);
        }
        Ok(())
    }
    fn default_prevented(vm: &mut Vm, this: ObjRef) -> JsResult<bool> {
        Ok(event_data(vm, this).is_some_and(|d| d.canceled))
    }
    fn composed(vm: &mut Vm, this: ObjRef) -> JsResult<bool> {
        Ok(event_data(vm, this).is_some_and(|d| d.composed))
    }
    fn is_trusted(vm: &mut Vm, this: ObjRef) -> JsResult<bool> {
        Ok(event_data(vm, this).is_some_and(|d| d.is_trusted))
    }
    fn time_stamp(vm: &mut Vm, this: ObjRef) -> JsResult<f64> {
        Ok(event_data(vm, this).map_or(0.0, |d| d.time_stamp))
    }
    fn composed_path(vm: &mut Vm, this: ObjRef) -> JsResult<Vec<ObjRef>> {
        Ok(event_data(vm, this)
            .map(|d| crate::dom::shadow::composed_path(&d.path, &d.path_flags, &d.current_target))
            .unwrap_or_default())
    }
    fn stop_propagation(vm: &mut Vm, this: ObjRef) -> JsResult<()> {
        if let Some(d) = event_data_mut(vm, this) {
            d.stop_propagation = true;
        }
        Ok(())
    }
    fn stop_immediate_propagation(vm: &mut Vm, this: ObjRef) -> JsResult<()> {
        if let Some(d) = event_data_mut(vm, this) {
            d.stop_propagation = true;
            d.stop_immediate = true;
        }
        Ok(())
    }
    fn prevent_default(vm: &mut Vm, this: ObjRef) -> JsResult<()> {
        cancel(vm, this);
        Ok(())
    }
    fn init_event(
        vm: &mut Vm,
        this: ObjRef,
        type_: String,
        bubbles: bool,
        cancelable: bool,
    ) -> JsResult<()> {
        init_event(vm, this, type_, bubbles, cancelable);
        Ok(())
    }
}

/// `initEvent()` (no-op while dispatching).
pub fn init_event(vm: &mut Vm, this: ObjRef, type_: String, bubbles: bool, cancelable: bool) {
    if let Some(d) = event_data_mut(vm, this) {
        if d.dispatching {
            return;
        }
        d.initialized = true;
        d.stop_propagation = false;
        d.stop_immediate = false;
        d.canceled = false;
        d.is_trusted = false;
        d.target = Value::Null;
        d.type_ = type_;
        d.bubbles = bubbles;
        d.cancelable = cancelable;
    }
}

/// Sets a stored field (for `init*Event()` methods).
pub fn set_field(vm: &mut Vm, this: ObjRef, name: &str, v: Value) {
    if let Some(d) = event_data_mut(vm, this) {
        if d.dispatching {
            return;
        }
        match d.fields.iter_mut().find(|(n, _)| n == name) {
            Some(f) => f.1 = v,
            None => d.fields.push((name.to_owned(), v)),
        }
    }
}

/// Whether the event is being dispatched.
pub fn is_dispatching(vm: &Vm, this: ObjRef) -> bool {
    event_data(vm, this).is_some_and(|d| d.dispatching)
}

/// Creates an uninitialized event for `document.createEvent()`.
pub fn create_uninitialized(vm: &mut Vm, spec: &'static rt::InterfaceSpec) -> ObjRef {
    let proto = rt::interface_proto(vm, spec);
    let e = new_event_object(vm, spec.class, proto, "", false, false);
    if let Some(d) = event_data_mut(vm, e) {
        d.initialized = false;
    }
    e
}

impl CustomEventMethods for Imp {
    fn constructor(
        vm: &mut Vm,
        proto: ObjRef,
        type_: String,
        event_init_dict: dicts::CustomEventInit,
    ) -> JsResult<ObjRef> {
        let e = new_event_object(vm, &CUSTOM_EVENT_CLASS, proto, &type_, false, false);
        if let Some(d) = event_data_mut(vm, e) {
            d.bubbles = event_init_dict.bubbles;
            d.cancelable = event_init_dict.cancelable;
            d.composed = event_init_dict.composed;
            d.fields.push(("detail".into(), event_init_dict.detail));
        }
        Ok(e)
    }
    fn detail(vm: &mut Vm, this: ObjRef) -> JsResult<Value> {
        let v = stored::<Value>(vm, this, "detail")?;
        Ok(if v.is_undefined() { Value::Null } else { v })
    }
    fn init_custom_event(
        vm: &mut Vm,
        this: ObjRef,
        type_: String,
        bubbles: bool,
        cancelable: bool,
        detail: Value,
    ) -> JsResult<()> {
        if is_dispatching(vm, this) {
            return Ok(());
        }
        init_event(vm, this, type_, bubbles, cancelable);
        set_field(vm, this, "detail", detail);
        Ok(())
    }
}

// ------------------------------------------------------------ UI Events

/// Sets the `UIEvent` fields of `initUIEvent()` / `initMouseEvent()`.
fn init_ui(vm: &mut Vm, this: ObjRef, view: Option<ObjRef>, detail: i32) {
    set_field(vm, this, "view", view.map_or(Value::Null, Value::Object));
    set_field(vm, this, "detail", Value::Number(f64::from(detail)));
}

impl crate::generated::UIEventMethods for Imp {
    fn init_ui_event(
        vm: &mut Vm,
        this: ObjRef,
        type_arg: String,
        bubbles_arg: bool,
        cancelable_arg: bool,
        view_arg: Option<ObjRef>,
        detail_arg: i32,
    ) -> JsResult<()> {
        if is_dispatching(vm, this) {
            return Ok(());
        }
        init_event(vm, this, type_arg, bubbles_arg, cancelable_arg);
        init_ui(vm, this, view_arg, detail_arg);
        Ok(())
    }
}

impl crate::generated::MouseEventMethods for Imp {
    fn init_mouse_event(
        vm: &mut Vm,
        this: ObjRef,
        type_arg: String,
        bubbles_arg: bool,
        cancelable_arg: bool,
        view_arg: Option<ObjRef>,
        detail_arg: i32,
        screen_x_arg: i32,
        screen_y_arg: i32,
        client_x_arg: i32,
        client_y_arg: i32,
        ctrl_key_arg: bool,
        alt_key_arg: bool,
        shift_key_arg: bool,
        meta_key_arg: bool,
        button_arg: i16,
        related_target_arg: Option<ObjRef>,
    ) -> JsResult<()> {
        if is_dispatching(vm, this) {
            return Ok(());
        }
        init_event(vm, this, type_arg, bubbles_arg, cancelable_arg);
        init_ui(vm, this, view_arg, detail_arg);
        let n = |v: i32| Value::Number(f64::from(v));
        set_field(vm, this, "screenX", n(screen_x_arg));
        set_field(vm, this, "screenY", n(screen_y_arg));
        set_field(vm, this, "clientX", n(client_x_arg));
        set_field(vm, this, "clientY", n(client_y_arg));
        set_field(vm, this, "ctrlKey", Value::Bool(ctrl_key_arg));
        set_field(vm, this, "altKey", Value::Bool(alt_key_arg));
        set_field(vm, this, "shiftKey", Value::Bool(shift_key_arg));
        set_field(vm, this, "metaKey", Value::Bool(meta_key_arg));
        set_field(vm, this, "button", n(i32::from(button_arg)));
        let related = related_target_arg.map_or(Value::Null, Value::Object);
        set_field(vm, this, "relatedTarget", related.clone());
        if let Some(d) = event_data_mut(vm, this) {
            d.set_related_target(related);
        }
        Ok(())
    }
    fn get_modifier_state(vm: &mut Vm, this: ObjRef, key_arg: String) -> JsResult<bool> {
        Ok(modifier_state(vm, this, &key_arg))
    }
}

/// A stored boolean field (`false` when absent).
fn field_bool(vm: &Vm, this: ObjRef, name: &str) -> bool {
    event_data(vm, this).is_some_and(|d| {
        d.fields
            .iter()
            .find(|(n, _)| n == name)
            .is_some_and(|(_, v)| v.to_boolean())
    })
}

/// `getModifierState(key)` of keyboard and mouse events
/// (<https://w3c.github.io/uievents/#dom-keyboardevent-getmodifierstate>):
/// the `*Key` attributes and the `modifier*` members of the init dictionary.
fn modifier_state(vm: &Vm, this: ObjRef, key: &str) -> bool {
    let field = match key {
        "Control" => "ctrlKey",
        "Shift" => "shiftKey",
        "Alt" => "altKey",
        "Meta" => "metaKey",
        "AltGraph" => "modifierAltGraph",
        "CapsLock" => "modifierCapsLock",
        "Fn" => "modifierFn",
        "FnLock" => "modifierFnLock",
        "Hyper" => "modifierHyper",
        "NumLock" => "modifierNumLock",
        "ScrollLock" => "modifierScrollLock",
        "Super" => "modifierSuper",
        "Symbol" => "modifierSymbol",
        "SymbolLock" => "modifierSymbolLock",
        _ => return false,
    };
    field_bool(vm, this, field)
}

impl crate::generated::KeyboardEventMethods for Imp {
    fn get_modifier_state(vm: &mut Vm, this: ObjRef, key_arg: String) -> JsResult<bool> {
        Ok(modifier_state(vm, this, &key_arg))
    }
    fn init_keyboard_event(
        vm: &mut Vm,
        this: ObjRef,
        type_arg: String,
        bubbles_arg: bool,
        cancelable_arg: bool,
        view_arg: Option<ObjRef>,
        key_arg: String,
        location_arg: u32,
        ctrl_key: bool,
        alt_key: bool,
        shift_key: bool,
        meta_key: bool,
    ) -> JsResult<()> {
        if is_dispatching(vm, this) {
            return Ok(());
        }
        init_event(vm, this, type_arg, bubbles_arg, cancelable_arg);
        init_ui(vm, this, view_arg, 0);
        set_field(vm, this, "key", Value::str(&key_arg));
        set_field(vm, this, "location", Value::Number(f64::from(location_arg)));
        set_field(vm, this, "ctrlKey", Value::Bool(ctrl_key));
        set_field(vm, this, "altKey", Value::Bool(alt_key));
        set_field(vm, this, "shiftKey", Value::Bool(shift_key));
        set_field(vm, this, "metaKey", Value::Bool(meta_key));
        Ok(())
    }
}

impl crate::generated::CompositionEventMethods for Imp {
    fn init_composition_event(
        vm: &mut Vm,
        this: ObjRef,
        type_arg: String,
        bubbles_arg: bool,
        cancelable_arg: bool,
        view_arg: Option<ObjRef>,
        data_arg: String,
    ) -> JsResult<()> {
        if is_dispatching(vm, this) {
            return Ok(());
        }
        init_event(vm, this, type_arg, bubbles_arg, cancelable_arg);
        init_ui(vm, this, view_arg, 0);
        set_field(vm, this, "data", Value::str(&data_arg));
        Ok(())
    }
}

impl crate::generated::BeforeUnloadEventMethods for Imp {
    fn return_value(vm: &mut Vm, this: ObjRef) -> JsResult<String> {
        stored::<String>(vm, this, "returnValue")
    }
    fn set_return_value(vm: &mut Vm, this: ObjRef, value: String) -> JsResult<()> {
        set_field(vm, this, "returnValue", Value::str(&value));
        Ok(())
    }
}

// ------------------------------------------------------------ AbortSignal

fn signal_aborted(vm: &Vm, s: ObjRef) -> bool {
    vm.host_data(s)
        .is_some_and(|h| matches!(h.slots.first(), Some(Value::Bool(true))))
}

/// Creates a new (not aborted) AbortSignal.
pub fn new_signal(vm: &mut Vm) -> ObjRef {
    let proto = rt::interface_proto(vm, &ABORT_SIGNAL_SPEC);
    let mut hd = HostData::new(&ABORT_SIGNAL_CLASS);
    hd.payload = Some(Box::new(EventTargetData::default()));
    hd.slots = vec![Value::Bool(false), Value::Undefined];
    vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(hd)))
}

fn abort_reason(vm: &mut Vm, reason: Value) -> Value {
    if reason.is_undefined() {
        rt::make_dom_exception(vm, "AbortError", "signal is aborted without reason")
    } else {
        reason
    }
}

/// "Signal abort".
pub fn signal_abort(vm: &mut Vm, s: ObjRef, reason: Value) -> JsResult<()> {
    if signal_aborted(vm, s) {
        return Ok(());
    }
    let reason = abort_reason(vm, reason);
    vm.root(&reason);
    let (algorithms, steps) = match vm.host_data_mut(s) {
        Some(h) => {
            h.slots = vec![Value::Bool(true), reason];
            h.payload_mut::<EventTargetData>()
                .map(|d| {
                    let steps = std::mem::take(&mut d.abort_steps);
                    (std::mem::take(&mut d.abort_algorithms), steps)
                })
                .unwrap_or_default()
        }
        None => return Ok(()),
    };
    for (t, l) in algorithms {
        if let Some(t) = t.as_object() {
            remove_listener_rc(vm, t, &l);
        }
    }
    for f in &steps {
        vm.root(f);
    }
    let mut result = Ok(());
    for f in steps {
        // (What the first throws goes to the caller of `abort()`.)
        let r = vm.call(&f, Value::Undefined, &[]).map(drop);
        result = result.and(r);
    }
    let e = new_trusted_event(vm, "abort", false, false);
    dispatch(vm, s, e)?;
    result
}

/// `N.onAbort(signal, f)`: calls `f` when `signal` is aborted, before its
/// event ("add an algorithm").
pub(crate) fn n_on_abort(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(d) = abort_steps(vm, &c.arg(0)) {
        d.push(c.arg(1));
    }
    Ok(Value::Undefined)
}

/// `N.offAbort(signal, f)`: not any more.
pub(crate) fn n_off_abort(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let f = c.arg(1).as_object();
    if let Some(d) = abort_steps(vm, &c.arg(0)) {
        d.retain(|x| x.as_object() != f);
    }
    Ok(Value::Undefined)
}

fn abort_steps<'a>(vm: &'a mut Vm, signal: &Value) -> Option<&'a mut Vec<Value>> {
    let h = vm.host_data_mut(signal.as_object()?)?;
    Some(&mut h.payload_mut::<EventTargetData>()?.abort_steps)
}

impl AbortSignalMethods for Imp {
    fn aborted(vm: &mut Vm, this: ObjRef) -> JsResult<bool> {
        Ok(signal_aborted(vm, this))
    }
    fn reason(vm: &mut Vm, this: ObjRef) -> JsResult<Value> {
        Ok(vm
            .host_data(this)
            .and_then(|h| h.slots.get(1).cloned())
            .unwrap_or(Value::Undefined))
    }
    fn abort(vm: &mut Vm, reason: Value) -> JsResult<ObjRef> {
        let s = new_signal(vm);
        let reason = abort_reason(vm, reason);
        if let Some(h) = vm.host_data_mut(s) {
            h.slots = vec![Value::Bool(true), reason];
        }
        Ok(s)
    }
    fn timeout(vm: &mut Vm, milliseconds: u64) -> JsResult<ObjRef> {
        let s = new_signal(vm);
        let f = vm.new_native_with_slots(
            "abortTimeout",
            0,
            |vm: &mut Vm, c: &CallCtx<'_>| {
                if let Some(Value::Object(s)) = vm.native_slots(c.callee).first().cloned() {
                    let r = rt::make_dom_exception(vm, "TimeoutError", "signal timed out");
                    signal_abort(vm, s, r)?;
                }
                Ok(Value::Undefined)
            },
            false,
            vec![Value::Object(s)],
        );
        crate::dom::window::add_page_timer(
            vm,
            Value::Object(f),
            Vec::new(),
            milliseconds as f64,
            false,
        );
        Ok(s)
    }
    fn any(vm: &mut Vm, signals: Vec<ObjRef>) -> JsResult<ObjRef> {
        let s = new_signal(vm);
        for &x in &signals {
            if signal_aborted(vm, x) {
                let r = vm
                    .host_data(x)
                    .and_then(|h| h.slots.get(1).cloned())
                    .unwrap_or_default();
                if let Some(h) = vm.host_data_mut(s) {
                    h.slots = vec![Value::Bool(true), r];
                }
                return Ok(s);
            }
        }
        for x in signals {
            let f = vm.new_native_with_slots(
                "followSignal",
                0,
                |vm: &mut Vm, c: &CallCtx<'_>| {
                    let slots = vm.native_slots(c.callee).to_vec();
                    if let (Some(Value::Object(dep)), Some(Value::Object(src))) =
                        (slots.first(), slots.get(1))
                    {
                        let r = vm
                            .host_data(*src)
                            .and_then(|h| h.slots.get(1).cloned())
                            .unwrap_or_default();
                        signal_abort(vm, *dep, r)?;
                    }
                    Ok(Value::Undefined)
                },
                false,
                vec![Value::Object(s), Value::Object(x)],
            );
            add_listener(
                vm,
                x,
                "abort".into(),
                Value::Object(f),
                false,
                None,
                true,
                None,
            )?;
        }
        Ok(s)
    }
    fn throw_if_aborted(vm: &mut Vm, this: ObjRef) -> JsResult<()> {
        if signal_aborted(vm, this) {
            let r = vm
                .host_data(this)
                .and_then(|h| h.slots.get(1).cloned())
                .unwrap_or_default();
            return Err(Throw::Value(r));
        }
        Ok(())
    }
}

impl AbortControllerMethods for Imp {
    fn constructor(vm: &mut Vm, proto: ObjRef) -> JsResult<ObjRef> {
        let s = new_signal(vm);
        let mut hd = HostData::new(&crate::generated::ABORT_CONTROLLER_CLASS);
        hd.slots = vec![Value::Object(s)];
        Ok(vm.new_object_with(Some(proto), ObjectKind::Host(Box::new(hd))))
    }
    fn signal(vm: &mut Vm, this: ObjRef) -> JsResult<ObjRef> {
        match vm.host_data(this).and_then(|h| h.slots.first().cloned()) {
            Some(Value::Object(s)) => Ok(s),
            _ => Err(vm.type_error("Illegal invocation")),
        }
    }
    fn abort(vm: &mut Vm, this: ObjRef, reason: Value) -> JsResult<()> {
        let s = <Imp as AbortControllerMethods>::signal(vm, this)?;
        signal_abort(vm, s, reason)
    }
}

/// Fires a simple trusted event named `type_` at `target`.
/// Fires `pageshow` (a `PageTransitionEvent`, `persisted` false) at the
/// window `global` once its document has loaded.
pub fn fire_pageshow(vm: &mut Vm, global: ObjRef) -> JsResult<bool> {
    fire_page_transition(vm, global, "pageshow", false)
}

/// Fires `pageshow` or `pagehide` at `global`.
pub fn fire_page_transition(
    vm: &mut Vm,
    global: ObjRef,
    type_: &str,
    persisted: bool,
) -> JsResult<bool> {
    let proto = rt::interface_proto(vm, &crate::generated::PAGE_TRANSITION_EVENT_SPEC);
    let e = new_event_object(
        vm,
        &crate::generated::PAGE_TRANSITION_EVENT_CLASS,
        proto,
        type_,
        false,
        false,
    );
    set_field(vm, e, "persisted", Value::Bool(persisted));
    if let Some(d) = event_data_mut(vm, e) {
        d.is_trusted = true;
    }
    dispatch(vm, global, e)
}

pub fn fire_event(
    vm: &mut Vm,
    target: ObjRef,
    type_: &str,
    bubbles: bool,
    cancelable: bool,
) -> JsResult<bool> {
    let e = new_trusted_event(vm, type_, bubbles, cancelable);
    dispatch(vm, target, e)
}
