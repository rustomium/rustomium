//! Preludes loaded on first use.
//!
//! Compiling a prelude costs about 2 ms per 1 000 lines and about 1 MiB of
//! memory per realm, so preludes that most realms never use are installed
//! as *stubs*: their globals (and a few prototype members) become accessor
//! properties whose native getter and setter run the prelude in that realm,
//! remove the stubs and then answer as the prelude would have. The stubs
//! are native functions (no script is compiled until the prelude is
//! needed). The getters are marked as those of properties defined on first
//! use (`NativeSpecial::LazyProperty`), so property descriptors are the
//! prelude's: `Object.getOwnPropertyDescriptor` (and redefinitions) load
//! the prelude first. Used for the workers prelude in window realms (most pages never
//! create a worker, a message channel or a service worker), the crypto
//! prelude in window realms, the storage
//! prelude in window realms (loaded as well when a storage event arrives,
//! see `storage::pump`) and for the compatibility and storage preludes in
//! worker realms (see [`super::scope`]).

use oxide_js::vm::object::{NativeSpecial, ObjectKind};
use oxide_js::vm::{CallCtx, JsResult, ObjRef, PropertyKey, Value, Vm};

use crate::rt::attrs;

/// A lazily loaded prelude.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lazy {
    /// `workers.js` (window realms).
    Workers,
    /// `compat.js` (worker realms).
    Compat,
    /// `storage.js` (worker realms).
    Storage,
    /// `storage.js` (window realms: also Web Storage and the quota API).
    WindowStorage,
    /// `crypto.js` (window realms).
    Crypto,
    /// `canvas.js` (window and worker realms).
    Canvas,
    /// `websocket.js` (window and worker realms).
    WebSocket,
    /// `webaudio.js` (window realms).
    WebAudio,
    /// `webrtc.js` (window realms).
    WebRtc,
    /// `eventsource.js` (window and worker realms).
    EventSource,
}

impl Lazy {
    fn name(self) -> &'static str {
        match self {
            Lazy::Workers => "workers",
            Lazy::Compat => "compat",
            Lazy::Storage => "storage",
            Lazy::WindowStorage => "windowstorage",
            Lazy::Crypto => "crypto",
            Lazy::Canvas => "canvas",
            Lazy::WebSocket => "websocket",
            Lazy::WebAudio => "webaudio",
            Lazy::WebRtc => "webrtc",
            Lazy::EventSource => "eventsource",
        }
    }

    fn from_name(s: &str) -> Option<Lazy> {
        Some(match s {
            "workers" => Lazy::Workers,
            "compat" => Lazy::Compat,
            "storage" => Lazy::Storage,
            "windowstorage" => Lazy::WindowStorage,
            "crypto" => Lazy::Crypto,
            "canvas" => Lazy::Canvas,
            "websocket" => Lazy::WebSocket,
            "webaudio" => Lazy::WebAudio,
            "webrtc" => Lazy::WebRtc,
            "eventsource" => Lazy::EventSource,
            _ => return None,
        })
    }

    /// The globals the prelude defines (that realms of this kind keep).
    fn globals(self) -> &'static [&'static str] {
        match self {
            Lazy::Workers => super::WINDOW_GLOBALS,
            Lazy::Compat => super::scope::COMPAT_GLOBALS,
            Lazy::Storage => super::scope::STORAGE_GLOBALS,
            Lazy::WindowStorage => WINDOW_STORAGE_GLOBALS,
            Lazy::Crypto => &[
                "crypto",
                "Crypto",
                "SubtleCrypto",
                "CryptoKey",
                "QuotaExceededError",
                // The structured-clone hook of `CryptoKey` (read by the
                // clone code of frames.js, workers.js and storage.js).
                "__rustomiumCryptoClone",
            ],
            Lazy::Canvas => CANVAS_GLOBALS,
            Lazy::WebSocket => &["WebSocket", "CloseEvent"],
            Lazy::WebAudio => crate::webaudio::GLOBALS,
            Lazy::WebRtc => crate::webrtc::GLOBALS,
            Lazy::EventSource => &["EventSource"],
        }
    }

    /// Members of interfaces it defines.
    fn members(self) -> &'static [Member] {
        match self {
            Lazy::Workers => WORKERS_MEMBERS,
            Lazy::Compat => COMPAT_MEMBERS,
            Lazy::Storage => STORAGE_MEMBERS,
            Lazy::WindowStorage => WINDOW_STORAGE_MEMBERS,
            Lazy::Crypto => &[],
            Lazy::Canvas => CANVAS_MEMBERS,
            Lazy::WebSocket => &[],
            Lazy::WebAudio => &[],
            Lazy::WebRtc => &[],
            Lazy::EventSource => &[],
        }
    }

    fn run(self, vm: &mut Vm) {
        match self {
            Lazy::Workers => super::install_full_prelude(vm),
            Lazy::Compat => {
                crate::compat::install_compat_prelude(vm);
                // The streams prelude adds `Blob.prototype.stream()` when
                // `Blob` exists at start-up, which a lazy `Blob` did not.
                let realm = vm.realm;
                let _ = vm.eval_script_in(
                    "(() => { const B = globalThis.Blob; if (typeof B === 'function' && typeof B.prototype.stream !== 'function' && typeof globalThis.Response === 'function') Object.defineProperty(B.prototype, 'stream', { value: function stream() { return new Response(this).body; }, writable: true, configurable: true, enumerable: true }); })()",
                    realm,
                );
            }
            Lazy::Storage | Lazy::WindowStorage => crate::storage::install_storage_prelude(vm),
            Lazy::Crypto => {
                crate::crypto::install_crypto_prelude(vm);
                // Loaded after the document's URL was known: drop the
                // `[SecureContext]` members now.
                let realm = vm.realm;
                crate::crypto::apply_secure_context(vm, realm);
            }
            Lazy::Canvas => crate::canvas::install_canvas_prelude(vm),
            Lazy::WebSocket => crate::websocket::install_websocket_prelude(vm),
            Lazy::WebAudio => crate::webaudio::install_webaudio_prelude(vm),
            Lazy::WebRtc => crate::webrtc::install_webrtc_prelude(vm),
            Lazy::EventSource => crate::eventsource::install_eventsource_prelude(vm),
        }
    }
}

