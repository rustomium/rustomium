//! The WebAssembly JavaScript interface ([JS API](https://webassembly.github.io/spec/js-api/)):
//! the `WebAssembly` namespace object with `Module`, `Instance`, `Memory`,
//! `Table`, `Global`, `Tag`, `Exception`, `JSTag`, `CompileError`,
//! `LinkError`, `RuntimeError`, `validate`, `compile` and `instantiate`.
//!
//! Exceptions: a wasm exception is a `WebAssembly.Exception` object (its
//! tag and payload), thrown as a JS value; other JS values thrown into
//! wasm are caught by `catch_all` and kept unchanged in an `exnref`.
//!
//! Compilation is synchronous (the promise-returning functions settle
//! their promise before returning); with a [`Backend`] installed
//! ([`set_backend`]) modules are compiled to machine code when created.

use std::rc::Rc;

use oxide_js_vm::bigint::BigInt;
use oxide_js_vm::object::{HostClass, HostData, HostPayload, JsObject};
use oxide_js_vm::shape::attrs;
use oxide_js_vm::{
    CallCtx, CodeGeneration, JsResult, ObjRef, ObjectKind, PropertyKey, Throw, Value, Vm,
};

use crate::backend::Backend;
use crate::decode::{CompileError, ExternKind, ImportDesc};
use crate::runtime::{
    ExternVal, FuncInst, FuncKind, GlobalInst, InstanceRt, InstantiateError, MemoryInst, ModuleRt,
    TableInst, TagInst, Traced, call_func, exit_to_throw, from_js, limits_match, to_js,
};
use crate::types::{
    GlobalType, HeapType, Limits, MAX_PAGES, MAX_PAGES64, MemType, TableType, ValType,
};

type R = JsResult<Value>;

static MODULE_CLASS: HostClass = HostClass {
    name: "WebAssembly.Module",
    parent: None,
    exotic: None,
};
static INSTANCE_CLASS: HostClass = HostClass {
    name: "WebAssembly.Instance",
    parent: None,
    exotic: None,
};
static INSTANCE_DATA_CLASS: HostClass = HostClass {
    name: "WebAssembly.InstanceData",
    parent: None,
    exotic: None,
};
static MEMORY_CLASS: HostClass = HostClass {
    name: "WebAssembly.Memory",
    parent: None,
    exotic: None,
};
static TABLE_CLASS: HostClass = HostClass {
    name: "WebAssembly.Table",
    parent: None,
    exotic: None,
};
static GLOBAL_CLASS: HostClass = HostClass {
    name: "WebAssembly.Global",
    parent: None,
    exotic: None,
};
static FUNC_CLASS: HostClass = HostClass {
    name: "WebAssembly.Function",
    parent: None,
    exotic: None,
};
static TAG_CLASS: HostClass = HostClass {
    name: "WebAssembly.Tag",
    parent: None,
    exotic: None,
};
static EXCEPTION_CLASS: HostClass = HostClass {
    name: "WebAssembly.Exception",
    parent: None,
    exotic: None,
};
/// An `exnref` of a thrown JS value that is not an object.
static EXN_BOX: HostClass = HostClass {
    name: "WebAssembly.exnref",
    parent: None,
    exotic: None,
};
static ENGINE_CLASS: HostClass = HostClass {
    name: "WebAssembly.Engine",
    parent: None,
    exotic: None,
};

const K_NS: &str = "WebAssembly";
const K_MODULE: &str = "WebAssembly.Module.prototype";
const K_INSTANCE: &str = "WebAssembly.Instance.prototype";
const K_MEMORY: &str = "WebAssembly.Memory.prototype";
const K_TABLE: &str = "WebAssembly.Table.prototype";
const K_GLOBAL: &str = "WebAssembly.Global.prototype";
const K_TAG: &str = "WebAssembly.Tag.prototype";
const K_EXCEPTION: &str = "WebAssembly.Exception.prototype";
const JSTAG_KEY: &str = "oxide-js-wasm:jstag";
const K_COMPILE_ERROR: &str = "WebAssembly.CompileError.prototype";
const K_LINK_ERROR: &str = "WebAssembly.LinkError.prototype";
const K_RUNTIME_ERROR: &str = "WebAssembly.RuntimeError.prototype";
const ENGINE_KEY: &str = "oxide-js-wasm:engine";

/// A module object's payload.
#[derive(Debug)]
struct ModulePayload(Rc<ModuleRt>);
impl HostPayload for ModulePayload {}

/// Per-VM configuration.
struct Engine {
    backend: Option<Rc<dyn Backend>>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("backend", &self.backend.is_some())
            .finish()
    }
}

impl HostPayload for Engine {}

/// Installs (or with `None` removes) the compiled tier used for modules
/// created from now on in `vm`.
pub fn set_backend(vm: &mut Vm, backend: Option<Rc<dyn Backend>>) {
    let mut h = HostData::new(&ENGINE_CLASS);
    h.payload = Some(Box::new(Engine { backend }));
    let o = vm.alloc(JsObject::new(None, ObjectKind::Host(Box::new(h))));
    vm.host_data.insert(ENGINE_KEY, Value::Object(o));
}

/// The compiled tier of `vm`, if any.
pub fn backend(vm: &Vm) -> Option<Rc<dyn Backend>> {
    let o = vm.host_data.get(ENGINE_KEY)?.as_object()?;
    vm.host_data(o)?.payload::<Engine>()?.backend.clone()
}

/// Validates and compiles `bytes` with the VM's tier.
pub fn compile_module(vm: &Vm, bytes: &[u8]) -> Result<Rc<ModuleRt>, CompileError> {
    let mut m = ModuleRt::new(bytes)?;
    if let Some(b) = backend(vm) {
        m.compile_with(&*b);
    }
    Ok(Rc::new(m))
}

// ------------------------------------------------------------- helpers

fn host_obj(vm: &mut Vm, class: &'static HostClass, proto: Option<ObjRef>) -> ObjRef {
    vm.alloc(JsObject::new(
        proto,
        ObjectKind::Host(Box::new(HostData::new(class))),
    ))
}

fn set_payload(vm: &mut Vm, o: ObjRef, p: Box<dyn HostPayload>) {
    if let Some(h) = vm.host_data_mut(o) {
        h.payload = Some(p);
    }
}

fn proto_of(vm: &Vm, key: &str) -> Option<ObjRef> {
    vm.intrinsic(key)
}

fn class_of(vm: &Vm, v: &Value) -> Option<(&'static HostClass, ObjRef)> {
    let o = v.as_object()?;
    vm.host_data(o).map(|h| (h.class, o))
}

fn is_class(vm: &Vm, v: &Value, c: &'static HostClass) -> Option<ObjRef> {
    match class_of(vm, v) {
        Some((k, o)) if std::ptr::eq(k, c) => Some(o),
        _ => None,
    }
}

fn traced<T: 'static>(vm: &Vm, o: ObjRef) -> Option<Rc<T>> {
    vm.host_data(o)?.payload::<Traced<T>>().map(|t| t.0.clone())
}

fn module_of(vm: &Vm, v: &Value) -> Option<Rc<ModuleRt>> {
    let o = is_class(vm, v, &MODULE_CLASS)?;
    vm.host_data(o)?
        .payload::<ModulePayload>()
        .map(|p| p.0.clone())
}

fn memory_of(vm: &Vm, v: &Value) -> Option<Rc<MemoryInst>> {
    traced(vm, is_class(vm, v, &MEMORY_CLASS)?)
}

fn table_of(vm: &Vm, v: &Value) -> Option<Rc<TableInst>> {
    traced(vm, is_class(vm, v, &TABLE_CLASS)?)
}

fn global_of(vm: &Vm, v: &Value) -> Option<Rc<GlobalInst>> {
    traced(vm, is_class(vm, v, &GLOBAL_CLASS)?)
}

