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
    /// Script or module that defined the function (`[[ScriptOrModule]]`).
    pub script_or_module: Option<u32>,
    /// What only class constructors with instance fields or private
    /// methods have (out of line: closures are created often, and a
    /// smaller `FunctionData` is less to write, copy and drop).
    pub class: Option<Box<ClassElements>>,
}

/// The instance elements of a class constructor (see [`FunctionData`]).
#[derive(Debug, Default)]
pub struct ClassElements {
    /// The instance field initializer closure.
    pub fields: Option<ObjRef>,
    /// Instance private methods and accessors.
    pub private_methods: Vec<(Symbol, PrivateElement)>,
}

impl FunctionData {
    /// The instance field initializer closure of a class constructor.
    pub fn fields(&self) -> Option<ObjRef> {
        self.class.as_ref().and_then(|c| c.fields)
    }

    /// The class elements, created when first set.
    pub fn class_mut(&mut self) -> &mut ClassElements {
        self.class.get_or_insert_with(Box::default)
    }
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
    /// A built-in the interpreter's `Call` runs itself (see
    /// [`NativeSpecial`]).
    pub special: NativeSpecial,
}

/// Built-ins whose effect the interpreter's `Call` performs directly when
/// that is unobservable, instead of calling the native function (which
/// would run the target in a nested interpreter activation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NativeSpecial {
    /// An ordinary built-in.
    #[default]
    None,
    /// `Function.prototype.call`.
    FunctionCall,
    /// `Function.prototype.apply`.
    FunctionApply,
    /// The getter of a property defined on first use: an accessor
    /// property with such a getter stands for the property the getter
    /// defines in its place when called (embedders install large, rarely
    /// used parts of a realm that way). `[[GetOwnProperty]]` and
    /// `[[DefineOwnProperty]]` call it first (with `this` undefined,
    /// ignoring its result), so that descriptors are those of the defined
    /// property; `[[Get]]` and `[[Set]]` call the accessor as usual, and
    /// `[[HasProperty]]`, `[[Delete]]` and `[[OwnPropertyKeys]]` see the
    /// property as it stands.
    LazyProperty,
    /// `Object.prototype.hasOwnProperty`: a call (direct or through
    /// `Function.prototype.call`) with an ordinary object or Array and a
    /// string or index key is answered without running the built-in
    /// (`Vm::has_own_fast`).
    HasOwnProperty,
    /// An ordinary built-in whose result compiled code's calls compute
    /// without running it when the arguments need no conversion
    /// (`Vm::jit_call_pure`); every other call runs it as usual.
    Pure(PureNative),
}

/// The built-ins of [`NativeSpecial::Pure`]: each is answered by
/// `Vm::pure_native` when its receiver and arguments are primitives that
/// need no observable conversion, and runs as usual otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PureNative {
    /// `Object.is`.
    ObjectIs,
    /// `Array.isArray` (not for proxies).
    ArrayIsArray,
    /// `Math.round` of a Number.
    MathRound,
    /// The global `isNaN`.
    IsNaN,
    /// The global `isFinite`.
    IsFinite,
    /// A `Math` function of one Number.
    MathUnary(MathFn),
    /// `Math.imul` of two Numbers.
    MathImul,
    /// `Math.min` of two Numbers.
    MathMin,
    /// `Math.max` of two Numbers.
    MathMax,
    /// `Number.isFinite`.
    NumberIsFinite,
    /// `Number.isNaN`.
    NumberIsNaN,
    /// `Number.isInteger`.
    NumberIsInteger,
    /// `Number.isSafeInteger`.
    NumberIsSafeInteger,
    /// `Number(x)` called as a function.
    NumberCall,
    /// `String(s)` called as a function with a string.
    StringCall,
    /// `String.prototype.charCodeAt` of a string.
    StringCharCodeAt,
    /// `String.prototype.includes` of a string, with a string.
    StringIncludes,
    /// `String.prototype.indexOf` of a string, with a string.
    StringIndexOf,
    /// `String.fromCharCode` of one Number.
    StringFromCharCode,
    /// `Number.prototype.toString` of a Number in base 10.
    NumberToString,
}

/// The function of a [`PureNative::MathUnary`] built-in.
#[derive(Clone, Copy)]
pub struct MathFn(pub fn(f64) -> f64);

impl PartialEq for MathFn {
    fn eq(&self, other: &MathFn) -> bool {
        std::ptr::fn_addr_eq(self.0, other.0)
    }
}

impl Eq for MathFn {}

