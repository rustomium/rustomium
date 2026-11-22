//! Objects and their internal slots.

use std::collections::VecDeque;
use std::rc::Rc;

use oxide_js_bytecode::CodeBlock;

use crate::bigint::BigInt;
use crate::interp::Frame;
use crate::props::PropertyDescriptor;
use crate::shape::PropertyMap;
use crate::value::{EnvRef, JsStr, ObjRef, PropertyKey, Symbol, Value};
use crate::vm::{JsResult, Vm};

/// Index of a realm in [`Vm::realms`].
pub type RealmId = u32;

/// Arguments of a native function call.
#[derive(Debug)]
pub struct CallCtx<'a> {
    /// The `this` value.
    pub this: Value,
    /// Arguments.
    pub args: &'a [Value],
    /// `new.target` for `[[Construct]]`, `None` for `[[Call]]`.
    pub new_target: Option<ObjRef>,
    /// The function object being called.
    pub callee: ObjRef,
}

impl CallCtx<'_> {
    /// Argument `i`, or undefined.
    pub fn arg(&self, i: usize) -> Value {
        self.args.get(i).cloned().unwrap_or(Value::Undefined)
    }
}

/// A native (Rust) function.
pub type NativeFn = fn(&mut Vm, &CallCtx<'_>) -> JsResult<Value>;

/// A bytecode closure.
#[derive(Debug)]
pub struct FunctionData {
    /// Code.
    pub code: Rc<CodeBlock>,
    /// Captured environment.
    pub env: EnvRef,
    /// `[[Realm]]`.
    pub realm: RealmId,
    /// `[[HomeObject]]`.
    pub home: Option<ObjRef>,
    /// Class constructors: instance field initializer closure.
    pub fields: Option<ObjRef>,
    /// Class constructors: instance private methods/accessors.
    pub private_methods: Vec<(Symbol, PrivateElement)>,
    /// Script or module that defined the function (`[[ScriptOrModule]]`).
    pub script_or_module: Option<u32>,
}

/// A built-in function.
#[derive(Debug)]
pub struct NativeData {
    /// Behaviour.
    pub f: NativeFn,
    /// `[[Realm]]`.
    pub realm: RealmId,
    /// Has `[[Construct]]`.
    pub is_constructor: bool,
    /// Captured values (closures created by the engine, e.g. promise
    /// resolving functions).
    pub slots: Vec<Value>,
}

/// A bound function exotic object.
#[derive(Debug)]
pub struct BoundData {
    /// `[[BoundTargetFunction]]`.
    pub target: ObjRef,
    /// `[[BoundThis]]`.
    pub this: Value,
    /// `[[BoundArguments]]`.
    pub args: Vec<Value>,
}

/// A private element.
#[derive(Debug, Clone)]
pub enum PrivateElement {
    /// Field.
    Field(Value),
    /// Method.
    Method(ObjRef),
    /// Accessor.
    Accessor(Option<ObjRef>, Option<ObjRef>),
}

/// Mapped arguments object state.
#[derive(Debug)]
pub struct ArgumentsData {
    /// The function's environment holding the parameters.
    pub env: EnvRef,
    /// Environment slot per argument index (`u32::MAX` = unmapped).
    pub map: Vec<u32>,
}

/// Map/Set storage preserving insertion order with tombstones (so
/// iterators stay valid while entries are deleted).
#[derive(Debug, Default)]
pub struct MapData {
    /// Entries (`None` = deleted).
    pub entries: Vec<Option<(Value, Value)>>,
    /// Hash index from key to entry position.
    pub index: oxide_js_bytecode::hash::FastHashMap<MapKey, usize>,
    /// Live entries.
    pub size: usize,
}

/// A hashable key for Map/Set (SameValueZero).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MapKey {
    /// undefined
    Undefined,
    /// null
    Null,
    /// Boolean.
    Bool(bool),
    /// Number bits (canonical NaN, +0 for -0).
    Number(u64),
    /// String.
    String(JsStr),
    /// Symbol.
    Symbol(Symbol),
    /// BigInt (decimal string).
    BigInt(String),
    /// Object.
    Object(ObjRef),
}