/// Where a lazily defined member lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum On {
    /// On the interface prototype object.
    Prototype,
    /// On the interface object itself (a static member).
    Interface,
}

/// A member of an interface that a lazily loaded prelude defines.
#[derive(Debug, Clone, Copy)]
struct Member {
    iface: &'static str,
    name: &'static str,
    on: On,
    /// The prelude replaces the member if it exists (stub it anyway).
    replace: bool,
}

const fn member(iface: &'static str, name: &'static str, on: On, replace: bool) -> Member {
    Member {
        iface,
        name,
        on,
        replace,
    }
}

const WORKERS_MEMBERS: &[Member] = &[member("Navigator", "serviceWorker", On::Prototype, false)];

/// The compatibility prelude replaces User Timing and
/// `URL.createObjectURL()` whatever they were, and adds `blob()` to
/// `Response` and `Request` where missing.
const COMPAT_MEMBERS: &[Member] = &[
    member("Performance", "mark", On::Prototype, true),
    member("Performance", "measure", On::Prototype, true),
    member("Performance", "clearMarks", On::Prototype, true),
    member("Performance", "clearMeasures", On::Prototype, true),
    member("Performance", "getEntries", On::Prototype, true),
    member("Performance", "getEntriesByType", On::Prototype, true),
    member("Performance", "getEntriesByName", On::Prototype, true),
    member("URL", "createObjectURL", On::Interface, true),
    member("Response", "blob", On::Prototype, false),
    member("Request", "blob", On::Prototype, false),
];

const STORAGE_MEMBERS: &[Member] = &[member("Navigator", "storage", On::Prototype, false)];