impl std::fmt::Debug for MathFn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MathFn")
    }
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
    /// Environment slot per argument index (`u32::MAX` = unmapped); only
    /// the first `len` entries apply. Shared with the function's code and
    /// copied on the first unmapping.
    pub map: Rc<[u32]>,
    /// Number of mapped argument indices (at most the number of arguments).
    pub len: u32,
}

impl ArgumentsData {
    /// The environment slot of argument `i`, if it is mapped.
    pub fn slot(&self, i: u32) -> Option<u32> {
        if i >= self.len {
            return None;
        }
        self.map.get(i as usize).copied().filter(|&s| s != u32::MAX)
    }

    /// Unmaps argument `i`.
    pub fn unmap(&mut self, i: u32) {
        if self.slot(i).is_none() {
            return;
        }
        if Rc::get_mut(&mut self.map).is_none() {
            self.map = Rc::from(&self.map[..]);
        }
        if let Some(m) = Rc::get_mut(&mut self.map) {
            m[i as usize] = u32::MAX;
        }
    }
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
    /// The host's continuation data ([`crate::vm::Vm::continuation_data`])
    /// when the reaction was created: the job runs with it.
    pub context: Value,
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
    /// The host reported that it was rejected without a handler (see
    /// [`crate::vm::Vm::mark_rejection_reported`]).
    pub reported: bool,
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
    /// Bytes (absent = detached).
    pub bytes: Bytes,
    /// `[[ArrayBufferMaxByteLength]]` for resizable buffers.
    pub max_len: Option<usize>,
    /// SharedArrayBuffer.
    pub shared: bool,
    /// `[[ArrayBufferDetachKey]]` is not undefined (non-detachable host buffers).
    pub detach_key: Value,
}

/// Storage that an embedder keeps outside the Rust heap for an
/// `ArrayBuffer` (WebAssembly memories in address-space reservations with
/// guard pages). Its bytes stay at the same address for its lifetime.
pub trait ExternalBytes: std::fmt::Debug {
    /// The bytes.
    fn as_slice(&self) -> &[u8];
    /// The bytes, mutably.
    fn as_mut_slice(&mut self) -> &mut [u8];
    /// Resizes the storage in place to `len` bytes (new bytes are zero);
    /// false if it cannot.
    fn resize(&mut self, len: usize) -> bool;
    /// Bytes of address space reserved (memory reports; at least the
    /// length).
    fn reserved(&self) -> usize;
    /// The concrete type (embedders recognise their own storage).
    fn as_any(&self) -> &dyn std::any::Any;
    /// Another handle to the same memory, for an `ArrayBuffer` of another
    /// agent (thread): `SharedArrayBuffer` memory answers one; default
    /// none.
    fn share(&self) -> Option<Box<dyn ExternalBytes + Send>> {
        None
    }
}

/// What holds the bytes of a [`Bytes`].
#[derive(Debug, Default)]
enum Store {
    #[default]
    Detached,
    Heap(Vec<u8>),
    External(Box<dyn ExternalBytes>),
}

/// The bytes of an `ArrayBuffer`: absent (detached), a heap vector, or
/// [`ExternalBytes`]. Their address and length are mirrored in plain
/// fields, which compiled code reads in place (see
/// [`crate::jit::JitIcLayout`]); every change of the storage goes through
/// this type, which updates them.
#[derive(Debug, Default)]
pub struct Bytes {
    /// Address of the first byte; 0 when absent (never 0 when present).
    pub(crate) addr: usize,
    /// Length in bytes; 0 when absent.
    pub(crate) len: usize,
    store: Store,
}

impl From<Vec<u8>> for Bytes {
    fn from(v: Vec<u8>) -> Bytes {
        Bytes::with(Store::Heap(v))
    }
}

impl From<Option<Vec<u8>>> for Bytes {
    fn from(v: Option<Vec<u8>>) -> Bytes {
        Bytes::from_option(v)
    }
}

impl From<Box<dyn ExternalBytes>> for Bytes {
    fn from(e: Box<dyn ExternalBytes>) -> Bytes {
        Bytes::with(Store::External(e))
    }
}

impl Bytes {
    fn with(store: Store) -> Bytes {
        let mut b = Bytes {
            addr: 0,
            len: 0,
            store,
        };
        b.sync();
        b
    }

    /// Absent bytes (a detached buffer).
    pub fn none() -> Bytes {
        Bytes::default()
    }

    /// Bytes from an optional vector (`None`: absent).
    pub fn from_option(v: Option<Vec<u8>>) -> Bytes {
        v.map_or_else(Bytes::none, Bytes::from)
    }