impl MapKey {
    /// The key for a value under SameValueZero.
    pub fn from_value(v: &Value) -> MapKey {
        match v {
            Value::Undefined | Value::Empty => MapKey::Undefined,
            Value::Null => MapKey::Null,
            Value::Bool(b) => MapKey::Bool(*b),
            Value::Number(n) => {
                let n = if *n == 0.0 { 0.0 } else { *n };
                MapKey::Number(if n.is_nan() {
                    f64::NAN.to_bits()
                } else {
                    n.to_bits()
                })
            }
            Value::String(s) => MapKey::String(s.clone()),
            Value::Symbol(s) => MapKey::Symbol(s.clone()),
            Value::BigInt(b) => MapKey::BigInt(b.to_string_radix(10)),
            Value::Object(o) => MapKey::Object(*o),
        }
    }
}

impl MapData {
    /// Looks up a key.
    pub fn get(&self, key: &Value) -> Option<&Value> {
        let i = *self.index.get(&MapKey::from_value(key))?;
        self.entries[i].as_ref().map(|(_, v)| v)
    }

    /// Whether a key is present.
    pub fn has(&self, key: &Value) -> bool {
        self.index.contains_key(&MapKey::from_value(key))
    }

    /// Inserts or updates.
    pub fn set(&mut self, key: Value, value: Value) {
        let k = MapKey::from_value(&key);
        if let Some(&i) = self.index.get(&k) {
            if let Some(e) = &mut self.entries[i] {
                e.1 = value;
            }
            return;
        }
        // Normalize -0 to +0 as required for Map/Set keys.
        let key = match key {
            Value::Number(n) if n == 0.0 && n.is_sign_negative() => Value::Number(0.0),
            k => k,
        };
        self.index.insert(k, self.entries.len());
        self.entries.push(Some((key, value)));
        self.size += 1;
    }

    /// Removes a key; returns whether it was present.
    pub fn delete(&mut self, key: &Value) -> bool {
        match self.index.remove(&MapKey::from_value(key)) {
            Some(i) => {
                self.entries[i] = None;
                self.size -= 1;
                true
            }
            None => false,
        }
    }

    /// Removes everything (existing iterators see the end).
    pub fn clear(&mut self) {
        self.entries.fill(None);
        self.index.clear();
        self.size = 0;
    }
}

/// Promise states.
#[derive(Debug, Clone)]
pub enum PromiseState {
    /// Pending.
    Pending,
    /// Fulfilled with a value.
    Fulfilled(Value),
    /// Rejected with a reason.
    Rejected(Value),
}

/// A promise reaction record.
#[derive(Debug, Clone)]
pub struct Reaction {
    /// Derived promise capability (promise, resolve, reject), if any.
    pub capability: Option<(Value, Value, Value)>,
    /// Fulfill (true) or reject handler.
    pub fulfill: bool,
    /// The handler (`None` = identity / thrower).
    pub handler: Option<Value>,
}

/// Promise internal slots.
#[derive(Debug)]
pub struct PromiseData {
    /// `[[PromiseState]]` and result.
    pub state: PromiseState,
    /// Pending reactions.
    pub reactions: Vec<Reaction>,
    /// `[[PromiseIsHandled]]`.
    pub handled: bool,
}

/// Proxy internal slots (`None` after revocation).
#[derive(Debug)]
pub struct ProxyData {
    /// `[[ProxyTarget]]`.
    pub target: Option<ObjRef>,
    /// `[[ProxyHandler]]`.
    pub handler: Option<ObjRef>,
    /// Target is callable.
    pub callable: bool,
    /// Target is a constructor.
    pub constructor: bool,
}

/// Generator states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenState {
    /// Created, not started.
    SuspendedStart,
    /// Suspended at a yield.
    SuspendedYield,
    /// Running.
    Executing,
    /// Async generators: awaiting a `return` value.
    AwaitingReturn,
    /// Finished.
    Completed,
}

/// Completion kinds for resumption.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeKind {
    /// `next(v)`.
    Next,
    /// `throw(v)`.
    Throw,
    /// `return(v)`.
    Return,
}

/// A queued async generator request.
#[derive(Debug, Clone)]
pub struct AsyncGenRequest {
    /// Completion kind.
    pub kind: ResumeKind,
    /// Completion value.
    pub value: Value,
    /// Capability (promise, resolve, reject).
    pub capability: (Value, Value, Value),
}

/// Generator / async function / async generator coroutine state.
#[derive(Debug)]
pub struct CoroutineData {
    /// State.
    pub state: GenState,
    /// Suspended frame.
    pub frame: Option<Box<Frame>>,
    /// Async function: its promise capability (promise, resolve, reject).
    pub capability: Option<(Value, Value, Value)>,
    /// Async generators: request queue.
    pub queue: VecDeque<AsyncGenRequest>,
    /// Kind of coroutine.
    pub kind: CoroutineKind,
    /// Module evaluation coroutine: module index.
    pub module: Option<u32>,
}

