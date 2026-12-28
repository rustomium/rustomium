//! JavaScript ↔ DOM bindings (decision D-05, requirement ENG-005).
//!
//! # Design
//!
//! - **Generated glue.** `build.rs` runs `rustomium-webidl-codegen` over the
//!   vendored WebIDL (`resources/webidl/`) and includes the result as
//!   [`generated`]: per interface a `*Methods` trait (implemented by
//!   [`Imp`] in [`dom`]), native functions doing the WebIDL conversions, a
//!   host class and an [`rt::InterfaceSpec`] used by [`rt::install`].
//! - **Wrappers and GC.** A DOM node's JS wrapper is an `oxide-js` host
//!   object whose external id is the node's `NodeId`; the node's
//!   `Reflector` slot points back at the wrapper, giving `node === node`.
//!   [`rt::gc::DomGc`] traces from wrappers into the DOM (using
//!   `Dom::trace_node`) and back, so nodes live while reachable from JS and
//!   wrappers live while their node does. See [`rt::gc`].
//! - **State.** The DOM arena and event-loop data live in [`state::Env`],
//!   shared with natives through `Vm::embedder`; [`state::ScriptHooks`]
//!   lets the script runtime (`rustomium-script`) implement the parts that
//!   need the parser (`document.write`, dynamically inserted scripts).
//!
//! Entry point: [`install`].

#![forbid(unsafe_code)]

pub mod accessibility;
pub mod animations;
mod aria;
pub mod audioworklet;
pub mod bfcache;
pub mod browser;
pub mod canvas;
pub mod capture;
pub mod compat;
pub mod compression;
pub mod cookies;
pub mod credentials;
pub mod crypto;
pub mod csp;
mod cssom_rules;
pub mod cssom_style;
mod cssom_text;
pub mod desktop;
pub mod dom;
pub mod editing;
mod encoding;
pub mod eventsource;
pub mod fonts;
pub mod frames;
pub mod fs;
pub mod gamepad;
pub mod geolocation;
mod geometry;
pub mod host_bridge;
mod images;
pub mod inspector;
pub mod integrity;
mod javascript_url;
pub mod loadtiming;
pub mod locks;
pub mod media;
pub mod mediajobs;
pub mod mediasession;
pub mod navigation;
pub mod netstream;
mod observable;
pub mod observers;
pub mod oopif;
pub mod pip;
pub mod policies;
pub mod rejections;
pub mod reporting;
pub mod rt;
pub mod scheduler;
pub mod share;
pub mod speech;
pub mod state;
pub mod storage;
pub mod streams;
pub mod submission;
pub mod text_tracks;
pub mod timeline;
pub mod trusted_types;
mod typedom;
pub mod unload;
mod urlpattern;
pub mod view;
pub mod wakelock;
pub mod webaudio;
pub mod webcodecs;
pub mod webgl;
pub mod webrtc;
pub mod websocket;
pub mod workers;
mod xpath;

use std::rc::Rc;

use oxide_js::vm::{Value, Vm};
use rustomium_dom::{Dom, NodeId};

pub use host_bridge::HostCall;
pub use state::{ConsoleMessage, Env, FrameLoad, Sandbox, ScriptHooks, Timer};
pub use view::{
    BoxSizes, CookieInfo, ElementMetrics, Geometry, GeometryQuery, IntersectionGeometry,
    IntersectionQuery, IntersectionRoot, MarginLength, NavigationRequest, NetRequest, NetResponse,
    RectF, ScreenInfo, ScrollSnap, ScrollStyle, SvgGeometry, SvgTextGeometry, ViewHost,
    ViewportInfo,
};

/// The generated glue.
#[allow(
    unused_imports,
    unused_variables,
    dead_code,
    non_snake_case,
    non_camel_case_types,
    unreachable_pub,
    unused_mut,
    unused_parens,
    unreachable_code,
    missing_docs,
    clippy::all
)]
pub mod generated {
    include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
}

/// The implementation type of all generated `*Methods` traits.
#[derive(Debug)]
pub struct Imp;

/// Installs the DOM bindings into `vm`'s current realm: every interface
/// object, the `Window` global (whose document is set later with
/// [`set_document`]) and the GC hooks. Returns the shared state.
pub fn install(vm: &mut Vm, dom: Dom, url: &str) -> Rc<Env> {
    install_with(vm, dom, url, frames::setup_window_realm)
}

/// Like [`install`] for a worker's runtime: the realm gets the slim worker
/// binding set (no DOM, CSSOM or layout interfaces; see
/// [`workers::scope`]) and becomes a worker global scope with
/// [`workers::become_worker_scope`].
pub fn install_worker(vm: &mut Vm, dom: Dom, url: &str) -> Rc<Env> {
    install_with(vm, dom, url, workers::scope::setup_worker_realm)
}

/// Cells reserved in a new runtime's heap before its first realm is set up
/// (see [`Vm::reserve_cells`]); the heap never cuts its table below 16 Ki
/// slots either.
const REALM_CELLS: usize = 16 * 1024;