    fn sync(&mut self) {
        let (addr, len) = match &self.store {
            Store::Detached => (0, 0),
            // A vector's pointer is never null (dangling when empty).
            Store::Heap(v) => (v.as_ptr() as usize, v.len()),
            Store::External(e) => {
                let s = e.as_slice();
                (s.as_ptr() as usize, s.len())
            }
        };
        self.addr = addr;
        self.len = len;
    }

    /// Whether the bytes are absent (detached).
    pub fn is_none(&self) -> bool {
        matches!(self.store, Store::Detached)
    }

    /// Whether the bytes are present.
    pub fn is_some(&self) -> bool {
        !self.is_none()
    }

    /// The bytes, if present.
    pub fn get(&self) -> Option<&[u8]> {
        match &self.store {
            Store::Detached => None,
            Store::Heap(v) => Some(v),
            Store::External(e) => Some(e.as_slice()),
        }
    }

    /// The bytes, mutably, if present.
    pub fn get_mut(&mut self) -> Option<&mut [u8]> {
        match &mut self.store {
            Store::Detached => None,
            Store::Heap(v) => Some(v),
            Store::External(e) => Some(e.as_mut_slice()),
        }
    }

    /// The length (0 when absent).
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether there are no bytes (or they are absent).
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Takes the bytes out, leaving them absent.
    pub fn take(&mut self) -> Bytes {
        std::mem::take(self)
    }

    /// The bytes as a vector (external storage is copied); `None` when
    /// absent.
    pub fn into_vec(self) -> Option<Vec<u8>> {
        match self.store {
            Store::Detached => None,
            Store::Heap(v) => Some(v),
            Store::External(e) => Some(e.as_slice().to_vec()),
        }
    }

    /// Takes the bytes out as a vector (see [`Bytes::into_vec`]), leaving
    /// them absent.
    pub fn take_vec(&mut self) -> Option<Vec<u8>> {
        self.take().into_vec()
    }

    /// Resizes the bytes to `len` (new bytes are zero); false if they are
    /// absent or cannot be resized (allocation failure, external storage
    /// at its limit).
    pub fn resize(&mut self, len: usize) -> bool {
        let ok = match &mut self.store {
            Store::Detached => false,
            Store::Heap(v) => {
                if len > v.len() && v.try_reserve_exact(len - v.len()).is_err() {
                    false
                } else {
                    v.resize(len, 0);
                    true
                }
            }
            Store::External(e) => e.resize(len),
        };
        self.sync();
        ok
    }

    /// Runs `f` on the heap vector (`None` for absent or external bytes).
    pub fn with_vec<R>(&mut self, f: impl FnOnce(&mut Vec<u8>) -> R) -> Option<R> {
        let r = match &mut self.store {
            Store::Heap(v) => Some(f(v)),
            _ => None,
        };
        self.sync();
        r
    }

    /// The external storage, if the bytes are external.
    pub fn external(&self) -> Option<&dyn ExternalBytes> {
        match &self.store {
            Store::External(e) => Some(&**e),
            _ => None,
        }
    }

    /// Bytes of memory the storage occupies (memory reports): a vector's
    /// capacity, or the length of external storage (what it commits; see
    /// [`ExternalBytes::reserved`] for its address space).
    pub fn footprint(&self) -> usize {
        match &self.store {
            Store::Detached => 0,
            Store::Heap(v) => v.capacity(),
            Store::External(e) => e.as_slice().len(),
        }
    }
}

/// Typed array element types.
///
/// The discriminants are fixed (`repr(u8)`, declaration order from 0) for
/// the baseline JIT, which reads typed arrays in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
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
    /// A deferred namespace (`import defer`): accessing an export
    /// evaluates the module.
    pub deferred: bool,
    /// Sorted export names.
    pub exports: Vec<JsStr>,
}