/// Kinds of coroutines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoroutineKind {
    /// Generator object.
    Generator,
    /// Async function activation.
    AsyncFunction,
    /// Async generator object.
    AsyncGenerator,
}

/// ArrayBuffer storage.
#[derive(Debug)]
pub struct ArrayBufferData {
    /// Bytes (`None` = detached).
    pub bytes: Option<Vec<u8>>,
    /// `[[ArrayBufferMaxByteLength]]` for resizable buffers.
    pub max_len: Option<usize>,
    /// SharedArrayBuffer.
    pub shared: bool,
    /// `[[ArrayBufferDetachKey]]` is not undefined (non-detachable host buffers).
    pub detach_key: Value,
}

/// Typed array element types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypedKind {
    /// Int8Array.
    Int8,
    /// Uint8Array.
    Uint8,
    /// Uint8ClampedArray.
    Uint8Clamped,
    /// Int16Array.
    Int16,
    /// Uint16Array.
    Uint16,
    /// Int32Array.
    Int32,
    /// Uint32Array.
    Uint32,
    /// Float16Array.
    Float16,
    /// Float32Array.
    Float32,
    /// Float64Array.
    Float64,
    /// BigInt64Array.
    BigInt64,
    /// BigUint64Array.
    BigUint64,
}

impl TypedKind {
    /// Element size in bytes.
    pub fn size(self) -> usize {
        match self {
            TypedKind::Int8 | TypedKind::Uint8 | TypedKind::Uint8Clamped => 1,
            TypedKind::Int16 | TypedKind::Uint16 | TypedKind::Float16 => 2,
            TypedKind::Int32 | TypedKind::Uint32 | TypedKind::Float32 => 4,
            TypedKind::Float64 | TypedKind::BigInt64 | TypedKind::BigUint64 => 8,
        }
    }

    /// Whether elements are BigInts.
    pub fn is_bigint(self) -> bool {
        matches!(self, TypedKind::BigInt64 | TypedKind::BigUint64)
    }

    /// The constructor name.
    pub fn name(self) -> &'static str {
        match self {
            TypedKind::Int8 => "Int8Array",
            TypedKind::Uint8 => "Uint8Array",
            TypedKind::Uint8Clamped => "Uint8ClampedArray",
            TypedKind::Int16 => "Int16Array",
            TypedKind::Uint16 => "Uint16Array",
            TypedKind::Int32 => "Int32Array",
            TypedKind::Uint32 => "Uint32Array",
            TypedKind::Float16 => "Float16Array",
            TypedKind::Float32 => "Float32Array",
            TypedKind::Float64 => "Float64Array",
            TypedKind::BigInt64 => "BigInt64Array",
            TypedKind::BigUint64 => "BigUint64Array",
        }
    }
}

/// Typed array internal slots.
#[derive(Debug)]
pub struct TypedArrayData {
    /// Element type.
    pub kind: TypedKind,
    /// `[[ViewedArrayBuffer]]`.
    pub buffer: ObjRef,
    /// `[[ByteOffset]]`.
    pub offset: usize,
    /// `[[ArrayLength]]` (`None` = length-tracking).
    pub length: Option<usize>,
}

/// DataView internal slots.
#[derive(Debug)]
pub struct DataViewData {
    /// `[[ViewedArrayBuffer]]`.
    pub buffer: ObjRef,
    /// `[[ByteOffset]]`.
    pub offset: usize,
    /// `[[ByteLength]]` (`None` = length-tracking).
    pub length: Option<usize>,
}

/// Module namespace exotic object.
#[derive(Debug)]
pub struct NamespaceData {
    /// Module index.
    pub module: u32,
    /// Sorted export names.
    pub exports: Vec<JsStr>,
}

/// for-in iterator state.
#[derive(Debug)]
pub struct ForInData {
    /// Current object.
    pub object: Option<ObjRef>,
    /// Keys of the current object still to visit.
    pub keys: VecDeque<Value>,
    /// Keys already visited.
    pub visited: oxide_js_bytecode::hash::FastHashSet<crate::object::MapKey>,
    /// Whether keys of `object` have been collected.
    pub fetched: bool,
    /// The prototype chain of `object` has no enumerable properties: its
    /// keys are the last ones and no shadowing bookkeeping is needed.
    pub last: bool,
}