/// GetPrototypeFromConstructor with the intrinsic `key` of the constructor's
/// realm as the fallback.
fn proto_from_ctor(vm: &mut Vm, nt: ObjRef, key: &'static str) -> JsResult<ObjRef> {
    if let Value::Object(p) = vm.get(
        nt,
        &PropertyKey::from_static("prototype"),
        &Value::Object(nt),
    )? {
        return Ok(p);
    }
    let realm = vm.get_function_realm(nt)?;
    let i = &vm.realms[realm as usize].intrinsics;
    Ok(i.extra.get(key).copied().unwrap_or(i.object_prototype))
}

fn new_error(vm: &mut Vm, key: &'static str, msg: &str) -> Value {
    let proto = proto_of(vm, key).unwrap_or(vm.intrinsics().error_prototype);
    let o = vm.new_error_object(proto);
    vm.define_value(o, "message", Value::str(msg), attrs::WC);
    Value::Object(o)
}

/// A `WebAssembly.RuntimeError` (as a throw completion).
pub fn runtime_error(vm: &mut Vm, msg: &str) -> Throw {
    Throw::Value(new_error(vm, K_RUNTIME_ERROR, msg))
}

fn compile_error(vm: &mut Vm, e: &CompileError) -> Throw {
    Throw::Value(new_error(vm, K_COMPILE_ERROR, &e.to_string()))
}

fn link_error(vm: &mut Vm, msg: &str) -> Throw {
    Throw::Value(new_error(vm, K_LINK_ERROR, msg))
}

fn require_args(vm: &mut Vm, c: &CallCtx<'_>, n: usize, what: &str) -> JsResult<()> {
    if c.args.len() < n {
        return Err(vm.type_error(&format!(
            "{what}: {n} argument{} required, but only {} present",
            if n == 1 { "" } else { "s" },
            c.args.len()
        )));
    }
    Ok(())
}

/// `[EnforceRange] unsigned long`.
fn enforce_u32(vm: &mut Vm, v: &Value, what: &str) -> JsResult<u32> {
    let n = vm.to_number(v)?;
    if !n.is_finite() {
        return Err(vm.type_error(&format!("{what} must be a finite number")));
    }
    let n = n.trunc();
    if !(0.0..=4294967295.0).contains(&n) {
        return Err(vm.type_error(&format!("{what} is out of range")));
    }
    Ok(n as u32)
}

/// `AddressValueToU64`: an address value of a memory or table of the given
/// address type (memory64): `[EnforceRange] unsigned long` for `i32`, a
/// `BigInt` in `0..2^64` for `i64`.
fn address_value(vm: &mut Vm, v: &Value, is64: bool, what: &str) -> JsResult<u64> {
    if !is64 {
        return enforce_u32(vm, v, what).map(u64::from);
    }
    let b = vm.to_bigint(v)?;
    if b.is_negative() || b.cmp(&BigInt::from_u64(u64::MAX)) == std::cmp::Ordering::Greater {
        return Err(vm.type_error(&format!("{what} is out of range")));
    }
    Ok(b.to_u64_wrapping())
}

/// `U64ToAddressValue`: a number for `i32`, a `BigInt` for `i64`.
fn to_address_value(v: u64, is64: bool) -> Value {
    if is64 {
        Value::BigInt(Rc::new(BigInt::from_u64(v)))
    } else {
        Value::Number(v as f64)
    }
}

/// The `address` member of a memory or table descriptor: whether it is
/// `"i64"` (`"i32"` or missing: not).
fn address_type(vm: &mut Vm, d: ObjRef, what: &str) -> JsResult<bool> {
    let a = get_member(vm, d, "address")?;
    if a.is_undefined() {
        return Ok(false);
    }
    let s = vm.to_string(&a)?.to_rust_string();
    match s.as_str() {
        "i32" => Ok(false),
        "i64" => Ok(true),
        _ => Err(vm.type_error(&format!("{what}: invalid address type {s:?}"))),
    }
}

/// The bytes of a `BufferSource` (copied).
pub fn buffer_source_bytes(vm: &mut Vm, v: &Value) -> JsResult<Vec<u8>> {
    let Some(o) = v.as_object() else {
        return Err(vm.type_error("argument must be an ArrayBuffer or ArrayBufferView"));
    };
    let buf = |vm: &Vm, b: ObjRef| -> Vec<u8> {
        match &vm.obj_for_kind(b).kind {
            ObjectKind::ArrayBuffer(d) => d.bytes.get().map(<[u8]>::to_vec).unwrap_or_default(),
            _ => Vec::new(),
        }
    };
    match &vm.obj_for_kind(o).kind {
        ObjectKind::ArrayBuffer(_) => Ok(buf(vm, o)),
        ObjectKind::TypedArray(t) => {
            let (b, off, kind) = (t.buffer, t.offset, t.kind);
            let len = vm.typed_array_length(o).unwrap_or(0) * kind.size();
            let all = buf(vm, b);
            Ok(all
                .get(off..off + len)
                .map(<[u8]>::to_vec)
                .unwrap_or_default())
        }
        ObjectKind::DataView(d) => {
            let (b, off, len) = (d.buffer, d.offset, d.length);
            let all = buf(vm, b);
            let len = len.unwrap_or_else(|| all.len().saturating_sub(off));
            Ok(all
                .get(off..off + len)
                .map(<[u8]>::to_vec)
                .unwrap_or_default())
        }
        _ => Err(vm.type_error("argument must be an ArrayBuffer or ArrayBufferView")),
    }
}

fn define_method(vm: &mut Vm, o: ObjRef, name: &'static str, len: u32, f: oxide_js_vm::NativeFn) {
    let func = vm.new_native(name, len, f, false);
    vm.define_value(o, name, Value::Object(func), attrs::WEC);
}

fn define_attr(
    vm: &mut Vm,
    o: ObjRef,
    name: &'static str,
    get: oxide_js_vm::NativeFn,
    set: Option<oxide_js_vm::NativeFn>,
) {
    let g = vm.new_native(format!("get {name}").as_str(), 0, get, false);
    let s = set.map(|s| vm.new_native(format!("set {name}").as_str(), 1, s, false));
    vm.define_accessor(o, name, Some(g), s, attrs::ENUMERABLE | attrs::CONFIGURABLE);
}

fn to_string_tag(vm: &mut Vm, o: ObjRef, tag: &str) {
    let k = PropertyKey::Symbol(vm.symbols.to_string_tag.clone());
    vm.define_value(o, k, Value::str(tag), attrs::CONFIGURABLE);
}

fn promise_with(vm: &mut Vm, r: JsResult<Value>) -> R {
    let (p, resolve, reject) = vm.new_intrinsic_capability();
    match r {
        Ok(v) => {
            vm.call(&resolve, Value::Undefined, &[v])?;
        }
        Err(Throw::Value(e)) => {
            vm.call(&reject, Value::Undefined, &[e])?;
        }
        Err(h) => return Err(h),
    }
    Ok(p)
}

// ----------------------------------------------------- object creation

/// The Exported Function object of `fi` (created once).
pub(crate) fn exported_function(vm: &mut Vm, fi: &Rc<FuncInst>) -> ObjRef {
    if let Some(o) = fi.js.get() {
        return o;
    }
    let data = host_obj(vm, &FUNC_CLASS, None);
    set_payload(vm, data, Box::new(Traced(fi.clone(), FuncInst::trace)));
    let name = match &fi.kind {
        FuncKind::Wasm { index, .. } => index.to_string(),
        FuncKind::Host { .. } => "0".to_string(),
    };
    let f = vm.new_native_with_slots(
        name.as_str(),
        fi.ty.params.len() as u32,
        call_exported,
        false,
        vec![Value::Object(data)],
    );
    fi.js.set(Some(f));
    f
}