/// for-in iterator state.
#[derive(Debug)]
pub struct ForInData {
    /// Current object.
    pub object: Option<ObjRef>,
    /// Keys of the current object still to visit (before `named`).
    pub keys: VecDeque<Value>,
    /// The enumerable string keys of `shape` (the shape's enum cache,
    /// [`crate::shape::Shapes::enum_keys`]), visited from `pos` on after
    /// `keys` (the object's index keys): set when `object` is an ordinary
    /// object in shaped mode whose prototype chain has nothing to
    /// enumerate.
    pub named: Option<Rc<[Value]>>,
    /// The next key of `named`.
    pub pos: usize,
    /// The shape `named` was taken from: while the object keeps it, every
    /// key of `named` still exists and is enumerable.
    pub shape: crate::shape::ShapeId,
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
///
/// The layout is defined (`repr(u8)`: a tag byte, then the payload) for the
/// baseline JIT, which tests the tags in [`kind_tags`] (see
/// [`crate::jit::JitLayout`]).
#[derive(Debug)]
#[repr(u8)]
pub enum ObjectKind {
    /// Ordinary object.
    Ordinary = kind_tags::ORDINARY,
    /// Array exotic object.
    Array {
        /// `length`.
        length: u32,
        /// Whether `length` is writable.
        length_writable: bool,
    } = kind_tags::ARRAY,
    /// Bytecode function.
    Function(Box<FunctionData>) = kind_tags::FUNCTION,
    /// Built-in function.
    Native(Box<NativeData>) = kind_tags::NATIVE,
    /// Bound function.
    Bound(Box<BoundData>) = kind_tags::BOUND,
    /// Error instance (`[[ErrorData]]`, with the stack captured at
    /// creation).
    Error(Option<Box<crate::stack::ErrorStack>>) = kind_tags::ERROR,
    /// Boolean wrapper.
    Boolean(bool) = kind_tags::BOOLEAN,
    /// Number wrapper.
    Number(f64) = kind_tags::NUMBER,
    /// String exotic object.
    String(JsStr) = kind_tags::STRING,
    /// Symbol wrapper.
    Symbol(Symbol) = kind_tags::SYMBOL,
    /// BigInt wrapper.
    BigInt(Rc<BigInt>) = kind_tags::BIG_INT,
    /// Date (`[[DateValue]]`).
    Date(f64) = kind_tags::DATE,
    /// RegExp (`[[OriginalSource]]`, `[[OriginalFlags]]`, compiled matcher).
    RegExp(Box<RegExpData>) = kind_tags::REG_EXP,
    /// Arguments exotic object (mapped when `Some`).
    Arguments(Option<Box<ArgumentsData>>) = kind_tags::ARGUMENTS,
    /// Map.
    Map(Box<MapData>) = kind_tags::MAP,
    /// Set.
    Set(Box<MapData>) = kind_tags::SET,
    /// WeakMap (an ephemeron table: see `Vm::collect_garbage`).
    WeakMap(Box<MapData>) = kind_tags::WEAK_MAP,
    /// WeakSet (keys held weakly).
    WeakSet(Box<MapData>) = kind_tags::WEAK_SET,
    /// WeakRef `[[WeakRefTarget]]`, held weakly: `undefined` once the
    /// target was collected (boxed: a `Value` is 16 bytes and would make
    /// every kind, and so every cell, 8 bytes larger; see [`ObjectKind`]'s
    /// size test in `heap.rs`).
    WeakRef(Box<Value>) = kind_tags::WEAK_REF,
    /// FinalizationRegistry cleanup callback and cells.
    FinalizationRegistry(Box<FinalizationCells>) = kind_tags::FINALIZATION_REGISTRY,
    /// Promise.
    Promise(Box<PromiseData>) = kind_tags::PROMISE,
    /// Proxy exotic object.
    Proxy(Box<ProxyData>) = kind_tags::PROXY,
    /// ArrayBuffer / SharedArrayBuffer.
    ArrayBuffer(Box<ArrayBufferData>) = kind_tags::ARRAY_BUFFER,
    /// Typed array.
    TypedArray(Box<TypedArrayData>) = kind_tags::TYPED_ARRAY,
    /// DataView.
    DataView(Box<DataViewData>) = kind_tags::DATA_VIEW,
    /// Generator / async function / async generator.
    Coroutine(Box<CoroutineData>) = kind_tags::COROUTINE,
    /// for-in iterator.
    ForIn(Box<ForInData>) = kind_tags::FOR_IN,
    /// Module namespace.
    Namespace(Box<NamespaceData>) = kind_tags::NAMESPACE,
    /// Generic internal slots for built-ins (`tag` identifies the kind).
    /// The list is boxed ([`SlotValues`]) so that the kind stays 16 bytes.
    Slots(u32, SlotValues) = kind_tags::SLOTS,
    /// An embedder ("host") object, e.g. a DOM platform object.
    Host(Box<HostData>) = kind_tags::HOST,
}

/// The internal slot list of an [`ObjectKind::Slots`] object.
///
/// A `Vec<Value>` behind a box: the tag byte, the `u32` tag of the slot
/// list and one pointer make the whole [`ObjectKind`] 16 bytes instead of
/// 32 (a vector header is 24 bytes), which every heap cell pays. It
/// dereferences to the vector, so slot lists are read and written as
/// before; build one with [`Vm::slot_values`] (a recycled box) or with
/// `From<Vec<Value>>`. It is deliberately not `Clone`: `list.clone()`
/// copies the values into a plain `Vec<Value>`.
#[derive(Debug, Default)]
pub struct SlotValues(#[allow(clippy::box_collection)] pub(crate) Box<Vec<Value>>);

impl From<Vec<Value>> for SlotValues {
    fn from(v: Vec<Value>) -> SlotValues {
        SlotValues(Box::new(v))
    }
}

impl std::ops::Deref for SlotValues {
    type Target = Vec<Value>;
    #[inline]
    fn deref(&self) -> &Vec<Value> {
        &self.0
    }
}

impl std::ops::DerefMut for SlotValues {
    #[inline]
    fn deref_mut(&mut self) -> &mut Vec<Value> {
        &mut self.0
    }
}

impl<'a> IntoIterator for &'a SlotValues {
    type Item = &'a Value;
    type IntoIter = std::slice::Iter<'a, Value>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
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
    /// Whether the values [`HostPayload::trace`] reports can change without
    /// a mutable borrow of the host object (for example because they sit
    /// behind an `Rc<RefCell<…>>` shared with other Rust code). The
    /// generational collector's write barrier only sees changes made
    /// through `&mut` access to the object, so such objects are rescanned
    /// at every minor collection instead. Default: false.
    fn rescan_always(&self) -> bool {
        false
    }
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
    /// What the hooks do with string keys that are not array indices
    /// (what inline caches may assume about objects of the class).
    pub named: HostNamed,
}

/// What the exotic hooks of a host class do with string keys that are not
/// array indices. Inline caches of named property access rely on it (see
/// `ic`): a class must say [`HostNamed::Opaque`] unless its hooks behave
/// exactly as one of the other variants describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostNamed {
    /// Anything: no inline caches for these objects.
    Opaque,
    /// Nothing: every hook declines such keys, which are ordinary
    /// properties (WebIDL interfaces with an indexed getter only).
    Ordinary,
    /// A named getter and no named setter. `get_own` answers such a key
    /// only if it is neither an own ordinary property of the object nor a
    /// property of its prototype chain, and never when called from
    /// `[[Set]]`; `set` declines it; `define_own` declines it when it is an
    /// own ordinary property (WebIDL legacy platform objects without
    /// `[LegacyOverrideBuiltIns]`).
    Fallback,
    /// A named getter and no named setter, as [`HostNamed::Fallback`]
    /// except that `get_own` answers before the prototype chain is
    /// consulted and `define_own` may refuse any key
    /// (`[LegacyOverrideBuiltIns]`).
    Override,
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

/// A `FinalizationRegistry`'s state
/// ([§26.2](https://tc39.es/ecma262/#sec-finalization-registry-objects)).
/// The callback and the held values are strong references; targets and
/// unregister tokens are weak (see `Vm::collect_garbage`).
#[derive(Debug)]
pub struct FinalizationCells {
    /// `[[CleanupCallback]]`.
    pub callback: Value,
    /// `[[Cells]]`.
    pub cells: Vec<FinalizationCell>,
    /// Whether the registry is queued for cleanup
    /// (`Vm::run_finalization_cleanup`).
    pub scheduled: bool,
}

/// One record of a `FinalizationRegistry`'s `[[Cells]]`.
#[derive(Debug, Clone)]
pub struct FinalizationCell {
    /// `[[WeakRefTarget]]`: `undefined` (empty) once collected.
    pub target: Value,
    /// `[[HeldValue]]`.
    pub held: Value,
    /// `[[UnregisterToken]]`: `undefined` when there is none or it was
    /// collected.
    pub token: Value,
}

/// `[[PrivateElements]]` of an object: usually none, so the list is kept
/// out of line (one word in every object instead of three).
#[derive(Debug, Default)]
// One word when empty (the common case) instead of a `Vec`'s three.
#[allow(clippy::box_collection)]
pub struct PrivateElements(Option<Box<Vec<(Symbol, PrivateElement)>>>);

impl PrivateElements {
    /// Appends an element.
    pub fn push(&mut self, element: (Symbol, PrivateElement)) {
        self.as_vec_mut().push(element);
    }

    /// The list, allocated if needed.
    pub fn as_vec_mut(&mut self) -> &mut Vec<(Symbol, PrivateElement)> {
        self.0.get_or_insert_with(Box::default)
    }

    /// Allocated capacity (for memory reports).
    pub fn capacity(&self) -> usize {
        self.0.as_ref().map_or(0, |v| v.capacity())
    }
}

impl std::ops::Deref for PrivateElements {
    type Target = [(Symbol, PrivateElement)];
    fn deref(&self) -> &Self::Target {
        self.0.as_deref().map_or(&[], Vec::as_slice)
    }
}

impl std::ops::DerefMut for PrivateElements {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match &mut self.0 {
            Some(v) => v.as_mut_slice(),
            None => &mut [],
        }
    }
}

impl<'a> IntoIterator for &'a PrivateElements {
    type Item = &'a (Symbol, PrivateElement);
    type IntoIter = std::slice::Iter<'a, (Symbol, PrivateElement)>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// An object.
#[derive(Debug)]
pub struct JsObject {
    /// `[[Prototype]]`. Also implied by the shape (see
    /// `docs/design-jsir.md` §15): read it with [`JsObject::proto`],
    /// change it with [`Vm::set_proto_raw`](crate::Vm::set_proto_raw).
    pub(crate) proto: Option<ObjRef>,
    /// `[[Extensible]]`.
    pub extensible: bool,
    /// Own properties.
    pub props: PropertyMap,
    /// Internal slots / exotic behaviour.
    pub kind: ObjectKind,
    /// `[[PrivateElements]]`.
    pub privates: PrivateElements,
    /// `[[IsHTMLDDA]]`. Set it with [`Vm::set_html_dda`] (compiled code
    /// relies on the VM knowing whether such objects exist).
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
            privates: PrivateElements::default(),
            html_dda: false,
        }
    }