/// Object kinds ([§10.4 exotic objects](https://tc39.es/ecma262/#sec-built-in-exotic-object-internal-methods-and-slots)
/// and internal slots of built-ins).
#[derive(Debug)]
pub enum ObjectKind {
    /// Ordinary object.
    Ordinary,
    /// Array exotic object.
    Array {
        /// `length`.
        length: u32,
        /// Whether `length` is writable.
        length_writable: bool,
    },
    /// Bytecode function.
    Function(Box<FunctionData>),
    /// Built-in function.
    Native(Box<NativeData>),
    /// Bound function.
    Bound(Box<BoundData>),
    /// Error instance (`[[ErrorData]]`, with the stack captured at
    /// creation).
    Error(Option<Box<crate::stack::ErrorStack>>),
    /// Boolean wrapper.
    Boolean(bool),
    /// Number wrapper.
    Number(f64),
    /// String exotic object.
    String(JsStr),
    /// Symbol wrapper.
    Symbol(Symbol),
    /// BigInt wrapper.
    BigInt(Rc<BigInt>),
    /// Date (`[[DateValue]]`).
    Date(f64),
    /// RegExp (`[[OriginalSource]]`, `[[OriginalFlags]]`, compiled matcher).
    RegExp(Box<RegExpData>),
    /// Arguments exotic object (mapped when `Some`).
    Arguments(Option<Box<ArgumentsData>>),
    /// Map.
    Map(Box<MapData>),
    /// Set.
    Set(Box<MapData>),
    /// WeakMap (an ephemeron table: see `Vm::collect_garbage`).
    WeakMap(Box<MapData>),
    /// WeakSet (keys held weakly).
    WeakSet(Box<MapData>),
    /// WeakRef target.
    WeakRef(Value),
    /// FinalizationRegistry cleanup callback and cells.
    FinalizationRegistry(Value, Vec<(Value, Value, Value)>),
    /// Promise.
    Promise(Box<PromiseData>),
    /// Proxy exotic object.
    Proxy(Box<ProxyData>),
    /// ArrayBuffer / SharedArrayBuffer.
    ArrayBuffer(Box<ArrayBufferData>),
    /// Typed array.
    TypedArray(Box<TypedArrayData>),
    /// DataView.
    DataView(Box<DataViewData>),
    /// Generator / async function / async generator.
    Coroutine(Box<CoroutineData>),
    /// for-in iterator.
    ForIn(Box<ForInData>),
    /// Module namespace.
    Namespace(Box<NamespaceData>),
    /// Generic internal slots for built-ins (`tag` identifies the kind).
    Slots(u32, Vec<Value>),
    /// An embedder ("host") object, e.g. a DOM platform object.
    Host(Box<HostData>),
}

/// Data of an embedder-defined ("host") object: platform objects such as
/// DOM wrappers ([`ObjectKind::Host`]).
///
/// A host object behaves like an ordinary object unless its
/// [`HostClass::exotic`] hooks are set, in which case those hooks are
/// consulted first by the object internal methods (WebIDL legacy platform
/// objects with indexed / named properties).
#[derive(Debug)]
pub struct HostData {
    /// The object's class (for brand checks and exotic behaviour).
    pub class: &'static HostClass,
    /// An embedder-defined id of an external resource (e.g. a DOM node)
    /// that this object keeps alive. It is reported to
    /// [`GcHooks::trace_external`](crate::vm::GcHooks::trace_external)
    /// whenever the object is marked.
    pub external: Option<u64>,
    /// JS values held by the object (traced).
    pub slots: Vec<Value>,
    /// Arbitrary Rust data (traced through [`HostPayload::trace`]).
    pub payload: Option<Box<dyn HostPayload>>,
}

impl HostData {
    /// A host object of `class` with no external id, slots or payload.
    pub fn new(class: &'static HostClass) -> HostData {
        HostData {
            class,
            external: None,
            slots: Vec::new(),
            payload: None,
        }
    }

    /// The payload, downcast to `T`.
    pub fn payload<T: HostPayload>(&self) -> Option<&T> {
        let p: &dyn std::any::Any = self.payload.as_deref()?;
        p.downcast_ref()
    }

    /// The payload, downcast to `T`, mutably.
    pub fn payload_mut<T: HostPayload>(&mut self) -> Option<&mut T> {
        let p: &mut dyn std::any::Any = self.payload.as_deref_mut()?;
        p.downcast_mut()
    }
}

/// Rust data attached to a host object.
pub trait HostPayload: std::any::Any + std::fmt::Debug {
    /// Reports every JS value held by the payload.
    fn trace(&self, _mark: &mut dyn FnMut(&Value)) {}
    /// Reports every external id held by the payload (see
    /// [`HostData::external`]).
    fn externals(&self, _report: &mut dyn FnMut(u64)) {}
}