/// The globals of the storage prelude in window realms.
const WINDOW_STORAGE_GLOBALS: &[&str] = &[
    "localStorage",
    "sessionStorage",
    "Storage",
    "StorageEvent",
    "DOMStringList",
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

/// `Navigator` members the storage prelude defines in window realms.
const WINDOW_STORAGE_MEMBERS: &[Member] = &[
    member("Navigator", "storage", On::Prototype, false),
    member("Navigator", "webkitTemporaryStorage", On::Prototype, false),
    member("Navigator", "webkitPersistentStorage", On::Prototype, false),
];

/// The globals of the canvas prelude.
const CANVAS_GLOBALS: &[&str] = &[
    "CanvasRenderingContext2D",
    "OffscreenCanvasRenderingContext2D",
    "OffscreenCanvas",
    "ImageBitmapRenderingContext",
    "CanvasGradient",
    "CanvasPattern",
    "TextMetrics",
    "ImageData",
    "ImageBitmap",
    "Path2D",
    "CanvasFilter",
    "createImageBitmap",
    "WebGLRenderingContext",
    "WebGL2RenderingContext",
    "WebGLObject",
    "WebGLBuffer",
    "WebGLTexture",
    "WebGLRenderbuffer",
    "WebGLFramebuffer",
    "WebGLProgram",
    "WebGLShader",
    "WebGLVertexArrayObject",
    "WebGLSampler",
    "WebGLQuery",
    "WebGLSync",
    "WebGLTransformFeedback",
    "WebGLActiveInfo",
    "WebGLShaderPrecisionFormat",
    "WebGLUniformLocation",
    "WebGLContextEvent",
];

/// `HTMLCanvasElement` members the canvas prelude defines.
const CANVAS_MEMBERS: &[Member] = &[
    member("HTMLCanvasElement", "getContext", On::Prototype, false),
    member("HTMLCanvasElement", "toDataURL", On::Prototype, false),
    member("HTMLCanvasElement", "toBlob", On::Prototype, false),
    member(
        "HTMLCanvasElement",
        "transferControlToOffscreen",
        On::Prototype,
        false,
    ),
];

// Stub slots: [prelude name, property name, holder object, then (global
// stubs) the prototype of each of the prelude's members, or undefined].
const SLOT_WHICH: usize = 0;
const SLOT_NAME: usize = 1;
const SLOT_HOLDER: usize = 2;
const SLOT_PROTOS: usize = 3;

fn native_slots(vm: &Vm, f: ObjRef) -> Option<&[Value]> {
    match &vm.obj_for_kind(f).kind {
        ObjectKind::Native(n) => Some(&n.slots),
        _ => None,
    }
}

fn slots(vm: &Vm, f: ObjRef) -> Option<(Lazy, String, ObjRef)> {
    let s = native_slots(vm, f)?;
    let text = |v: Option<&Value>| match v {
        Some(Value::String(s)) => Some(s.to_rust_string()),
        _ => None,
    };
    let which = Lazy::from_name(&text(s.get(SLOT_WHICH))?)?;
    let name = text(s.get(SLOT_NAME))?;
    let Some(Value::Object(holder)) = s.get(SLOT_HOLDER) else {
        return None;
    };
    Some((which, name, *holder))
}

/// The stub getter at `holder[name]`, if it is still the stub of `which`.
fn stub_at(vm: &Vm, holder: ObjRef, name: &str, which: Lazy) -> Option<ObjRef> {
    let d = vm.ordinary_get_own(holder, &PropertyKey::from(name))?;
    match d.get {
        Some(Value::Object(g))
            if slots(vm, g).is_some_and(|(w, n, h)| w == which && n == name && h == holder) =>
        {
            Some(g)
        }
        _ => None,
    }
}

fn stub(
    vm: &mut Vm,
    which: Lazy,
    name: &str,
    holder: ObjRef,
    protos: &[Value],
    f: oxide_js::vm::NativeFn,
) -> ObjRef {
    let mut slots = vec![
        Value::str(which.name()),
        Value::str(name),
        Value::Object(holder),
    ];
    slots.extend_from_slice(protos);
    vm.new_native_with_slots(PropertyKey::from(name), 0, f, false, slots)
}

/// [`stub`] for a getter: marked as the getter of a property defined on
/// first use.
fn stub_getter(vm: &mut Vm, which: Lazy, name: &str, holder: ObjRef, protos: &[Value]) -> ObjRef {
    let g = stub(vm, which, name, holder, protos, lazy_get);
    vm.set_native_special(g, NativeSpecial::LazyProperty);
    g
}

/// The object holding `member` in the current realm (found through the
/// interface's global name).
fn holder_of(vm: &Vm, global: ObjRef, member: &Member) -> Option<ObjRef> {
    let ctor = match vm
        .ordinary_get_own(global, &PropertyKey::from(member.iface))?
        .value?
    {
        Value::Object(c) => c,
        _ => return None,
    };
    if member.on == On::Interface {
        return Some(ctor);
    }
    match vm
        .ordinary_get_own(ctor, &PropertyKey::from("prototype"))?
        .value?
    {
        Value::Object(p) => Some(p),
        _ => None,
    }
}

/// The interface object of a member's holder.
fn interface_of(vm: &Vm, holder: ObjRef, member: &Member) -> Option<ObjRef> {
    if member.on == On::Interface {
        return Some(holder);
    }
    match vm
        .ordinary_get_own(holder, &PropertyKey::from("constructor"))?
        .value?
    {
        Value::Object(c) => Some(c),
        _ => None,
    }
}

/// Installs the stubs of `which` in the current realm.
pub(crate) fn install(vm: &mut Vm, which: Lazy) {
    let global = vm.current_realm().global;
    let mut protos = Vec::new();
    for member in which.members() {
        let holder = holder_of(vm, global, member)
            // Members the interface already has stay as they are, unless
            // the prelude replaces them.
            .filter(|h| {
                member.replace
                    || vm
                        .ordinary_get_own(*h, &PropertyKey::from(member.name))
                        .is_none()
            });
        let Some(holder) = holder else {
            protos.push(Value::Undefined);
            continue;
        };
        protos.push(Value::Object(holder));
        let get = stub_getter(vm, which, member.name, holder, &[]);
        let enumerable = if member.on == On::Prototype {
            attrs::ENUMERABLE
        } else {
            0
        };
        vm.define_accessor(
            holder,
            PropertyKey::from(member.name),
            Some(get),
            None,
            attrs::CONFIGURABLE | enumerable,
        );
    }
    for name in which.globals() {
        let get = stub_getter(vm, which, name, global, &protos);
        let set = stub(vm, which, name, global, &[], lazy_set);
        vm.define_accessor(
            global,
            PropertyKey::from(*name),
            Some(get),
            Some(set),
            attrs::CONFIGURABLE,
        );
    }
}

/// Runs the prelude `which` in the current realm (once): removes its stubs
/// and evaluates it. Returns whether it ran now.
pub(crate) fn load(vm: &mut Vm, which: Lazy) -> bool {
    let global = vm.current_realm().global;
    let mut any = false;
    let mut protos: Vec<Value> = Vec::new();
    for name in which.globals() {
        if let Some(g) = stub_at(vm, global, name, which) {
            if protos.is_empty() {
                protos = native_slots(vm, g)
                    .map(|s| s.get(SLOT_PROTOS..).unwrap_or_default().to_vec())
                    .unwrap_or_default();
            }
            let _ = vm.delete(global, &PropertyKey::from(*name));
            any = true;
        }
    }
    // Prototype members. The prelude extends interfaces by their global
    // names, which a worker scope may have removed: put them back meanwhile.
    let mut restored = Vec::new();
    for (i, member) in which.members().iter().enumerate() {
        let holder = match protos.get(i) {
            Some(Value::Object(p)) => Some(*p),
            _ => holder_of(vm, global, member),
        };
        let Some(holder) = holder else { continue };
        if stub_at(vm, holder, member.name, which).is_none() {
            continue;
        }
        let _ = vm.delete(holder, &PropertyKey::from(member.name));
        any = true;
        if vm
            .ordinary_get_own(global, &PropertyKey::from(member.iface))
            .is_none()
            && !restored.contains(&member.iface)
            && let Some(ctor) = interface_of(vm, holder, member)
        {
            vm.define_value(
                global,
                PropertyKey::from(member.iface),
                Value::Object(ctor),
                attrs::WC,
            );
            restored.push(member.iface);
        }
    }
    if any {
        which.run(vm);
    }
    for iface in restored {
        let _ = vm.delete(global, &PropertyKey::from(iface));
    }
    any
}

/// The getter of a stub: loads the prelude, then reads the property.
fn lazy_get(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    // Once: a stub left in place (the prelude could not run) is an
    // ordinary accessor from now on.
    vm.set_native_special(c.callee, NativeSpecial::None);
    let Some((which, name, holder)) = slots(vm, c.callee) else {
        return Ok(Value::Undefined);
    };
    load(vm, which);
    // A stub still in place (the prelude could not run) would find itself
    // again.
    if stub_at(vm, holder, &name, which).is_some() {
        return Ok(Value::Undefined);
    }
    let global = vm.current_realm().global;
    if holder == global {
        let g = Value::Object(global);
        return vm.get_v(&g, &PropertyKey::from(name.as_str()));
    }
    if c.this.is_nullish() {
        return Ok(Value::Undefined);
    }
    // A member: read it from the receiver.
    vm.get_v(&c.this, &PropertyKey::from(name.as_str()))
}

/// The setter of a global stub: loads the prelude, then defines the global
/// as a data property with the value (as for a replaced interface object).
fn lazy_set(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some((which, name, holder)) = slots(vm, c.callee) else {
        return Ok(Value::Undefined);
    };
    load(vm, which);
    let key = PropertyKey::from(name.as_str());
    // An accessor the prelude defined (`localStorage`) takes the
    // assignment as such (no setter: ignored).
    if vm
        .ordinary_get_own(holder, &key)
        .is_some_and(|d| d.get.is_some() || d.set.is_some())
    {
        vm.set_v(&Value::Object(holder), key, c.arg(0), false)?;
        return Ok(Value::Undefined);
    }
    vm.define_value(holder, key, c.arg(0), attrs::WC);
    Ok(Value::Undefined)
}

/// `N.load(which)`: runs a lazily loaded prelude (tests, embedders).
pub(crate) fn n_load(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let which = vm.to_string(&c.arg(0))?.to_rust_string();
    Ok(Value::Bool(
        Lazy::from_name(&which).is_some_and(|w| load(vm, w)),
    ))
}
