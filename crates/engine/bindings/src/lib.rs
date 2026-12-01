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
pub mod browser;
pub mod canvas;
pub mod compat;
pub mod compression;
pub mod cookies;
pub mod crypto;
pub mod dom;
pub mod editing;
pub mod fonts;
pub mod frames;
pub mod host_bridge;
pub mod inspector;
pub mod media;
pub mod observers;
pub mod oopif;
pub mod rt;
pub mod state;
pub mod storage;
pub mod streams;
pub mod text_tracks;
pub mod view;
pub mod webaudio;
pub mod webgl;
pub mod webrtc;
pub mod websocket;
pub mod workers;

use std::rc::Rc;

use oxide_js::vm::{Value, Vm};
use rustomium_dom::{Dom, NodeId};

pub use host_bridge::HostCall;
pub use state::{ConsoleMessage, Env, FrameLoad, Sandbox, ScriptHooks, Timer};
pub use view::{
    BoxSizes, CookieInfo, ElementMetrics, Geometry, GeometryQuery, IntersectionGeometry,
    IntersectionQuery, IntersectionRoot, MarginLength, NavigationRequest, NetRequest, NetResponse,
    RectF, ScreenInfo, ViewHost, ViewportInfo,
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
    let env = Rc::new(Env {
        dom: std::cell::RefCell::new(dom),
        document: std::cell::Cell::new(None),
        state: std::cell::RefCell::new(state::LoopState::default()),
        hooks: std::cell::RefCell::new(None),
        quiescent: std::cell::Cell::new(false),
        gc_marks: std::cell::RefCell::new(Default::default()),
        url: std::cell::RefCell::new(url.to_owned()),
        global: std::cell::Cell::new(None),
        windows: std::cell::RefCell::new(Vec::new()),
        id_cache: std::cell::RefCell::new(None),
        view: std::cell::RefCell::new(None),
        custom: std::cell::RefCell::new(Default::default()),
        undo: std::cell::RefCell::new(Default::default()),
        canvases: std::cell::RefCell::new(Default::default()),
        canvas_dirty: std::cell::Cell::new(false),
        webgl: Default::default(),
        media: std::cell::RefCell::new(Default::default()),
        websockets: std::cell::RefCell::new(Default::default()),
        webrtc: std::cell::RefCell::new(Default::default()),
        webaudio: std::cell::RefCell::new(Default::default()),
    });
    vm.embedder = Some(env.clone());
    vm.gc_hooks = Some(Box::new(rt::gc::DomGc::new(&env)));
    // Unhandled rejections are reported after microtask checkpoints
    // (`dom::events::report_unhandled_rejections`).
    vm.track_rejections = true;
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

/// Runs a garbage collection at a quiescent point (no native code on the
/// stack holds node ids), which may also reclaim unreachable DOM nodes.
pub fn collect_garbage(vm: &mut Vm, env: &Env) {
    env.quiescent.set(true);
    vm.collect_garbage();
    env.quiescent.set(false);
}

/// The JS wrapper of a node.
pub fn wrap(vm: &mut Vm, node: NodeId) -> Value {
    Value::Object(rt::wrap_node(vm, node))
}