/// A class of host objects. Usually a `static` generated from WebIDL.
#[derive(Debug)]
pub struct HostClass {
    /// The class (interface) name.
    pub name: &'static str,
    /// The parent class (inherited interface), for brand checks.
    pub parent: Option<&'static HostClass>,
    /// Exotic internal-method hooks (`None` = ordinary behaviour).
    pub exotic: Option<HostExotic>,
}

impl HostClass {
    /// Whether this class is `other` or inherits from it.
    pub fn is_a(&'static self, other: &'static HostClass) -> bool {
        let mut cur = Some(self);
        while let Some(c) = cur {
            if std::ptr::eq(c, other) {
                return true;
            }
            cur = c.parent;
        }
        false
    }
}

/// Exotic hooks of a host class, consulted before the ordinary internal
/// methods. Each hook returning `None` falls back to ordinary behaviour.
#[derive(Debug, Clone, Copy)]
pub struct HostExotic {
    /// `[[GetOwnProperty]]` for exotic keys. The flag is
    /// `ignoreNamedProps` (true when called from `[[Set]]`).
    pub get_own: fn(&mut Vm, ObjRef, &PropertyKey, bool) -> JsResult<Option<PropertyDescriptor>>,
    /// `[[DefineOwnProperty]]`.
    pub define_own:
        fn(&mut Vm, ObjRef, &PropertyKey, &PropertyDescriptor) -> JsResult<Option<bool>>,
    /// `[[Set]]` when the receiver is the object itself (indexed / named
    /// setters).
    pub set: fn(&mut Vm, ObjRef, &PropertyKey, &Value) -> JsResult<Option<bool>>,
    /// `[[Delete]]`.
    pub delete: fn(&mut Vm, ObjRef, &PropertyKey) -> JsResult<Option<bool>>,
    /// The exotic own keys, listed before the ordinary own keys.
    pub own_keys: fn(&mut Vm, ObjRef) -> JsResult<Vec<PropertyKey>>,
    /// `[[PreventExtensions]]` fails (legacy platform objects).
    pub prevent_extensions_fails: bool,
}

/// RegExp internal slots.
#[derive(Debug)]
pub struct RegExpData {
    /// `[[OriginalSource]]`.
    pub source: JsStr,
    /// `[[OriginalFlags]]`.
    pub flags: JsStr,
    /// Compiled matcher (opaque to the VM; set by the builtins).
    pub matcher: Option<Rc<dyn std::any::Any>>,
    /// `[[Realm]]` for legacy features.
    pub legacy: bool,
}

/// An object.
#[derive(Debug)]
pub struct JsObject {
    /// `[[Prototype]]`.
    pub proto: Option<ObjRef>,
    /// `[[Extensible]]`.
    pub extensible: bool,
    /// Own properties.
    pub props: PropertyMap,
    /// Internal slots / exotic behaviour.
    pub kind: ObjectKind,
    /// `[[PrivateElements]]`.
    pub privates: Vec<(Symbol, PrivateElement)>,
    /// `[[IsHTMLDDA]]`.
    pub html_dda: bool,
}

impl JsObject {
    /// A new extensible object.
    pub fn new(proto: Option<ObjRef>, kind: ObjectKind) -> JsObject {
        JsObject {
            proto,
            extensible: true,
            props: PropertyMap::default(),
            kind,
            privates: Vec::new(),
            html_dda: false,
        }
    }

    /// Whether the object is callable.
    pub fn is_callable(&self) -> bool {
        match &self.kind {
            ObjectKind::Function(_) | ObjectKind::Native(_) | ObjectKind::Bound(_) => true,
            ObjectKind::Proxy(p) => p.callable,
            _ => false,
        }
    }
}

/// Tags of [`ObjectKind::Slots`] objects created by the VM. Built-ins use
/// tags from 100 on.
pub mod tags {
    /// `[[AlreadyResolved]]` record shared by promise resolving functions.
    pub const RESOLVE_RECORD: u32 = 1;
    /// Async-from-sync iterator: [sync iterator, next method].
    pub const ASYNC_FROM_SYNC: u32 = 2;
    /// Array iterator (created by the built-ins): [target (undefined once
    /// exhausted), next index, kind (0 keys, 1 values, 2 entries)]. The
    /// interpreter steps `for (x of array)` loops over it directly.
    pub const ARRAY_ITERATOR: u32 = 100;
}