fn install_with(
    vm: &mut Vm,
    dom: Dom,
    url: &str,
    setup: fn(&mut Vm, oxide_js::vm::RealmId) -> oxide_js::vm::ObjRef,
) -> Rc<Env> {
    // The platform APIs written in JavaScript (the `rustomium:` preludes)
    // read as native functions and stay out of stack traces, as Blink's
    // bindings do in Chrome (pages and bot-protection scripts check
    // `Function.prototype.toString` of platform functions).
    vm.builtin_script_prefix = Some(Rc::from("rustomium:"));
    // A window realm takes about 14 000 cells (live and garbage) to set up:
    // a table of that size at once, not grown a quarter at a time.
    vm.reserve_cells(REALM_CELLS);
    let env = Rc::new(Env {
        dom: std::cell::RefCell::new(dom),
        document: std::cell::Cell::new(None),
        state: std::cell::RefCell::new(state::LoopState::default()),
        hooks: std::cell::RefCell::new(None),
        quiescent: std::cell::Cell::new(false),
        gc_marks: std::cell::RefCell::new(Default::default()),
        gc_held: std::cell::RefCell::new(Default::default()),
        young_wrappers: std::cell::RefCell::new(Vec::new()),
        gc_verify: std::cell::Cell::new(
            std::env::var_os("RUSTOMIUM_DOM_GC_VERIFY").is_some_and(|v| v == "1"),
        ),
        gc_check: std::cell::RefCell::new(None),
        url: std::cell::RefCell::new(url.to_owned()),
        global: std::cell::Cell::new(None),
        windows: std::cell::RefCell::new(Vec::new()),
        view: std::cell::RefCell::new(None),
        custom: std::cell::RefCell::new(Default::default()),
        undo: std::cell::RefCell::new(Default::default()),
        canvases: std::cell::RefCell::new(Default::default()),
        canvas_dirty: std::cell::Cell::new(false),
        webgl: Default::default(),
        lookups: state::LookupCaches::default(),
        media: std::cell::RefCell::new(Default::default()),
        websockets: std::cell::RefCell::new(Default::default()),
        net_streams: std::cell::RefCell::new(Default::default()),
        webrtc: std::cell::RefCell::new(Default::default()),
        webaudio: std::cell::RefCell::new(Default::default()),
    });
    vm.embedder = Some(env.clone());
    vm.code_generation_hook = Some(csp::code_generation);
    vm.code_like_hook = Some(trusted_types::code_like);
    vm.gc_hooks = Some(Box::new(rt::gc::DomGc::new(&env)));
    rejections::install(vm);
    let realm = vm.realm;
    let global = setup(vm, realm);
    env.global.set(Some(global));
    env.windows.borrow_mut().push(state::WindowInfo {
        realm,
        global,
        document: std::cell::Cell::new(None),
        frame: None,
        parent: None,
        origin: std::cell::RefCell::new(frames::origin_of_url(url, None)),
        sandbox: std::cell::Cell::new(state::Sandbox::default()),
        provisional: std::cell::Cell::new(false),
        id: std::cell::Cell::new(0),
        remote: std::cell::Cell::new(0),
        remote_url: std::cell::RefCell::default(),
        remote_load: std::cell::Cell::default(),
        script_url: std::cell::Cell::new(None),
        refused: std::cell::Cell::new(false),
        fallback: std::cell::Cell::new(false),
        domain: std::cell::RefCell::new(None),
    });
    crypto::apply_secure_context(vm, realm);
    env
}

/// Sets the Window's document.
pub fn set_document(vm: &mut Vm, env: &Env, document: NodeId) {
    env.document.set(Some(document));
    if let Some(w) = env.windows.borrow().first() {
        w.document.set(Some(document));
    }
    if let Some(g) = env.global.get()
        && let Some(h) = vm.host_data_mut(g)
    {
        h.external = Some(document.to_bits());
    }
}

/// Runs a full garbage collection at a quiescent point (no native code on
/// the stack holds node ids), which also reclaims unreachable DOM nodes.
pub fn collect_garbage(vm: &mut Vm, env: &Env) {
    env.quiescent.set(true);
    vm.collect_garbage();
    env.quiescent.set(false);
}

/// Runs a *DOM collection* at a quiescent point: a minor (young
/// generation) collection that also frees the DOM nodes it leaves
/// unmarked, i.e. those reachable neither from the roots, nor from a node
/// an old host object may hold, nor from a young object that survives (see
/// [`rt::gc`]). Nodes kept only by wrappers that grew old and died since
/// wait for a full collection ([`collect_garbage`]). A full collection
/// when the heap is not generational.
///
/// In verify mode ([`set_dom_gc_verify`]) the minor collection frees no
/// node; a full collection follows at once and panics if its marking
/// reaches a node the minor collection would have freed or a node whose
/// wrapper it collected.
pub fn collect_dom_garbage(vm: &mut Vm, env: &Env) {
    env.quiescent.set(true);
    vm.collect_garbage_of(oxide_js::vm::vm::CollectionKind::Minor);
    if env.gc_check.borrow().is_some() {
        vm.collect_garbage();
        // Not consumed when the collection could not run.
        env.gc_check.borrow_mut().take();
    }
    env.quiescent.set(false);
}

/// Switches the verify mode of DOM collections ([`collect_dom_garbage`];
/// initially on when the environment variable `RUSTOMIUM_DOM_GC_VERIFY`
/// is `1`). Slow; for tests.
pub fn set_dom_gc_verify(env: &Env, on: bool) {
    env.gc_verify.set(on);
}

/// Whether DOM collections are verified ([`set_dom_gc_verify`]).
pub fn dom_gc_verify(env: &Env) -> bool {
    env.gc_verify.get()
}

/// A new `ArrayBuffer` holding `bytes`.
pub fn new_array_buffer(vm: &mut Vm, bytes: Vec<u8>) -> Value {
    workers::clone::new_array_buffer(vm, bytes)
}

/// The JS wrapper of a node.
pub fn wrap(vm: &mut Vm, node: NodeId) -> Value {
    Value::Object(rt::wrap_node(vm, node))
}
