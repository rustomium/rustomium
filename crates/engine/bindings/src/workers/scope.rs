//! The slim binding set of worker realms (HTML §10.2.1 "the global
//! scope"; requirement API-006).
//!
//! A window realm installs every DOM, CSSOM, SVG and layout interface and
//! all the window preludes. A worker needs a small part of that, so its
//! realm (`setup_worker_realm`, used by [`crate::install_worker`]) gets:
//!
//! - the generated interfaces exposed in workers ([`WORKER_INTERFACES`]:
//!   events, `AbortController`, `DOMException`, `console`, `performance`,
//!   `navigator`, and `Window`, whose global members — timers, `atob`,
//!   `queueMicrotask`, … — the worker scope keeps);
//! - every other generated interface as an empty *stub* (an interface
//!   object and prototype without members), so that the window preludes
//!   that extend DOM prototypes at start-up run unchanged; the worker scope
//!   hook removes the stubs from the global right after;
//! - the preludes that define worker APIs: the main prelude (`fetch`,
//!   `URL`, `TextEncoder`, `XMLHttpRequest`, …), `FormData`, Web Crypto,
//!   `MessageEvent` and `structuredClone` (frames), `FontFace` and
//!   `self.fonts` (font loading), streams, and the workers prelude itself.
//!   The compatibility prelude (`Blob`, `File`, User Timing, …:
//!   [`COMPAT_GLOBALS`]) and the storage prelude (IndexedDB, the Cache
//!   API: [`STORAGE_GLOBALS`]) are loaded lazily, on the first use of one
//!   of their globals. The editing and cookie preludes, the SVG interfaces
//!   and the window's named properties are not installed at all.
//!
//! [`super::become_worker_scope`] then turns the realm into the worker
//! global scope, as before.

use oxide_js::vm::{HostData, ObjRef, ObjectKind, PropertyKey, RealmId, Value, Vm};

use crate::rt::InterfaceSpec;

/// Generated interfaces installed with their members in worker realms.
pub const WORKER_INTERFACES: &[&str] = &[
    "EventTarget",
    "Event",
    "CustomEvent",
    "ErrorEvent",
    "PromiseRejectionEvent",
    "DOMException",
    "AbortController",
    "AbortSignal",
    "Performance",
    "Navigator",
    "console",
    "Window",
];

/// Globals of the compatibility prelude a worker keeps (`Blob`, `File`,
/// `FileReader`, geometry); their first use loads it.
pub const COMPAT_GLOBALS: &[&str] = &[
    "Blob",
    "File",
    "FileReader",
    "DOMMatrix",
    "DOMMatrixReadOnly",
    "DOMPoint",
    "DOMPointReadOnly",
];

/// Globals of the storage prelude in a worker (its first use loads it).
pub const STORAGE_GLOBALS: &[&str] = &[
    "indexedDB",
    "caches",
    "IDBFactory",
    "IDBDatabase",
    "IDBObjectStore",
    "IDBIndex",
    "IDBTransaction",
    "IDBRequest",
    "IDBOpenDBRequest",
    "IDBCursor",
    "IDBCursorWithValue",
    "IDBKeyRange",
    "IDBVersionChangeEvent",
    "IDBRecord",
    "Cache",
    "CacheStorage",
    "StorageManager",
];

fn is_worker_interface(spec: &InterfaceSpec) -> bool {
    WORKER_INTERFACES.contains(&spec.name)
}