/// The function instance of an Exported Function object.
pub(crate) fn func_of_exported(vm: &Vm, o: ObjRef) -> Option<Rc<FuncInst>> {
    let ObjectKind::Native(n) = &vm.obj_for_kind(o).kind else {
        return None;
    };
    let d = n.slots.first()?.as_object()?;
    let h = vm.host_data(d)?;
    if !std::ptr::eq(h.class, &FUNC_CLASS) {
        return None;
    }
    h.payload::<Traced<FuncInst>>().map(|t| t.0.clone())
}

/// The native behaviour (`NativeData::f`, as an address) of every
/// Exported Function object: compiled JS code recognizes calls of
/// WebAssembly functions by it.
pub fn exported_behaviour() -> usize {
    call_exported as oxide_js_vm::object::NativeFn as usize
}

/// The function instance of Exported Function object `o` (`None` for any
/// other object).
pub fn exported_func(vm: &Vm, o: ObjRef) -> Option<Rc<FuncInst>> {
    func_of_exported(vm, o)
}

fn call_exported(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let Some(fi) = func_of_exported(vm, c.callee) else {
        return Err(vm.type_error("not a WebAssembly function"));
    };
    let ty = &fi.ty;
    let n = (ty.param_slots().max(ty.result_slots()) as usize).max(1);
    // Small signatures use a buffer on the stack.
    let mut small = [0u64; 16];
    let mut large = Vec::new();
    let slots: &mut [u64] = if n <= small.len() {
        &mut small[..n]
    } else {
        large.resize(n, 0);
        &mut large
    };
    let mut off = 0;
    for (i, &t) in ty.params.iter().enumerate() {
        from_js(vm, t, &c.arg(i), &mut slots[off..])?;
        off += t.slots() as usize;
    }
    if let Err(e) = call_func(vm, &fi, slots) {
        return Err(exit_to_throw(vm, e));
    }
    results_to_js(vm, &ty.results, slots)
}

fn results_to_js(vm: &mut Vm, results: &[ValType], slots: &[u64]) -> R {
    match results.len() {
        0 => Ok(Value::Undefined),
        1 => to_js(vm, results[0], slots),
        _ => {
            let mut vals = Vec::with_capacity(results.len());
            let mut off = 0;
            for &t in results {
                let v = to_js(vm, t, &slots[off..])?;
                vm.root(&v);
                vals.push(v);
                off += t.slots() as usize;
            }
            Ok(Value::Object(vm.new_array(vals)))
        }
    }
}

/// Creates the hidden object tracing `inst`.
pub(crate) fn instance_anchor(vm: &mut Vm, inst: &Rc<InstanceRt>) {
    let o = host_obj(vm, &INSTANCE_DATA_CLASS, None);
    set_payload(vm, o, Box::new(Traced(inst.clone(), InstanceRt::trace)));
    inst.anchor.set(Some(o));
}

fn memory_trace(m: &MemoryInst, mark: &mut dyn FnMut(&Value)) {
    mark(&Value::Object(m.buffer.get()));
}

/// The `WebAssembly.Memory` object of `m` (created with `proto`, or the
/// realm's default, on first use).
pub(crate) fn memory_object(vm: &mut Vm, m: &Rc<MemoryInst>, proto: Option<ObjRef>) -> ObjRef {
    if let Some(o) = m.obj.get() {
        return o;
    }
    let proto = proto.or_else(|| proto_of(vm, K_MEMORY));
    let o = host_obj(vm, &MEMORY_CLASS, proto);
    set_payload(vm, o, Box::new(Traced(m.clone(), memory_trace)));
    m.obj.set(Some(o));
    o
}

/// The `WebAssembly.Table` object of `t`.
pub(crate) fn table_object(vm: &mut Vm, t: &Rc<TableInst>, proto: Option<ObjRef>) -> ObjRef {
    if let Some(o) = t.obj.get() {
        return o;
    }
    let proto = proto.or_else(|| proto_of(vm, K_TABLE));
    let o = host_obj(vm, &TABLE_CLASS, proto);
    set_payload(vm, o, Box::new(Traced(t.clone(), TableInst::trace)));
    t.obj.set(Some(o));
    o
}

/// The `WebAssembly.Global` object of `g`.
pub(crate) fn global_object(vm: &mut Vm, g: &Rc<GlobalInst>, proto: Option<ObjRef>) -> ObjRef {
    if let Some(o) = g.obj.get() {
        return o;
    }
    let proto = proto.or_else(|| proto_of(vm, K_GLOBAL));
    let o = host_obj(vm, &GLOBAL_CLASS, proto);
    set_payload(vm, o, Box::new(Traced(g.clone(), GlobalInst::trace)));
    g.obj.set(Some(o));
    o
}

/// The `WebAssembly.Tag` object of `t`.
pub(crate) fn tag_object(vm: &mut Vm, t: &Rc<TagInst>, proto: Option<ObjRef>) -> ObjRef {
    if let Some(o) = t.obj.get() {
        return o;
    }
    let proto = proto.or_else(|| proto_of(vm, K_TAG));
    let o = host_obj(vm, &TAG_CLASS, proto);
    set_payload(vm, o, Box::new(Traced(t.clone(), TagInst::trace)));
    t.obj.set(Some(o));
    o
}

fn tag_of(vm: &Vm, v: &Value) -> Option<Rc<TagInst>> {
    traced(vm, is_class(vm, v, &TAG_CLASS)?)
}

/// The payload of a `WebAssembly.Exception` object.
#[derive(Debug)]
struct ExnData {
    tag: Rc<TagInst>,
    /// The values, in slots (`v128`: two).
    vals: Box<[u64]>,
}

impl HostPayload for ExnData {
    fn trace(&self, mark: &mut dyn FnMut(&Value)) {
        self.tag.trace(mark);
        let mut s = 0;
        for t in self.tag.ty.params.iter() {
            if t.is_ref()
                && let Some(v) = crate::runtime::ref_object(self.vals[s])
            {
                mark(&v);
            }
            s += t.slots() as usize;
        }
    }
}

/// A new `WebAssembly.Exception` with tag `tag` and payload `vals`.
pub(crate) fn new_exception(
    vm: &mut Vm,
    tag: &Rc<TagInst>,
    vals: Box<[u64]>,
    proto: Option<ObjRef>,
) -> ObjRef {
    tag_object(vm, tag, None);
    let proto = proto.or_else(|| proto_of(vm, K_EXCEPTION));
    let o = host_obj(vm, &EXCEPTION_CLASS, proto);
    set_payload(
        vm,
        o,
        Box::new(ExnData {
            tag: tag.clone(),
            vals,
        }),
    );
    o
}

/// The tag and payload of `v` if it is a `WebAssembly.Exception`.
pub(crate) fn exception_parts(vm: &Vm, v: &Value) -> Option<(Rc<TagInst>, Box<[u64]>)> {
    let o = is_class(vm, v, &EXCEPTION_CLASS)?;
    let d = vm.host_data(o)?.payload::<ExnData>()?;
    Some((d.tag.clone(), d.vals.clone()))
}

/// The `exnref` of a thrown JS value.
pub(crate) fn exn_bits(vm: &mut Vm, v: &Value) -> u64 {
    match v {
        Value::Object(o) => crate::runtime::ref_bits(Some(*o)),
        _ => {
            let mut h = HostData::new(&EXN_BOX);
            h.slots.push(v.clone());
            let o = vm.alloc(JsObject::new(None, ObjectKind::Host(Box::new(h))));
            crate::runtime::ref_bits(Some(o))
        }
    }
}