    /// `[[Prototype]]`.
    #[inline]
    pub fn proto(&self) -> Option<ObjRef> {
        self.proto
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

/// Tags (`repr(u8)` discriminants) of the [`ObjectKind`]s.
#[allow(missing_docs)]
pub mod kind_tags {
    pub const ORDINARY: u8 = 0;
    pub const ARRAY: u8 = 1;
    pub const FUNCTION: u8 = 2;
    pub const NATIVE: u8 = 3;
    pub const BOUND: u8 = 4;
    pub const ERROR: u8 = 5;
    pub const BOOLEAN: u8 = 6;
    pub const NUMBER: u8 = 7;
    pub const STRING: u8 = 8;
    pub const SYMBOL: u8 = 9;
    pub const BIG_INT: u8 = 10;
    pub const DATE: u8 = 11;
    pub const REG_EXP: u8 = 12;
    pub const ARGUMENTS: u8 = 13;
    pub const MAP: u8 = 14;
    pub const SET: u8 = 15;
    pub const WEAK_MAP: u8 = 16;
    pub const WEAK_SET: u8 = 17;
    pub const WEAK_REF: u8 = 18;
    pub const FINALIZATION_REGISTRY: u8 = 19;
    pub const PROMISE: u8 = 20;
    pub const PROXY: u8 = 21;
    pub const ARRAY_BUFFER: u8 = 22;
    pub const TYPED_ARRAY: u8 = 23;
    pub const DATA_VIEW: u8 = 24;
    pub const COROUTINE: u8 = 25;
    pub const FOR_IN: u8 = 26;
    pub const NAMESPACE: u8 = 27;
    pub const SLOTS: u8 = 28;
    pub const HOST: u8 = 29;
    /// Bit `t` is set for the tags `t` of the kinds whose named
    /// properties are ordinary (`ic::plain_for_ic`; host objects, which
    /// depend on their class, are not included).
    pub const PLAIN_MASK: u64 = (1 << ORDINARY)
        | (1 << FUNCTION)
        | (1 << NATIVE)
        | (1 << ARRAY)
        | (1 << ERROR)
        | (1 << PROMISE)
        | (1 << MAP)
        | (1 << SET)
        | (1 << BOUND)
        | (1 << BOOLEAN)
        | (1 << NUMBER)
        | (1 << SYMBOL)
        | (1 << BIG_INT)
        | (1 << DATE)
        | (1 << REG_EXP)
        | (1 << WEAK_MAP)
        | (1 << WEAK_SET)
        | (1 << WEAK_REF)
        | (1 << ARRAY_BUFFER)
        | (1 << DATA_VIEW)
        | (1 << COROUTINE)
        | (1 << SLOTS);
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