/// Installs an interface object and prototype without members (see the
/// module docs), parents first.
fn install_stub(vm: &mut Vm, global: ObjRef, spec: &'static InterfaceSpec) {
    if vm.intrinsic(spec.proto_key).is_some() {
        return;
    }
    if let Some(parent) = spec.parent {
        install_stub(vm, global, parent);
    }
    match spec.kind {
        crate::rt::SpecKind::Interface => {}
        // Namespaces and callback interfaces: nothing a prelude extends.
        _ => return,
    }
    let parent_proto = match spec.parent {
        Some(p) => crate::rt::interface_proto(vm, p),
        None => vm.intrinsics().object_prototype,
    };
    let proto = vm.new_object_with(Some(parent_proto), ObjectKind::Ordinary);
    let parent_ctor = spec
        .parent
        .and_then(|p| vm.intrinsic(p.ctor_key))
        .unwrap_or(vm.intrinsics().function_prototype);
    let ctor = vm.new_native(spec.name, 0, illegal, true);
    vm.set_proto_raw(ctor, Some(parent_ctor));
    vm.define_value(ctor, "prototype", Value::Object(proto), 0);
    vm.define_value(
        proto,
        "constructor",
        Value::Object(ctor),
        crate::rt::attrs::WC,
    );
    vm.intrinsics_mut().extra.insert(spec.proto_key, proto);
    vm.intrinsics_mut().extra.insert(spec.ctor_key, ctor);
    if !spec.no_interface_object {
        vm.define_value(
            global,
            PropertyKey::from_static(spec.name),
            Value::Object(ctor),
            crate::rt::attrs::WC,
        );
    }
}

fn illegal(
    vm: &mut Vm,
    _c: &oxide_js::vm::CallCtx<'_>,
) -> oxide_js::vm::JsResult<oxide_js::vm::Value> {
    Err(vm.type_error("Illegal constructor"))
}

/// Installs the worker binding set and the `Window`-shaped global object in
/// `realm` (the counterpart of `frames::setup_window_realm`).
pub(crate) fn setup_worker_realm(vm: &mut Vm, realm: RealmId) -> ObjRef {
    let saved = vm.realm;
    vm.realm = realm;
    let global = vm.current_realm().global;
    let specs: Vec<&'static InterfaceSpec> = crate::generated::INTERFACES
        .iter()
        .copied()
        .filter(|s| is_worker_interface(s))
        .collect();
    // See `frames::setup_window_realm`.
    vm.begin_building();
    crate::rt::install::install_all(vm, global, &specs);
    for spec in crate::generated::INTERFACES {
        if !is_worker_interface(spec) {
            install_stub(vm, global, spec);
        }
    }
    let proto = crate::rt::interface_proto(vm, &crate::generated::WINDOW_SPEC);
    let mut hd = HostData::new(&crate::generated::WINDOW_CLASS);
    hd.payload = Some(Box::new(crate::dom::events::EventTargetData::default()));
    hd.slots = vec![Value::Undefined; 5];
    vm.set_proto_raw(global, Some(proto));
    let obj = vm.obj_mut(global);
    obj.kind = ObjectKind::Host(Box::new(hd));
    crate::view::run_main_prelude(vm);
    crate::dom::forms::install_forms_prelude(vm);
    crate::crypto::install_crypto_prelude(vm);
    crate::frames::install_frames_prelude(vm);
    crate::fonts::install_fonts_prelude(vm);
    crate::streams::install_streams_prelude(vm);
    crate::scheduler::install_scheduler_prelude(vm);
    crate::timeline::install_performance_prelude(vm, true);
    crate::locks::install_locks_prelude(vm);
    super::lazy::install(vm, super::lazy::Lazy::Compat);
    super::lazy::install(vm, super::lazy::Lazy::Storage);
    super::lazy::install(vm, super::lazy::Lazy::WorkerFs);
    super::lazy::install(vm, super::lazy::Lazy::Canvas);
    super::lazy::install(vm, super::lazy::Lazy::WebSocket);
    super::lazy::install(vm, super::lazy::Lazy::EventSource);
    super::lazy::install(vm, super::lazy::Lazy::Reporting);
    super::lazy::install(vm, super::lazy::Lazy::Observable);
    super::lazy::install(vm, super::lazy::Lazy::TrustedTypes);
    super::lazy::install(vm, super::lazy::Lazy::WebCodecs);
    super::install_full_prelude(vm);
    vm.end_building();
    vm.realm = saved;
    global
}