/// The thrown JS value of a non-null `exnref`.
pub(crate) fn exn_value(vm: &Vm, bits: u64) -> Value {
    let o = ObjRef::from_bits(bits - 1);
    match vm.host_data(o) {
        Some(h) if std::ptr::eq(h.class, &EXN_BOX) => {
            h.slots.first().cloned().unwrap_or(Value::Undefined)
        }
        _ => Value::Object(o),
    }
}

/// `WebAssembly.JSTag` of the VM (created on first use).
pub(crate) fn js_tag(vm: &mut Vm) -> Rc<TagInst> {
    if let Some(o) = vm.host_data.get(JSTAG_KEY).and_then(Value::as_object)
        && let Some(t) = traced::<TagInst>(vm, o)
    {
        return t;
    }
    let ty = crate::types::FuncType {
        params: Box::new([ValType::ExternRef]),
        results: Box::new([]),
    };
    let t = Rc::new(TagInst {
        sig: crate::runtime::sig_id(&ty),
        ty,
        js: true,
        obj: std::cell::Cell::new(None),
    });
    let o = tag_object(vm, &t, None);
    vm.host_data.insert(JSTAG_KEY, Value::Object(o));
    t
}

fn module_object(vm: &mut Vm, m: Rc<ModuleRt>, proto: Option<ObjRef>) -> ObjRef {
    let proto = proto.or_else(|| proto_of(vm, K_MODULE));
    let o = host_obj(vm, &MODULE_CLASS, proto);
    set_payload(vm, o, Box::new(ModulePayload(m)));
    o
}

/// HostEnsureCanCompileWasmBytes.
fn ensure_can_compile(vm: &mut Vm) -> JsResult<()> {
    match vm.code_generation_hook {
        Some(allow) => allow(vm, vm.realm, CodeGeneration::Wasm),
        None => Ok(()),
    }
}

/// The `WebAssembly.CompileError` of an embedder that refuses to compile a
/// module (see [`Vm::code_generation_hook`]).
pub fn compile_refused(vm: &mut Vm, message: &str) -> Throw {
    Throw::Value(new_error(vm, K_COMPILE_ERROR, message))
}

/// [`new_module_object`] for a script that asks for it.
fn checked_module_object(vm: &mut Vm, bytes: &[u8]) -> JsResult<ObjRef> {
    ensure_can_compile(vm)?;
    new_module_object(vm, bytes)
}

/// A `WebAssembly.Module` object for `bytes` (compiled with the VM's tier),
/// without asking [`Vm::code_generation_hook`].
pub fn new_module_object(vm: &mut Vm, bytes: &[u8]) -> JsResult<ObjRef> {
    match compile_module(vm, bytes) {
        Ok(m) => Ok(module_object(vm, m, None)),
        Err(e) => Err(compile_error(vm, &e)),
    }
}

/// The compiled module of a `WebAssembly.Module` object (for structured
/// cloning).
pub fn module_of_object(vm: &Vm, o: ObjRef) -> Option<Rc<ModuleRt>> {
    module_of(vm, &Value::Object(o))
}

/// A `WebAssembly.Module` object for an existing compiled module (for
/// structured cloning within an agent).
pub fn module_object_from(vm: &mut Vm, m: Rc<ModuleRt>) -> ObjRef {
    module_object(vm, m, None)
}

// --------------------------------------------------------- instantiate

/// Reads the imports of `m` from `import_object` and checks their types.
fn read_imports(vm: &mut Vm, m: &ModuleRt, import_object: &Value) -> JsResult<Vec<ExternVal>> {
    let module = &m.module;
    if !module.imports.is_empty() && !import_object.is_object() {
        return Err(vm.type_error("imports argument must be present and must be an object"));
    }
    let mut out = Vec::with_capacity(module.imports.len());
    for imp in &module.imports {
        let Some(io) = import_object.as_object() else {
            return Err(vm.type_error("imports argument must be an object"));
        };
        let mo = vm.get(io, &PropertyKey::from(imp.module.as_str()), import_object)?;
        let Some(moo) = mo.as_object() else {
            return Err(vm.type_error(&format!(
                "import module \"{}\" is not an object",
                imp.module
            )));
        };
        let v = vm.get(moo, &PropertyKey::from(imp.name.as_str()), &mo)?;
        vm.root(&v);
        let what = format!("import \"{}\" \"{}\"", imp.module, imp.name);
        match &imp.desc {
            ImportDesc::Func(ti) => {
                if !vm.is_callable(&v) {
                    return Err(link_error(vm, &format!("{what}: function expected")));
                }
                let ty = &m.canon_types[*ti as usize];
                let o = v.as_object().expect("callable object");
                let fi = match func_of_exported(vm, o) {
                    Some(fi) => {
                        if !crate::runtime::sig_matches(fi.sig, m.sigs[*ti as usize]) {
                            return Err(link_error(vm, &format!("{what}: signature mismatch")));
                        }
                        fi
                    }
                    None => Rc::new(FuncInst {
                        sig: m.sigs[*ti as usize],
                        ty: ty.clone(),
                        kind: FuncKind::Host { callable: v },
                        js: std::cell::Cell::new(None),
                    }),
                };
                out.push(ExternVal::Func(fi));
            }
            ImportDesc::Global(gt) => {
                let g = if let Some(g) = global_of(vm, &v) {
                    if !crate::runtime::global_matches(&g.ty, gt, &module.canon) {
                        return Err(link_error(vm, &format!("{what}: global type mismatch")));
                    }
                    g
                } else {
                    let gt = &GlobalType {
                        ty: m.canon_val(gt.ty),
                        mutable: gt.mutable,
                    };
                    let ok = match gt.ty {
                        ValType::I64 => matches!(v, Value::BigInt(_)),
                        ValType::I32 | ValType::F32 | ValType::F64 => {
                            matches!(v, Value::Number(_))
                        }
                        ValType::V128 => false,
                        ValType::Ref(r) => crate::canon::top(r.heap) != HeapType::Exn,
                    };
                    if !ok {
                        return Err(link_error(vm, &format!("{what}: global value expected")));
                    }
                    if gt.mutable {
                        return Err(link_error(
                            vm,
                            &format!(
                                "{what}: imported mutable global must be a WebAssembly.Global"
                            ),
                        ));
                    }
                    let mut s = [0u64; 2];
                    if let Err(e) = from_js(vm, gt.ty, &v, &mut s) {
                        if gt
                            .ty
                            .as_ref()
                            .is_some_and(|r| crate::canon::top(r.heap) == HeapType::Func)
                        {
                            return Err(link_error(vm, &format!("{what}: function expected")));
                        }
                        return Err(e);
                    }
                    let g = Rc::new(GlobalInst::new(*gt, s));
                    global_object(vm, &g, None);
                    g
                };
                out.push(ExternVal::Global(g));
            }
            ImportDesc::Memory(mt) => {
                let Some(mem) = memory_of(vm, &v) else {
                    return Err(link_error(vm, &format!("{what}: memory expected")));
                };
                let actual = mem.ty(vm);
                if actual.limits.is64 != mt.limits.is64 {
                    return Err(link_error(
                        vm,
                        &format!("{what}: memory address type mismatch"),
                    ));
                }
                if !limits_match(&actual.limits, &mt.limits) {
                    return Err(link_error(vm, &format!("{what}: memory size mismatch")));
                }
                out.push(ExternVal::Memory(mem));
            }
            ImportDesc::Table(tt) => {
                let Some(t) = table_of(vm, &v) else {
                    return Err(link_error(vm, &format!("{what}: table expected")));
                };
                let actual = t.ty();
                if actual.elem != m.canon_val(tt.elem)
                    || actual.limits.is64 != tt.limits.is64
                    || !limits_match(&actual.limits, &tt.limits)
                {
                    return Err(link_error(vm, &format!("{what}: table type mismatch")));
                }
                out.push(ExternVal::Table(t));
            }
            ImportDesc::Tag(ti) => {
                let Some(t) = tag_of(vm, &v) else {
                    return Err(link_error(vm, &format!("{what}: tag expected")));
                };
                if t.sig != m.sigs[*ti as usize] {
                    return Err(link_error(vm, &format!("{what}: tag type mismatch")));
                }
                out.push(ExternVal::Tag(t));
            }
        }
    }
    Ok(out)
}

/// Instantiates `m` with `import_object`, returning the Instance object.
fn instantiate_module(
    vm: &mut Vm,
    m: &Rc<ModuleRt>,
    import_object: &Value,
    proto: Option<ObjRef>,
) -> JsResult<ObjRef> {
    if !import_object.is_undefined() && !import_object.is_object() {
        return Err(vm.type_error("imports argument must be an object"));
    }
    let imports = read_imports(vm, m, import_object)?;
    let inst = match crate::runtime::instantiate(vm, m, imports) {
        Ok(i) => i,
        Err(InstantiateError::Resource(msg)) => return Err(vm.range_error(msg)),
        Err(InstantiateError::Exit(e)) => return Err(exit_to_throw(vm, e)),
    };
    let exports = exports_object(vm, &inst);
    let proto = proto.or_else(|| proto_of(vm, K_INSTANCE));
    let o = host_obj(vm, &INSTANCE_CLASS, proto);
    if let Some(h) = vm.host_data_mut(o) {
        h.slots.push(Value::Object(exports));
        h.slots
            .push(inst.anchor.get().map_or(Value::Undefined, Value::Object));
    }
    Ok(o)
}

fn exports_object(vm: &mut Vm, inst: &Rc<InstanceRt>) -> ObjRef {
    let o = vm.alloc(JsObject::new(None, ObjectKind::Ordinary));
    for e in &inst.module.module.exports {
        let v = match e.kind {
            ExternKind::Func => {
                let bits = inst.func_ref(vm, e.index);
                crate::runtime::ref_object(bits).unwrap_or(Value::Null)
            }
            ExternKind::Table => Value::Object(table_object(
                vm,
                &inst.tables[e.index as usize].clone(),
                None,
            )),
            ExternKind::Memory => Value::Object(memory_object(
                vm,
                &inst.mems[e.index as usize].clone(),
                None,
            )),
            ExternKind::Global => Value::Object(global_object(
                vm,
                &inst.globals[e.index as usize].clone(),
                None,
            )),
            ExternKind::Tag => {
                Value::Object(tag_object(vm, &inst.tags[e.index as usize].clone(), None))
            }
        };
        vm.define_value(o, e.name.as_str(), v, attrs::ENUMERABLE);
    }
    if let Some(obj) = vm.try_obj(o).is_some().then_some(o) {
        vm.obj_mut(obj).extensible = false;
    }
    inst.exports.set(Some(o));
    o
}

// ------------------------------------------------------------ namespace

fn ns_validate(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    require_args(vm, c, 1, "WebAssembly.validate")?;
    let bytes = buffer_source_bytes(vm, &c.arg(0))?;
    Ok(Value::Bool(ModuleRt::new(&bytes).is_ok()))
}

fn ns_compile(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let r = (|| {
        if c.args.is_empty() {
            return Err(vm.type_error("WebAssembly.compile: 1 argument required"));
        }
        let bytes = buffer_source_bytes(vm, &c.arg(0))?;
        Ok(Value::Object(checked_module_object(vm, &bytes)?))
    })();
    promise_with(vm, r)
}

fn ns_instantiate(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let src = c.arg(0);
    let imports = c.arg(1);
    let r = (|| {
        if let Some(m) = module_of(vm, &src) {
            let i = instantiate_module(vm, &m, &imports, None)?;
            let (p, resolve, _) = vm.new_intrinsic_capability();
            vm.call(&resolve, Value::Undefined, &[Value::Object(i)])?;
            return Ok(Pending(p));
        }
        if c.args.is_empty() {
            return Err(vm.type_error("WebAssembly.instantiate: 1 argument required"));
        }
        let bytes = buffer_source_bytes(vm, &src)?;
        let mo = checked_module_object(vm, &bytes)?;
        // The imports are read once compilation is done (in a later job).
        let (p, resolve, reject) = vm.new_intrinsic_capability();
        let job = vm.new_native_closure(
            instantiate_job,
            vec![Value::Object(mo), imports.clone(), resolve, reject],
            0,
        );
        vm.enqueue_job(oxide_js_vm::vm::Job::Callback {
            f: Value::Object(job),
            args: Vec::new(),
        });
        Ok(Pending(p))
    })();
    match r {
        Ok(Pending(p)) => Ok(p),
        Err(e) => promise_with(vm, Err(e)),
    }
}

/// A promise settled later.
struct Pending(Value);

/// The second half of `WebAssembly.instantiate(bytes, imports)`: reads the
/// imports, instantiates and settles the promise.
fn instantiate_job(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let s = vm.native_slots(c.callee).to_vec();
    let [mo, imports, resolve, reject] =
        <[Value; 4]>::try_from(s).map_err(|_| vm.type_error("bad job"))?;
    let r = (|| {
        let m = module_of(vm, &mo).expect("module");
        let inst = instantiate_module(vm, &m, &imports, None)?;
        let res = vm.new_object();
        vm.define_value(res, "module", mo.clone(), attrs::WEC);
        vm.define_value(res, "instance", Value::Object(inst), attrs::WEC);
        Ok(Value::Object(res))
    })();
    match r {
        Ok(v) => vm.call(&resolve, Value::Undefined, &[v])?,
        Err(Throw::Value(e)) => vm.call(&reject, Value::Undefined, &[e])?,
        Err(h) => return Err(h),
    };
    Ok(Value::Undefined)
}

// --------------------------------------------------------------- Module

fn module_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("WebAssembly.Module must be called with new"));
    };
    require_args(vm, c, 1, "WebAssembly.Module")?;
    let bytes = buffer_source_bytes(vm, &c.arg(0))?;
    ensure_can_compile(vm)?;
    let proto = proto_from_ctor(vm, nt, K_MODULE)?;
    match compile_module(vm, &bytes) {
        Ok(m) => Ok(Value::Object(module_object(vm, m, Some(proto)))),
        Err(e) => Err(compile_error(vm, &e)),
    }
}

fn this_module(vm: &mut Vm, v: &Value) -> JsResult<Rc<ModuleRt>> {
    module_of(vm, v).map_or_else(
        || Err(vm.type_error("argument is not a WebAssembly.Module")),
        Ok,
    )
}

fn desc_object(vm: &mut Vm, fields: &[(&str, Value)]) -> Value {
    let o = vm.new_object();
    for (k, v) in fields {
        vm.define_value(o, *k, v.clone(), attrs::WEC);
    }
    Value::Object(o)
}

fn module_exports(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    require_args(vm, c, 1, "WebAssembly.Module.exports")?;
    let m = this_module(vm, &c.arg(0))?;
    let mut items = Vec::new();
    for e in &m.module.exports {
        let d = desc_object(
            vm,
            &[
                ("name", Value::str(&e.name)),
                ("kind", Value::str(e.kind.name())),
            ],
        );
        items.push(d);
    }
    Ok(Value::Object(vm.new_array(items)))
}

fn module_imports(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    require_args(vm, c, 1, "WebAssembly.Module.imports")?;
    let m = this_module(vm, &c.arg(0))?;
    let mut items = Vec::new();
    for i in &m.module.imports {
        let kind = match i.desc {
            ImportDesc::Func(_) => "function",
            ImportDesc::Table(_) => "table",
            ImportDesc::Memory(_) => "memory",
            ImportDesc::Global(_) => "global",
            ImportDesc::Tag(_) => "tag",
        };
        let d = desc_object(
            vm,
            &[
                ("module", Value::str(&i.module)),
                ("name", Value::str(&i.name)),
                ("kind", Value::str(kind)),
            ],
        );
        items.push(d);
    }
    Ok(Value::Object(vm.new_array(items)))
}

fn module_custom_sections(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    require_args(vm, c, 2, "WebAssembly.Module.customSections")?;
    let m = this_module(vm, &c.arg(0))?;
    let name = vm.to_string(&c.arg(1))?;
    let mut items = Vec::new();
    for (n, data) in &m.module.customs {
        // Compared as UTF-16 (a lone surrogate never matches).
        if n.encode_utf16().eq(name.units().iter().copied()) {
            let proto = vm.intrinsics().array_buffer_prototype;
            let b = vm.alloc(JsObject::new(
                Some(proto),
                ObjectKind::ArrayBuffer(Box::new(oxide_js_vm::object::ArrayBufferData {
                    bytes: Some(data.clone()).into(),
                    max_len: None,
                    shared: false,
                    detach_key: Value::Undefined,
                })),
            ));
            items.push(Value::Object(b));
        }
    }
    Ok(Value::Object(vm.new_array(items)))
}

// ------------------------------------------------------------- Instance

fn instance_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("WebAssembly.Instance must be called with new"));
    };
    require_args(vm, c, 1, "WebAssembly.Instance")?;
    let m = this_module(vm, &c.arg(0))?;
    let proto = proto_from_ctor(vm, nt, K_INSTANCE)?;
    Ok(Value::Object(instantiate_module(
        vm,
        &m,
        &c.arg(1),
        Some(proto),
    )?))
}

fn instance_exports(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let Some(o) = is_class(vm, &c.this, &INSTANCE_CLASS) else {
        return Err(vm.type_error("not a WebAssembly.Instance"));
    };
    Ok(vm
        .host_data(o)
        .and_then(|h| h.slots.first().cloned())
        .unwrap_or(Value::Undefined))
}

// --------------------------------------------------------------- Memory

fn get_member(vm: &mut Vm, d: ObjRef, name: &str) -> R {
    vm.get(d, &PropertyKey::from(name), &Value::Object(d))
}

fn descriptor(vm: &mut Vm, v: &Value, what: &str) -> JsResult<Option<ObjRef>> {
    match v {
        Value::Undefined | Value::Null => Ok(None),
        Value::Object(o) => Ok(Some(*o)),
        _ => Err(vm.type_error(&format!("{what}: descriptor must be an object"))),
    }
}

fn memory_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("WebAssembly.Memory must be called with new"));
    };
    require_args(vm, c, 1, "WebAssembly.Memory")?;
    let d = descriptor(vm, &c.arg(0), "WebAssembly.Memory")?;
    let (initial, maximum, is64) = match d {
        Some(d) => {
            let is64 = address_type(vm, d, "WebAssembly.Memory")?;
            let i = get_member(vm, d, "initial")?;
            let initial = if i.is_undefined() {
                None
            } else {
                Some(address_value(vm, &i, is64, "initial")?)
            };
            let m = get_member(vm, d, "maximum")?;
            let maximum = if m.is_undefined() {
                None
            } else {
                Some(address_value(vm, &m, is64, "maximum")?)
            };
            let s = get_member(vm, d, "shared")?;
            if s.to_boolean() {
                return Err(vm.type_error("shared memories are not supported"));
            }
            (initial, maximum, is64)
        }
        None => (None, None, false),
    };
    let Some(initial) = initial else {
        return Err(vm.type_error("WebAssembly.Memory: 'initial' is required"));
    };
    let most = if is64 { MAX_PAGES64 } else { MAX_PAGES };
    if initial > most {
        return Err(vm.range_error("WebAssembly.Memory: initial is above the maximum size"));
    }
    if let Some(m) = maximum {
        if m > most {
            return Err(vm.range_error("WebAssembly.Memory: maximum is above the maximum size"));
        }
        if initial > m {
            return Err(vm.range_error("WebAssembly.Memory: initial is larger than maximum"));
        }
    }
    let proto = proto_from_ctor(vm, nt, K_MEMORY)?;
    let ty = MemType {
        limits: Limits {
            min: initial,
            max: maximum,
            shared: false,
            is64,
        },
    };
    let Some(mem) = MemoryInst::new(vm, &ty) else {
        return Err(vm.range_error("WebAssembly.Memory: could not allocate memory"));
    };
    Ok(Value::Object(memory_object(vm, &Rc::new(mem), Some(proto))))
}

fn this_memory(vm: &mut Vm, v: &Value) -> JsResult<Rc<MemoryInst>> {
    memory_of(vm, v).map_or_else(|| Err(vm.type_error("not a WebAssembly.Memory")), Ok)
}

fn memory_buffer(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let m = this_memory(vm, &c.this)?;
    Ok(Value::Object(m.buffer.get()))
}

fn memory_grow(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let m = this_memory(vm, &c.this)?;
    require_args(vm, c, 1, "WebAssembly.Memory.grow")?;
    let delta = address_value(vm, &c.arg(0), m.is64, "delta")?;
    match m.grow(vm, delta, true) {
        Some(old) => Ok(to_address_value(old, m.is64)),
        None => Err(vm.range_error("WebAssembly.Memory.grow: could not grow memory")),
    }
}

// ---------------------------------------------------------------- Table

/// The nullable abstract reference type a JS API type string names.
fn named_ref_type(s: &str) -> Option<ValType> {
    let h = match s {
        "anyfunc" | "funcref" => HeapType::Func,
        "externref" => HeapType::Extern,
        "anyref" => HeapType::Any,
        "eqref" => HeapType::Eq,
        "i31ref" => HeapType::I31,
        "structref" => HeapType::Struct,
        "arrayref" => HeapType::Array,
        "nullref" => HeapType::None,
        "nullfuncref" => HeapType::NoFunc,
        "nullexternref" => HeapType::NoExtern,
        _ => return None,
    };
    Some(ValType::Ref(crate::types::RefType::null(h)))
}

fn ref_type_of(vm: &mut Vm, v: &Value, what: &str) -> JsResult<ValType> {
    let s = vm.to_string(v)?.to_rust_string();
    match named_ref_type(&s) {
        Some(t) => Ok(t),
        None => Err(vm.type_error(&format!("{what}: invalid element type {s:?}"))),
    }
}

fn val_type_of(vm: &mut Vm, v: &Value) -> JsResult<ValType> {
    let s = vm.to_string(v)?.to_rust_string();
    Ok(match s.as_str() {
        "i32" => ValType::I32,
        "i64" => ValType::I64,
        "f32" => ValType::F32,
        "f64" => ValType::F64,
        "v128" => ValType::V128,
        s => match named_ref_type(s) {
            Some(t) => t,
            None => {
                return Err(vm.type_error(&format!("WebAssembly.Global: invalid value type {s:?}")));
            }
        },
    })
}

/// DefaultValue / ToWebAssemblyValue of an optional argument (an explicit
/// `undefined` counts as missing only with `undefined_is_missing`, as the
/// `Global` constructor does).
fn value_or_default(
    vm: &mut Vm,
    t: ValType,
    v: Option<&Value>,
    undefined_is_missing: bool,
) -> JsResult<[u64; 2]> {
    let mut s = [0u64; 2];
    match v {
        Some(v) if !(undefined_is_missing && v.is_undefined()) => from_js(vm, t, v, &mut s)?,
        _ => {
            if t == ValType::ExternRef || t == ValType::AnyRef {
                from_js(vm, t, &Value::Undefined, &mut s)?;
            }
        }
    }
    Ok(s)
}

fn table_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("WebAssembly.Table must be called with new"));
    };
    require_args(vm, c, 1, "WebAssembly.Table")?;
    let d = descriptor(vm, &c.arg(0), "WebAssembly.Table")?;
    let Some(d) = d else {
        return Err(vm.type_error("WebAssembly.Table: 'element' is required"));
    };
    let is64 = address_type(vm, d, "WebAssembly.Table")?;
    let e = get_member(vm, d, "element")?;
    if e.is_undefined() {
        return Err(vm.type_error("WebAssembly.Table: 'element' is required"));
    }
    let elem = ref_type_of(vm, &e, "WebAssembly.Table")?;
    let i = get_member(vm, d, "initial")?;
    if i.is_undefined() {
        return Err(vm.type_error("WebAssembly.Table: 'initial' is required"));
    }
    let initial = address_value(vm, &i, is64, "initial")?;
    let m = get_member(vm, d, "maximum")?;
    let maximum = if m.is_undefined() {
        None
    } else {
        Some(address_value(vm, &m, is64, "maximum")?)
    };
    if let Some(m) = maximum
        && initial > m
    {
        return Err(vm.range_error("WebAssembly.Table: initial is larger than maximum"));
    }
    let init = value_or_default(vm, elem, c.args.get(1), false)?;
    let proto = proto_from_ctor(vm, nt, K_TABLE)?;
    let ty = TableType {
        elem,
        limits: Limits {
            min: initial,
            max: maximum,
            shared: false,
            is64,
        },
    };
    let Some(t) = TableInst::new(&ty, init[0]) else {
        return Err(vm.range_error("WebAssembly.Table: table is too large"));
    };
    Ok(Value::Object(table_object(vm, &Rc::new(t), Some(proto))))
}

fn this_table(vm: &mut Vm, v: &Value) -> JsResult<Rc<TableInst>> {
    table_of(vm, v).map_or_else(|| Err(vm.type_error("not a WebAssembly.Table")), Ok)
}

fn table_length(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let t = this_table(vm, &c.this)?;
    Ok(to_address_value(u64::from(t.size()), t.is64))
}

fn table_grow(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let t = this_table(vm, &c.this)?;
    require_args(vm, c, 1, "WebAssembly.Table.grow")?;
    let delta = address_value(vm, &c.arg(0), t.is64, "delta")?;
    let init = value_or_default(vm, t.elem, c.args.get(1), false)?;
    match t.grow(delta, init[0]) {
        Some(old) => Ok(to_address_value(old, t.is64)),
        None => Err(vm.range_error("WebAssembly.Table.grow: could not grow table")),
    }
}

fn table_get(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let t = this_table(vm, &c.this)?;
    require_args(vm, c, 1, "WebAssembly.Table.get")?;
    let i = address_value(vm, &c.arg(0), t.is64, "index")?;
    let bits = usize::try_from(i)
        .ok()
        .and_then(|i| t.elems.borrow().get(i).copied());
    match bits {
        Some(b) => to_js(vm, t.elem, &[b]),
        None => Err(vm.range_error("WebAssembly.Table.get: index out of bounds")),
    }
}

fn table_set(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let t = this_table(vm, &c.this)?;
    require_args(vm, c, 1, "WebAssembly.Table.set")?;
    let i = address_value(vm, &c.arg(0), t.is64, "index")?;
    if i >= u64::from(t.size()) {
        return Err(vm.range_error("WebAssembly.Table.set: index out of bounds"));
    }
    let v = value_or_default(vm, t.elem, c.args.get(1), false)?;
    if let Some(e) = t.elems.borrow_mut().get_mut(i as usize) {
        *e = v[0];
    }
    Ok(Value::Undefined)
}

// --------------------------------------------------------------- Global

fn global_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("WebAssembly.Global must be called with new"));
    };
    require_args(vm, c, 1, "WebAssembly.Global")?;
    let d = descriptor(vm, &c.arg(0), "WebAssembly.Global")?;
    let Some(d) = d else {
        return Err(vm.type_error("WebAssembly.Global: 'value' is required"));
    };
    let mutable = get_member(vm, d, "mutable")?.to_boolean();
    let v = get_member(vm, d, "value")?;
    if v.is_undefined() {
        return Err(vm.type_error("WebAssembly.Global: 'value' is required"));
    }
    let ty = val_type_of(vm, &v)?;
    if ty == ValType::V128 {
        return Err(vm.type_error("WebAssembly.Global: v128 globals cannot be created from JS"));
    }
    let init = value_or_default(vm, ty, c.args.get(1), true)?;
    let proto = proto_from_ctor(vm, nt, K_GLOBAL)?;
    let g = Rc::new(GlobalInst::new(GlobalType { ty, mutable }, init));
    Ok(Value::Object(global_object(vm, &g, Some(proto))))
}

fn this_global(vm: &mut Vm, v: &Value) -> JsResult<Rc<GlobalInst>> {
    global_of(vm, v).map_or_else(|| Err(vm.type_error("not a WebAssembly.Global")), Ok)
}

fn global_value(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let g = this_global(vm, &c.this)?;
    to_js(vm, g.ty.ty, &[g.lo.get(), g.hi.get()])
}

fn global_set_value(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let g = this_global(vm, &c.this)?;
    if !g.ty.mutable {
        return Err(vm.type_error("WebAssembly.Global: cannot set an immutable global"));
    }
    let mut s = [0u64; 2];
    from_js(vm, g.ty.ty, &c.arg(0), &mut s)?;
    g.lo.set(s[0]);
    g.hi.set(s[1]);
    Ok(Value::Undefined)
}

// ------------------------------------------------------ tags, exceptions

fn tag_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("WebAssembly.Tag must be called with new"));
    };
    require_args(vm, c, 1, "WebAssembly.Tag")?;
    let Some(d) = descriptor(vm, &c.arg(0), "WebAssembly.Tag")? else {
        return Err(vm.type_error("WebAssembly.Tag: 'parameters' is required"));
    };
    let p = get_member(vm, d, "parameters")?;
    if p.is_undefined() {
        return Err(vm.type_error("WebAssembly.Tag: 'parameters' is required"));
    }
    let list = vm.iterate_to_list(&p)?;
    let mut params = Vec::with_capacity(list.len());
    for v in &list {
        params.push(val_type_of(vm, v)?);
    }
    let proto = proto_from_ctor(vm, nt, K_TAG)?;
    let t = Rc::new(TagInst::new(crate::types::FuncType {
        params: params.into(),
        results: Box::new([]),
    }));
    Ok(Value::Object(tag_object(vm, &t, Some(proto))))
}

fn this_tag(vm: &mut Vm, v: &Value) -> JsResult<Rc<TagInst>> {
    tag_of(vm, v).map_or_else(|| Err(vm.type_error("not a WebAssembly.Tag")), Ok)
}

/// `Tag.prototype.type()` (type reflection): `{ parameters }`.
fn tag_type(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let t = this_tag(vm, &c.this)?;
    let names: Vec<Value> =
        t.ty.params
            .iter()
            .map(|p| {
                Value::str(if *p == ValType::FuncRef {
                    "anyfunc"
                } else {
                    p.name()
                })
            })
            .collect();
    let a = Value::Object(vm.new_array(names));
    Ok(desc_object(vm, &[("parameters", a)]))
}

fn exception_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("WebAssembly.Exception must be called with new"));
    };
    require_args(vm, c, 2, "WebAssembly.Exception")?;
    let tag = this_tag(vm, &c.arg(0))?;
    if tag.js {
        return Err(vm.type_error(
            "WebAssembly.Exception: WebAssembly.JSTag cannot be used to create exceptions",
        ));
    }
    let list = vm.iterate_to_list(&c.arg(1))?;
    if list.len() != tag.ty.params.len() {
        return Err(
            vm.type_error("WebAssembly.Exception: the payload does not match the tag's parameters")
        );
    }
    let mut vals = vec![0u64; tag.ty.param_slots() as usize];
    let mut s = 0;
    for (t, v) in tag.ty.params.iter().zip(&list) {
        if *t == ValType::V128 {
            return Err(vm.type_error("v128 values cannot be passed from JavaScript"));
        }
        from_js(vm, *t, v, &mut vals[s..])?;
        s += t.slots() as usize;
    }
    let proto = proto_from_ctor(vm, nt, K_EXCEPTION)?;
    let o = new_exception(vm, &tag, vals.into(), Some(proto));
    if let Value::Object(opts) = c.arg(2) {
        let trace = get_member(vm, opts, "traceStack")?;
        if trace.to_boolean() {
            let e = vm.new_error_object(vm.intrinsics().error_prototype);
            let k = PropertyKey::from_static("stack");
            let st = vm.get(e, &k, &Value::Object(e))?;
            vm.define_value(o, "stack", st, attrs::WC);
        }
    }
    Ok(Value::Object(o))
}

fn this_exception(vm: &mut Vm, v: &Value) -> JsResult<(Rc<TagInst>, Box<[u64]>)> {
    exception_parts(vm, v).map_or_else(|| Err(vm.type_error("not a WebAssembly.Exception")), Ok)
}

fn exception_get_arg(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (tag, vals) = this_exception(vm, &c.this)?;
    require_args(vm, c, 2, "WebAssembly.Exception.getArg")?;
    let t = this_tag(vm, &c.arg(0))?;
    if !Rc::ptr_eq(&t, &tag) {
        return Err(vm.type_error("WebAssembly.Exception.getArg: tag mismatch"));
    }
    let n = vm.to_number(&c.arg(1))?;
    if !n.is_finite() || n < 0.0 || n.trunc() >= tag.ty.params.len() as f64 {
        return Err(vm.range_error("WebAssembly.Exception.getArg: index out of range"));
    }
    let i = n.trunc() as usize;
    let s: u32 = tag.ty.params[..i].iter().map(|t| t.slots()).sum();
    to_js(vm, tag.ty.params[i], &vals[s as usize..])
}

fn exception_is(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (tag, _) = this_exception(vm, &c.this)?;
    require_args(vm, c, 1, "WebAssembly.Exception.is")?;
    let t = this_tag(vm, &c.arg(0))?;
    Ok(Value::Bool(Rc::ptr_eq(&t, &tag)))
}

// --------------------------------------------------------------- errors

fn error_ctor(vm: &mut Vm, c: &CallCtx<'_>, key: &'static str) -> R {
    let nt = c.new_target.unwrap_or(c.callee);
    let proto = proto_from_ctor(vm, nt, key)?;
    let o = vm.new_error_object(proto);
    let msg = c.arg(0);
    if !msg.is_undefined() {
        let s = vm.to_string(&msg)?;
        vm.define_value(o, "message", Value::String(s), attrs::WC);
    }
    if let Value::Object(opts) = c.arg(1) {
        let k = PropertyKey::from_static("cause");
        if vm.has_property(opts, &k)? {
            let cause = vm.get(opts, &k, &c.arg(1))?;
            vm.define_value(o, "cause", cause, attrs::WC);
        }
    }
    Ok(Value::Object(o))
}

fn compile_error_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    error_ctor(vm, c, K_COMPILE_ERROR)
}
fn link_error_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    error_ctor(vm, c, K_LINK_ERROR)
}
fn runtime_error_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    error_ctor(vm, c, K_RUNTIME_ERROR)
}

// -------------------------------------------------------------- install

fn make_class(
    vm: &mut Vm,
    ns: ObjRef,
    name: &'static str,
    key: &'static str,
    f: oxide_js_vm::NativeFn,
) -> (ObjRef, ObjRef) {
    let proto = vm.new_object();
    let ctor = vm.new_native(name, 1, f, true);
    vm.define_value(ctor, "prototype", Value::Object(proto), 0);
    vm.define_value(proto, "constructor", Value::Object(ctor), attrs::WC);
    vm.define_value(ns, name, Value::Object(ctor), attrs::WC);
    to_string_tag(vm, proto, &format!("WebAssembly.{name}"));
    vm.intrinsics_mut().extra.insert(key, proto);
    (ctor, proto)
}

/// Installs the `WebAssembly` namespace into the current realm.
pub fn install(vm: &mut Vm) {
    let ns = vm.new_object();
    to_string_tag(vm, ns, "WebAssembly");
    vm.intrinsics_mut().extra.insert(K_NS, ns);
    define_method(vm, ns, "validate", 1, ns_validate);
    define_method(vm, ns, "compile", 1, ns_compile);
    define_method(vm, ns, "instantiate", 1, ns_instantiate);

    let (module, _) = make_class(vm, ns, "Module", K_MODULE, module_ctor);
    define_method(vm, module, "exports", 1, module_exports);
    define_method(vm, module, "imports", 1, module_imports);
    define_method(vm, module, "customSections", 2, module_custom_sections);

    let (_, ip) = make_class(vm, ns, "Instance", K_INSTANCE, instance_ctor);
    define_attr(vm, ip, "exports", instance_exports, None);

    let (_, mp) = make_class(vm, ns, "Memory", K_MEMORY, memory_ctor);
    define_method(vm, mp, "grow", 1, memory_grow);
    define_attr(vm, mp, "buffer", memory_buffer, None);

    let (_, tp) = make_class(vm, ns, "Table", K_TABLE, table_ctor);
    define_method(vm, tp, "grow", 1, table_grow);
    define_method(vm, tp, "get", 1, table_get);
    define_method(vm, tp, "set", 1, table_set);
    define_attr(vm, tp, "length", table_length, None);

    let (_, gp) = make_class(vm, ns, "Global", K_GLOBAL, global_ctor);
    define_method(vm, gp, "valueOf", 0, global_value);
    define_attr(vm, gp, "value", global_value, Some(global_set_value));

    let (_, tgp) = make_class(vm, ns, "Tag", K_TAG, tag_ctor);
    define_method(vm, tgp, "type", 0, tag_type);
    let (exn, ep) = make_class(vm, ns, "Exception", K_EXCEPTION, exception_ctor);
    vm.define_value(exn, "length", Value::Number(2.0), attrs::CONFIGURABLE);
    define_method(vm, ep, "getArg", 2, exception_get_arg);
    define_method(vm, ep, "is", 1, exception_is);
    // A realm's JSTag: one per VM (tags compare by identity).
    let jt = js_tag(vm);
    let jo = tag_object(vm, &jt, None);
    vm.define_value(ns, "JSTag", Value::Object(jo), attrs::WC);

    let error = vm.intrinsics().error;
    let error_proto = vm.intrinsics().error_prototype;
    for (name, key, f) in [
        (
            "CompileError",
            K_COMPILE_ERROR,
            compile_error_ctor as oxide_js_vm::NativeFn,
        ),
        ("LinkError", K_LINK_ERROR, link_error_ctor),
        ("RuntimeError", K_RUNTIME_ERROR, runtime_error_ctor),
    ] {
        let proto = vm.new_object_with(Some(error_proto), ObjectKind::Ordinary);
        let ctor = vm.new_native(name, 1, f, true);
        vm.set_proto_raw(ctor, Some(error));
        vm.define_value(ctor, "prototype", Value::Object(proto), 0);
        vm.define_value(proto, "constructor", Value::Object(ctor), attrs::WC);
        vm.define_value(proto, "name", Value::str(name), attrs::WC);
        vm.define_value(proto, "message", Value::str(""), attrs::WC);
        vm.define_value(ns, name, Value::Object(ctor), attrs::WC);
        vm.intrinsics_mut().extra.insert(key, proto);
    }
    let g = vm.current_realm().global;
    vm.define_value(g, "WebAssembly", Value::Object(ns), attrs::WC);
}
