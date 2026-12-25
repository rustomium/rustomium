//! The thread-safe form of structured-cloned values (HTML §2.7
//! "safe passing of structured data").
//!
//! The structured serialization algorithm itself runs in JavaScript
//! (`workers.js`: it walks the value with the same brand checks as
//! `structuredClone`) and produces a *record*: nested arrays of primitives
//! and `ArrayBuffer`s, e.g. `['o', 0, [['x', ['p', 1]]]]`. The natives turn
//! records into a [`SerializedValue`] — plain Rust data that owns copies of
//! every string and byte buffer and can move to another thread — and back
//! into records in the receiving realm, whose `workers.js` rebuilds the
//! objects ([`to_record`] / [`from_record`]).
//!
//! Object identity is kept with back-references: every object gets an id in
//! pre-order (the order the serializer first meets it) and a later
//! occurrence is a [`SerializedValue::Ref`] to that id, so shared
//! sub-objects and cycles survive. Transferred `ArrayBuffer`s are detached
//! in the sender by the serializer (`ArrayBuffer.prototype.transfer`) and
//! travel like copies; transferred `MessagePort`s are
//! [`SerializedValue::Port`] indices into [`SerializedMessage::ports`].

use std::sync::Arc;

use oxide_js::vm::object::{ArrayBufferData, ObjectKind};
use oxide_js::vm::{JsResult, ObjRef, PropertyKey, Value, Vm};

use super::agent::PortId;

/// A string as UTF-16 code units (lone surrogates survive the trip).
pub type WStr = Vec<u16>;

/// The typed array kinds, in the order of their tag byte.
pub const TYPED_ARRAYS: &[&str] = &[
    "Int8Array",
    "Uint8Array",
    "Uint8ClampedArray",
    "Int16Array",
    "Uint16Array",
    "Int32Array",
    "Uint32Array",
    "Float32Array",
    "Float64Array",
    "BigInt64Array",
    "BigUint64Array",
    "Float16Array",
];

/// The most numbers a [`SerializedValue::Geometry`] has (a 4×4 matrix, a
/// quad).
const MAX_GEOMETRY: u32 = 16;

/// A serialized value.
#[derive(Debug, Clone, PartialEq)]
pub enum SerializedValue {
    /// `undefined`.
    Undefined,
    /// `null`.
    Null,
    /// A boolean.
    Bool(bool),
    /// A number.
    Number(f64),
    /// A BigInt (decimal digits).
    BigInt(String),
    /// A string.
    String(WStr),
    /// A back-reference to the object with this pre-order id.
    Ref(u32),
    /// An ordinary object: its own enumerable string-keyed properties.
    Object(Vec<(WStr, SerializedValue)>),
    /// An array: its length and own enumerable properties (holes stay
    /// holes).
    Array(u32, Vec<(WStr, SerializedValue)>),
    /// A `Date` (time value).
    Date(f64),
    /// A `RegExp` (source, flags).
    RegExp(WStr, String),
    /// A `Boolean` object.
    BooleanObject(bool),
    /// A `Number` object.
    NumberObject(f64),
    /// A `String` object.
    StringObject(WStr),
    /// A `BigInt` object.
    BigIntObject(String),
    /// A `Map` (entries in order).
    Map(Vec<(SerializedValue, SerializedValue)>),
    /// A `Set` (values in order).
    Set(Vec<SerializedValue>),
    /// An `ArrayBuffer` (a copy, or the moved contents of a transferred
    /// one).
    ArrayBuffer(Vec<u8>),
    /// A typed array view.
    TypedArray {
        /// Index into [`TYPED_ARRAYS`].
        kind: u8,
        /// The buffer (an [`SerializedValue::ArrayBuffer`] or a reference to
        /// one).
        buffer: Box<SerializedValue>,
        /// Byte offset.
        offset: u64,
        /// Length in elements.
        length: u64,
    },
    /// A `DataView`.
    DataView {
        /// The buffer.
        buffer: Box<SerializedValue>,
        /// Byte offset.
        offset: u64,
        /// Byte length.
        length: u64,
    },
    /// An error object (one of the native error constructors' names).
    Error {
        /// `Error`, `TypeError`, ...
        name: String,
        /// The message (`None`: no own `message` property).
        message: Option<WStr>,
        /// The `stack` string, if any.
        stack: Option<WStr>,
    },
    /// A `DOMException`.
    DomException {
        /// Its name.
        name: String,
        /// Its message.
        message: WStr,
        /// The `stack` string, if any.
        stack: Option<WStr>,
    },
    /// A `Blob` (its bytes are immutable, so they are shared).
    Blob {
        /// The MIME type.
        mime: String,
        /// The bytes.
        bytes: Arc<[u8]>,
    },
    /// A `File`.
    File {
        /// The name.
        name: WStr,
        /// The MIME type.
        mime: String,
        /// `lastModified`.
        last_modified: f64,
        /// The bytes.
        bytes: Arc<[u8]>,
    },
    /// A `WebAssembly.Module`: its bytes (the receiving realm compiles them
    /// again).
    WasmModule(Arc<[u8]>),
    /// No value: the shared worker at the other end of the port could not
    /// be loaded (`error` event at the `SharedWorker`).
    WorkerFailed,
    /// A transferred `MessagePort`: index into [`SerializedMessage::ports`].
    Port(u32),
    /// An `ImageData` (non-premultiplied RGBA8).
    ImageData {
        /// Width.
        width: u32,
        /// Height.
        height: u32,
        /// `srgb` or `display-p3`.
        color_space: String,
        /// The pixels.
        data: Arc<[u8]>,
    },
    /// An `ImageBitmap` (premultiplied RGBA8).
    ImageBitmap {
        /// Width.
        width: u32,
        /// Height.
        height: u32,
        /// The pixels.
        data: Arc<[u8]>,
    },
    /// A `CryptoKey`: its internal slots.
    CryptoKey(crate::crypto::SealedKey),
    /// A `FileSystemHandle`: its kind, name, root, path and origin as
    /// fs.js serializes them (checked there when deserialized, and by the
    /// storage service on every use).
    FsHandle(String),
    /// A `DOMPoint`, `DOMRect`, `DOMQuad` or `DOMMatrix` (or the read-only
    /// form of one): the interface's name and the numbers it is made of.
    Geometry(String, Vec<f64>),
    /// A transferred `OffscreenCanvas`: its size and the placeholder
    /// `<canvas>` it presents to (`link`, see
    /// [`crate::canvas::placeholder_slot`]; 0 for none).
    OffscreenCanvas {
        /// Width.
        width: u32,
        /// Height.
        height: u32,
        /// The placeholder link.
        link: u64,
    },
}

/// A message: a serialized value with its transferred ports.
#[derive(Debug, Clone, PartialEq)]
pub struct SerializedMessage {
    /// The value.
    pub value: SerializedValue,
    /// Transferred ports, in transfer-list order.
    pub ports: Vec<PortId>,
}

impl SerializedMessage {
    /// A message holding a string (tests, embedders).
    pub fn string(s: &str) -> SerializedMessage {
        SerializedMessage {
            value: SerializedValue::String(s.encode_utf16().collect()),
            ports: Vec::new(),
        }
    }
}

impl SerializedValue {
    /// Whether this kind of value takes an object id (everything that is
    /// not a primitive or a reference).
    pub fn is_object(&self) -> bool {
        !matches!(
            self,
            SerializedValue::Undefined
                | SerializedValue::Null
                | SerializedValue::Bool(_)
                | SerializedValue::Number(_)
                | SerializedValue::BigInt(_)
                | SerializedValue::String(_)
                | SerializedValue::Ref(_)
                | SerializedValue::Port(_)
        )
    }

    /// Approximate size in bytes (for limits).
    pub fn approx_size(&self) -> usize {
        use SerializedValue as S;
        match self {
            S::String(s) | S::StringObject(s) => 16 + s.len() * 2,
            S::BigInt(s) | S::BigIntObject(s) => 16 + s.len(),
            S::Object(p) | S::Array(_, p) => {
                16 + p
                    .iter()
                    .map(|(k, v)| k.len() * 2 + v.approx_size())
                    .sum::<usize>()
            }
            S::RegExp(s, f) => 16 + s.len() * 2 + f.len(),
            S::Map(e) => {
                16 + e
                    .iter()
                    .map(|(k, v)| k.approx_size() + v.approx_size())
                    .sum::<usize>()
            }
            S::Set(v) => 16 + v.iter().map(SerializedValue::approx_size).sum::<usize>(),
            S::ArrayBuffer(b) => 16 + b.len(),
            S::TypedArray { buffer, .. } | S::DataView { buffer, .. } => 32 + buffer.approx_size(),
            S::Error { message, stack, .. } => {
                32 + message.as_ref().map_or(0, |m| m.len() * 2)
                    + stack.as_ref().map_or(0, |s| s.len() * 2)
            }
            S::DomException { message, stack, .. } => {
                32 + message.len() * 2 + stack.as_ref().map_or(0, |s| s.len() * 2)
            }
            S::Blob { bytes, .. } | S::File { bytes, .. } | S::WasmModule(bytes) => {
                32 + bytes.len()
            }
            S::ImageData { data, .. } | S::ImageBitmap { data, .. } => 48 + data.len(),
            S::CryptoKey(k) => 48 + k.algorithm.len() + k.data.len(),
            S::FsHandle(t) => 16 + t.len(),
            S::Geometry(n, v) => 16 + n.len() + 8 * v.len(),
            _ => 16,
        }
    }
}

/// Deepest nesting accepted (deeper values are a `DataCloneError`).
const MAX_DEPTH: u32 = 2048;

fn wstr(vm: &mut Vm, v: &Value) -> JsResult<WStr> {
    Ok(vm.to_string(v)?.units().to_vec())
}

fn rstr(vm: &mut Vm, v: &Value) -> JsResult<String> {
    Ok(vm.to_string(v)?.to_rust_string())
}

fn num(vm: &mut Vm, v: &Value) -> JsResult<f64> {
    vm.to_number(v)
}

fn clone_error(vm: &mut Vm, msg: &str) -> oxide_js::vm::Throw {
    crate::rt::dom_exception(vm, "DataCloneError", msg)
}

fn elem(vm: &mut Vm, o: ObjRef, i: u32) -> JsResult<Value> {
    let recv = Value::Object(o);
    vm.get(o, &PropertyKey::from(i), &recv)
}

fn length(vm: &mut Vm, o: ObjRef) -> JsResult<u32> {
    let recv = Value::Object(o);
    let l = vm.get(o, &PropertyKey::from_static("length"), &recv)?;
    let n = vm.to_number(&l)?;
    Ok(if n.is_finite() && n >= 0.0 {
        n.min(f64::from(u32::MAX)) as u32
    } else {
        0
    })
}

fn obj(vm: &mut Vm, v: &Value) -> JsResult<ObjRef> {
    match v {
        Value::Object(o) => Ok(*o),
        _ => Err(clone_error(vm, "Invalid serialized data.")),
    }
}

fn buffer_bytes(vm: &mut Vm, v: &Value) -> JsResult<Vec<u8>> {
    let o = obj(vm, v)?;
    match &vm.obj_for_kind(o).kind {
        ObjectKind::ArrayBuffer(b) => match b.bytes.get() {
            Some(bytes) => Ok(bytes.to_vec()),
            None => Err(clone_error(
                vm,
                "An ArrayBuffer is detached and could not be cloned.",
            )),
        },
        _ => Err(clone_error(vm, "Invalid serialized data.")),
    }
}

struct Reader {
    next_id: u32,
}

impl Reader {
    fn take_id(&mut self, vm: &mut Vm, rec: ObjRef) -> JsResult<()> {
        let id = elem(vm, rec, 1)?;
        let id = num(vm, &id)?;
        if id != f64::from(self.next_id) {
            return Err(clone_error(vm, "Invalid serialized data."));
        }
        self.next_id += 1;
        Ok(())
    }

    fn props(
        &mut self,
        vm: &mut Vm,
        list: &Value,
        depth: u32,
    ) -> JsResult<Vec<(WStr, SerializedValue)>> {
        let list = obj(vm, list)?;
        let n = length(vm, list)?;
        let mut out = Vec::with_capacity(n as usize);
        for i in 0..n {
            let pair = elem(vm, list, i)?;
            let pair = obj(vm, &pair)?;
            let k = elem(vm, pair, 0)?;
            let k = wstr(vm, &k)?;
            let v = elem(vm, pair, 1)?;
            out.push((k, self.read(vm, &v, depth + 1)?));
        }
        Ok(out)
    }

    fn read(&mut self, vm: &mut Vm, rec: &Value, depth: u32) -> JsResult<SerializedValue> {
        use SerializedValue as S;
        if depth > MAX_DEPTH {
            return Err(clone_error(
                vm,
                "The object is too deeply nested to be cloned.",
            ));
        }
        let r = obj(vm, rec)?;
        let kind = elem(vm, r, 0)?;
        let kind = rstr(vm, &kind)?;
        if kind == "p" {
            return Ok(match elem(vm, r, 1)? {
                Value::Undefined => S::Undefined,
                Value::Null => S::Null,
                Value::Bool(b) => S::Bool(b),
                Value::Number(n) => S::Number(n),
                v @ Value::String(_) => S::String(wstr(vm, &v)?),
                v @ Value::BigInt(_) => S::BigInt(rstr(vm, &v)?),
                _ => return Err(clone_error(vm, "Invalid serialized data.")),
            });
        }
        if kind == "ref" {
            let id = elem(vm, r, 1)?;
            let id = num(vm, &id)?;
            if !(id >= 0.0 && id < f64::from(self.next_id)) {
                return Err(clone_error(vm, "Invalid serialized data."));
            }
            return Ok(S::Ref(id as u32));
        }
        if kind == "bi" {
            let d = elem(vm, r, 1)?;
            return Ok(S::BigInt(rstr(vm, &d)?));
        }
        if kind == "port" {
            let i = elem(vm, r, 1)?;
            return Ok(S::Port(num(vm, &i)? as u32));
        }
        self.take_id(vm, r)?;
        let a = |vm: &mut Vm, i: u32| elem(vm, r, i);
        Ok(match kind.as_str() {
            "ab" => {
                let b = a(vm, 2)?;
                S::ArrayBuffer(buffer_bytes(vm, &b)?)
            }
            "ta" => {
                let name = a(vm, 2)?;
                let name = rstr(vm, &name)?;
                let Some(kind) = TYPED_ARRAYS.iter().position(|t| *t == name) else {
                    return Err(clone_error(vm, "Invalid serialized data."));
                };
                let b = a(vm, 3)?;
                let buffer = Box::new(self.read(vm, &b, depth + 1)?);
                let off = a(vm, 4)?;
                let len = a(vm, 5)?;
                S::TypedArray {
                    kind: kind as u8,
                    buffer,
                    offset: num(vm, &off)? as u64,
                    length: num(vm, &len)? as u64,
                }
            }
            "dv" => {
                let b = a(vm, 2)?;
                let buffer = Box::new(self.read(vm, &b, depth + 1)?);
                let off = a(vm, 3)?;
                let len = a(vm, 4)?;
                S::DataView {
                    buffer,
                    offset: num(vm, &off)? as u64,
                    length: num(vm, &len)? as u64,
                }
            }
            "d" => {
                let t = a(vm, 2)?;
                S::Date(num(vm, &t)?)
            }
            "r" => {
                let src = a(vm, 2)?;
                let flags = a(vm, 3)?;
                S::RegExp(wstr(vm, &src)?, rstr(vm, &flags)?)
            }
            "B" => S::BooleanObject(a(vm, 2)?.to_boolean()),
            "N" => {
                let n = a(vm, 2)?;
                S::NumberObject(num(vm, &n)?)
            }
            "S" => {
                let s = a(vm, 2)?;
                S::StringObject(wstr(vm, &s)?)
            }
            "Z" => {
                let s = a(vm, 2)?;
                S::BigIntObject(rstr(vm, &s)?)
            }
            "m" => {
                let list = a(vm, 2)?;
                let list = obj(vm, &list)?;
                let n = length(vm, list)?;
                let mut out = Vec::with_capacity(n as usize);
                for i in 0..n {
                    let pair = elem(vm, list, i)?;
                    let pair = obj(vm, &pair)?;
                    let k = elem(vm, pair, 0)?;
                    let k = self.read(vm, &k, depth + 1)?;
                    let v = elem(vm, pair, 1)?;
                    out.push((k, self.read(vm, &v, depth + 1)?));
                }
                S::Map(out)
            }
            "s" => {
                let list = a(vm, 2)?;
                let list = obj(vm, &list)?;
                let n = length(vm, list)?;
                let mut out = Vec::with_capacity(n as usize);
                for i in 0..n {
                    let v = elem(vm, list, i)?;
                    out.push(self.read(vm, &v, depth + 1)?);
                }
                S::Set(out)
            }
            "e" => {
                let name = a(vm, 2)?;
                let message = a(vm, 3)?;
                let stack = a(vm, 4)?;
                S::Error {
                    name: rstr(vm, &name)?,
                    message: match message {
                        Value::Undefined => None,
                        m => Some(wstr(vm, &m)?),
                    },
                    stack: match stack {
                        Value::Undefined | Value::Null => None,
                        s => Some(wstr(vm, &s)?),
                    },
                }
            }
            "x" => {
                let message = a(vm, 2)?;
                let name = a(vm, 3)?;
                let stack = a(vm, 4)?;
                S::DomException {
                    name: rstr(vm, &name)?,
                    message: wstr(vm, &message)?,
                    stack: match stack {
                        Value::Undefined | Value::Null => None,
                        s => Some(wstr(vm, &s)?),
                    },
                }
            }
            "a" => {
                let len = a(vm, 2)?;
                let len = num(vm, &len)? as u32;
                let list = a(vm, 3)?;
                S::Array(len, self.props(vm, &list, depth)?)
            }
            "o" => {
                let list = a(vm, 2)?;
                S::Object(self.props(vm, &list, depth)?)
            }
            "wasm" => {
                let b = a(vm, 2)?;
                S::WasmModule(buffer_bytes(vm, &b)?.into())
            }
            "blob" => {
                let mime = a(vm, 2)?;
                let b = a(vm, 3)?;
                S::Blob {
                    mime: rstr(vm, &mime)?,
                    bytes: buffer_bytes(vm, &b)?.into(),
                }
            }
            "imgdata" | "imgbmp" | "offscreen" => {
                let w = a(vm, 2)?;
                let width = num(vm, &w)? as u32;
                let h = a(vm, 3)?;
                let height = num(vm, &h)? as u32;
                match kind.as_str() {
                    "imgdata" => {
                        let cs = a(vm, 4)?;
                        let b = a(vm, 5)?;
                        S::ImageData {
                            width,
                            height,
                            color_space: rstr(vm, &cs)?,
                            data: buffer_bytes(vm, &b)?.into(),
                        }
                    }
                    "imgbmp" => {
                        let b = a(vm, 4)?;
                        S::ImageBitmap {
                            width,
                            height,
                            data: buffer_bytes(vm, &b)?.into(),
                        }
                    }
                    _ => {
                        let l = a(vm, 4)?;
                        S::OffscreenCanvas {
                            width,
                            height,
                            link: num(vm, &l)? as u64,
                        }
                    }
                }
            }
            "cryptokey" => {
                let sealed = a(vm, 2)?;
                match crate::crypto::unseal(vm, &sealed) {
                    Some(k) => S::CryptoKey(k),
                    None => return Err(clone_error(vm, "Invalid serialized data.")),
                }
            }
            "geo" => {
                let name = a(vm, 2)?;
                let list = a(vm, 3)?;
                let list = obj(vm, &list)?;
                let mut numbers = Vec::new();
                for i in 0..length(vm, list)?.min(MAX_GEOMETRY) {
                    let v = elem(vm, list, i)?;
                    numbers.push(num(vm, &v)?);
                }
                S::Geometry(rstr(vm, &name)?, numbers)
            }
            "fsh" => {
                let text = a(vm, 2)?;
                S::FsHandle(rstr(vm, &text)?)
            }
            "file" => {
                let name = a(vm, 2)?;
                let mime = a(vm, 3)?;
                let lm = a(vm, 4)?;
                let b = a(vm, 5)?;
                S::File {
                    name: wstr(vm, &name)?,
                    mime: rstr(vm, &mime)?,
                    last_modified: num(vm, &lm)?,
                    bytes: buffer_bytes(vm, &b)?.into(),
                }
            }
            _ => return Err(clone_error(vm, "Invalid serialized data.")),
        })
    }
}

/// Converts a record produced by the JS serializer into a
/// [`SerializedValue`] (copying every string and buffer).
pub fn from_record(vm: &mut Vm, record: &Value) -> JsResult<SerializedValue> {
    Reader { next_id: 0 }.read(vm, record, 0)
}

/// `N.errorStack(value)`: the `stack` string an error or `DOMException`
/// keeps (what its own `stack` accessor reads; no script runs), or
/// `undefined`.
pub(crate) fn n_error_stack(vm: &mut Vm, c: &oxide_js::vm::CallCtx<'_>) -> JsResult<Value> {
    let v = vm.stack_getter(&c.arg(0));
    Ok(if matches!(v, Value::String(_)) {
        v
    } else {
        Value::Undefined
    })
}

/// `N.setErrorStack(object, stack)`: gives a deserialized error or
/// `DOMException` the `stack` of the original (an own `stack` accessor,
/// as errors have).
pub(crate) fn n_set_error_stack(vm: &mut Vm, c: &oxide_js::vm::CallCtx<'_>) -> JsResult<Value> {
    if let (Some(o), stack @ Value::String(_)) = (c.arg(0).as_object(), c.arg(1)) {
        vm.define_stack_accessor(o);
        vm.set_stack_value(o, Some(stack));
    }
    Ok(Value::Undefined)
}

/// `N.isDOMException(value)`: brand check (any realm's `DOMException`).
pub(crate) fn n_is_dom_exception(vm: &mut Vm, c: &oxide_js::vm::CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Bool(crate::dom::exception::is_dom_exception(
        vm,
        &c.arg(0),
    )))
}

/// A new `ArrayBuffer` in the current realm.
pub(crate) fn new_array_buffer(vm: &mut Vm, bytes: Vec<u8>) -> Value {
    let proto = vm.current_realm().intrinsics.array_buffer_prototype;
    let o = vm.new_object_with(
        Some(proto),
        ObjectKind::ArrayBuffer(Box::new(ArrayBufferData {
            bytes: Some(bytes).into(),
            max_len: None,
            shared: false,
            detach_key: Value::Undefined,
        })),
    );
    vm.root(&Value::Object(o));
    Value::Object(o)
}

struct Writer {
    next_id: u32,
}

impl Writer {
    fn arr(vm: &mut Vm, items: Vec<Value>) -> Value {
        let o = vm.new_array(items);
        vm.root(&Value::Object(o));
        Value::Object(o)
    }

    fn props(&mut self, vm: &mut Vm, props: &[(WStr, SerializedValue)]) -> Value {
        let mut list = Vec::with_capacity(props.len());
        for (k, v) in props {
            let k = Value::String(oxide_js::vm::JsStr::from_units(k));
            let v = self.write(vm, v);
            list.push(Self::arr(vm, vec![k, v]));
        }
        Self::arr(vm, list)
    }

    fn write(&mut self, vm: &mut Vm, v: &SerializedValue) -> Value {
        use SerializedValue as S;
        let s = |u: &WStr| Value::String(oxide_js::vm::JsStr::from_units(u));
        let tag = |t: &str| Value::str(t);
        match v {
            S::Undefined | S::WorkerFailed => {
                return Self::arr(vm, vec![tag("p"), Value::Undefined]);
            }
            S::Null => return Self::arr(vm, vec![tag("p"), Value::Null]),
            S::Bool(b) => return Self::arr(vm, vec![tag("p"), Value::Bool(*b)]),
            S::Number(n) => return Self::arr(vm, vec![tag("p"), Value::Number(*n)]),
            S::BigInt(d) => return Self::arr(vm, vec![tag("bi"), Value::str(d)]),
            S::String(u) => return Self::arr(vm, vec![tag("p"), s(u)]),
            S::Ref(i) => return Self::arr(vm, vec![tag("ref"), Value::Number(f64::from(*i))]),
            S::Port(i) => return Self::arr(vm, vec![tag("port"), Value::Number(f64::from(*i))]),
            _ => {}
        }
        let id = Value::Number(f64::from(self.next_id));
        self.next_id += 1;
        let items = match v {
            S::Object(p) => {
                let l = self.props(vm, p);
                vec![tag("o"), id, l]
            }
            S::Array(len, p) => {
                let l = self.props(vm, p);
                vec![tag("a"), id, Value::Number(f64::from(*len)), l]
            }
            S::Date(t) => vec![tag("d"), id, Value::Number(*t)],
            S::RegExp(src, flags) => vec![tag("r"), id, s(src), Value::str(flags)],
            S::BooleanObject(b) => vec![tag("B"), id, Value::Bool(*b)],
            S::NumberObject(n) => vec![tag("N"), id, Value::Number(*n)],
            S::StringObject(u) => vec![tag("S"), id, s(u)],
            S::BigIntObject(d) => vec![tag("Z"), id, Value::str(d)],
            S::Map(entries) => {
                let mut list = Vec::with_capacity(entries.len());
                for (k, val) in entries {
                    let k = self.write(vm, k);
                    let val = self.write(vm, val);
                    list.push(Self::arr(vm, vec![k, val]));
                }
                let l = Self::arr(vm, list);
                vec![tag("m"), id, l]
            }
            S::Set(values) => {
                let mut list = Vec::with_capacity(values.len());
                for val in values {
                    list.push(self.write(vm, val));
                }
                let l = Self::arr(vm, list);
                vec![tag("s"), id, l]
            }
            S::ArrayBuffer(b) => {
                let ab = new_array_buffer(vm, b.clone());
                vec![tag("ab"), id, ab]
            }
            S::TypedArray {
                kind,
                buffer,
                offset,
                length,
            } => {
                let b = self.write(vm, buffer);
                let name = TYPED_ARRAYS
                    .get(usize::from(*kind))
                    .copied()
                    .unwrap_or("Uint8Array");
                vec![
                    tag("ta"),
                    id,
                    Value::str(name),
                    b,
                    Value::Number(*offset as f64),
                    Value::Number(*length as f64),
                ]
            }
            S::DataView {
                buffer,
                offset,
                length,
            } => {
                let b = self.write(vm, buffer);
                vec![
                    tag("dv"),
                    id,
                    b,
                    Value::Number(*offset as f64),
                    Value::Number(*length as f64),
                ]
            }
            S::Error {
                name,
                message,
                stack,
            } => vec![
                tag("e"),
                id,
                Value::str(name),
                message.as_ref().map_or(Value::Undefined, s),
                stack.as_ref().map_or(Value::Undefined, s),
            ],
            S::DomException {
                name,
                message,
                stack,
            } => vec![
                tag("x"),
                id,
                s(message),
                Value::str(name),
                stack.as_ref().map_or(Value::Undefined, s),
            ],
            S::WasmModule(bytes) => {
                let ab = new_array_buffer(vm, bytes.to_vec());
                vec![tag("wasm"), id, ab]
            }
            S::Blob { mime, bytes } => {
                let ab = new_array_buffer(vm, bytes.to_vec());
                vec![tag("blob"), id, Value::str(mime), ab]
            }
            S::File {
                name,
                mime,
                last_modified,
                bytes,
            } => {
                let ab = new_array_buffer(vm, bytes.to_vec());
                vec![
                    tag("file"),
                    id,
                    s(name),
                    Value::str(mime),
                    Value::Number(*last_modified),
                    ab,
                ]
            }
            S::ImageData {
                width,
                height,
                color_space,
                data,
            } => {
                let ab = new_array_buffer(vm, data.to_vec());
                vec![
                    tag("imgdata"),
                    id,
                    Value::Number(f64::from(*width)),
                    Value::Number(f64::from(*height)),
                    Value::str(color_space),
                    ab,
                ]
            }
            S::ImageBitmap {
                width,
                height,
                data,
            } => {
                let ab = new_array_buffer(vm, data.to_vec());
                vec![
                    tag("imgbmp"),
                    id,
                    Value::Number(f64::from(*width)),
                    Value::Number(f64::from(*height)),
                    ab,
                ]
            }
            S::CryptoKey(k) => {
                let sealed = crate::crypto::seal(vm, k.clone());
                vec![tag("cryptokey"), id, sealed]
            }
            S::FsHandle(t) => vec![tag("fsh"), id, Value::str(t)],
            S::Geometry(name, numbers) => {
                let list = numbers.iter().map(|n| Value::Number(*n)).collect();
                let list = Value::Object(vm.new_array(list));
                vec![tag("geo"), id, Value::str(name), list]
            }
            S::OffscreenCanvas {
                width,
                height,
                link,
            } => vec![
                tag("offscreen"),
                id,
                Value::Number(f64::from(*width)),
                Value::Number(f64::from(*height)),
                Value::Number(*link as f64),
            ],
            S::Undefined
            | S::WorkerFailed
            | S::Null
            | S::Bool(_)
            | S::Number(_)
            | S::BigInt(_)
            | S::String(_)
            | S::Ref(_)
            | S::Port(_) => unreachable!("primitives are handled above"),
        };
        Self::arr(vm, items)
    }
}

/// Converts a serialized value into a record in the current realm (the
/// receiving `workers.js` rebuilds the objects from it).
pub fn to_record(vm: &mut Vm, value: &SerializedValue) -> Value {
    Writer { next_id: 0 }.write(vm, value)
}

// ------------------------------------------------------------ wire format

/// Deepest nesting the wire format carries: [`encode`] marks deeper values
/// invalid (the receiver drops the message) and [`decode`] refuses them,
/// so neither side recurses without bound.
pub const MAX_WIRE_DEPTH: usize = 128;

/// Encodes a serialized value as bytes, for messages that cross processes
/// (the browser relays them between renderers without looking inside; see
/// [`super::remote`]). [`decode`] is the inverse.
pub fn encode(value: &SerializedValue) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    put_value(&mut out, value, 0);
    out
}

/// Decodes bytes made by [`encode`]; `None` if they are malformed (the
/// payload came from another process: never trust it).
pub fn decode(bytes: &[u8]) -> Option<SerializedValue> {
    let mut r = WireReader { bytes, pos: 0 };
    let v = r.value(0)?;
    (r.pos == bytes.len()).then_some(v)
}

fn put_u64(out: &mut Vec<u8>, mut n: u64) {
    loop {
        let b = (n & 0x7f) as u8;
        n >>= 7;
        if n == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn put_f64(out: &mut Vec<u8>, f: f64) {
    out.extend_from_slice(&f.to_bits().to_le_bytes());
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_u64(out, b.len() as u64);
    out.extend_from_slice(b);
}

fn put_wstr(out: &mut Vec<u8>, s: &[u16]) {
    put_u64(out, s.len() as u64);
    for u in s {
        out.extend_from_slice(&u.to_le_bytes());
    }
}

fn put_props(out: &mut Vec<u8>, props: &[(WStr, SerializedValue)], depth: usize) {
    put_u64(out, props.len() as u64);
    for (k, v) in props {
        put_wstr(out, k);
        put_value(out, v, depth + 1);
    }
}

/// The tag of a value nested too deeply (never decoded).
const TOO_DEEP: u8 = 0xff;

fn put_value(out: &mut Vec<u8>, v: &SerializedValue, depth: usize) {
    use SerializedValue as S;
    if depth > MAX_WIRE_DEPTH {
        out.push(TOO_DEEP);
        return;
    }
    match v {
        S::Undefined => out.push(0),
        S::WorkerFailed => out.push(33),
        S::Null => out.push(1),
        S::Bool(b) => out.push(if *b { 3 } else { 2 }),
        S::Number(n) => {
            out.push(4);
            put_f64(out, *n);
        }
        S::BigInt(s) => {
            out.push(5);
            put_bytes(out, s.as_bytes());
        }
        S::String(s) => {
            out.push(6);
            put_wstr(out, s);
        }
        S::Ref(id) => {
            out.push(7);
            put_u64(out, u64::from(*id));
        }
        S::Object(p) => {
            out.push(8);
            put_props(out, p, depth);
        }
        S::Array(len, p) => {
            out.push(9);
            put_u64(out, u64::from(*len));
            put_props(out, p, depth);
        }
        S::Date(t) => {
            out.push(10);
            put_f64(out, *t);
        }
        S::RegExp(src, flags) => {
            out.push(11);
            put_wstr(out, src);
            put_bytes(out, flags.as_bytes());
        }
        S::BooleanObject(b) => out.push(if *b { 13 } else { 12 }),
        S::NumberObject(n) => {
            out.push(14);
            put_f64(out, *n);
        }
        S::StringObject(s) => {
            out.push(15);
            put_wstr(out, s);
        }
        S::BigIntObject(s) => {
            out.push(16);
            put_bytes(out, s.as_bytes());
        }
        S::Map(entries) => {
            out.push(17);
            put_u64(out, entries.len() as u64);
            for (k, v) in entries {
                put_value(out, k, depth + 1);
                put_value(out, v, depth + 1);
            }
        }
        S::Set(items) => {
            out.push(18);
            put_u64(out, items.len() as u64);
            for v in items {
                put_value(out, v, depth + 1);
            }
        }
        S::ArrayBuffer(b) => {
            out.push(19);
            put_bytes(out, b);
        }
        S::TypedArray {
            kind,
            buffer,
            offset,
            length,
        } => {
            out.push(20);
            out.push(*kind);
            put_value(out, buffer, depth + 1);
            put_u64(out, *offset);
            put_u64(out, *length);
        }
        S::DataView {
            buffer,
            offset,
            length,
        } => {
            out.push(21);
            put_value(out, buffer, depth + 1);
            put_u64(out, *offset);
            put_u64(out, *length);
        }
        S::Error {
            name,
            message,
            stack,
        } => {
            out.push(22);
            put_bytes(out, name.as_bytes());
            for part in [message, stack] {
                match part {
                    Some(s) => {
                        out.push(1);
                        put_wstr(out, s);
                    }
                    None => out.push(0),
                }
            }
        }
        S::DomException {
            name,
            message,
            stack,
        } => {
            out.push(23);
            put_bytes(out, name.as_bytes());
            put_wstr(out, message);
            match stack {
                Some(s) => {
                    out.push(1);
                    put_wstr(out, s);
                }
                None => out.push(0),
            }
        }
        S::Blob { mime, bytes } => {
            out.push(24);
            put_bytes(out, mime.as_bytes());
            put_bytes(out, bytes);
        }
        S::File {
            name,
            mime,
            last_modified,
            bytes,
        } => {
            out.push(25);
            put_wstr(out, name);
            put_bytes(out, mime.as_bytes());
            put_f64(out, *last_modified);
            put_bytes(out, bytes);
        }
        S::Port(i) => {
            out.push(26);
            put_u64(out, u64::from(*i));
        }
        S::WasmModule(bytes) => {
            out.push(27);
            put_bytes(out, bytes);
        }
        S::ImageData {
            width,
            height,
            color_space,
            data,
        } => {
            out.push(28);
            put_u64(out, u64::from(*width));
            put_u64(out, u64::from(*height));
            put_bytes(out, color_space.as_bytes());
            put_bytes(out, data);
        }
        S::ImageBitmap {
            width,
            height,
            data,
        } => {
            out.push(29);
            put_u64(out, u64::from(*width));
            put_u64(out, u64::from(*height));
            put_bytes(out, data);
        }
        S::OffscreenCanvas {
            width,
            height,
            link,
        } => {
            out.push(30);
            put_u64(out, u64::from(*width));
            put_u64(out, u64::from(*height));
            put_u64(out, *link);
        }
        S::CryptoKey(k) => {
            out.push(31);
            put_bytes(out, &k.encode());
        }
        S::FsHandle(t) => {
            out.push(32);
            put_bytes(out, t.as_bytes());
        }
        S::Geometry(name, numbers) => {
            out.push(34);
            put_bytes(out, name.as_bytes());
            let bytes: Vec<u8> = numbers.iter().flat_map(|n| n.to_le_bytes()).collect();
            put_bytes(out, &bytes);
        }
    }
}

struct WireReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl WireReader<'_> {
    fn byte(&mut self) -> Option<u8> {
        let b = *self.bytes.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }

    fn u64(&mut self) -> Option<u64> {
        let mut n = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.byte()?;
            n |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Some(n);
            }
        }
        None
    }

    fn u32(&mut self) -> Option<u32> {
        u32::try_from(self.u64()?).ok()
    }

    /// A count of items of at least `unit` bytes each that the remaining
    /// input can hold.
    fn len(&mut self, unit: usize) -> Option<usize> {
        let n = usize::try_from(self.u64()?).ok()?;
        (n.checked_mul(unit)? <= self.bytes.len() - self.pos).then_some(n)
    }

    fn f64(&mut self) -> Option<f64> {
        let b = self.bytes.get(self.pos..self.pos + 8)?;
        self.pos += 8;
        Some(f64::from_bits(u64::from_le_bytes(b.try_into().ok()?)))
    }

    fn bytes(&mut self) -> Option<&[u8]> {
        let n = self.len(1)?;
        let b = &self.bytes[self.pos..self.pos + n];
        self.pos += n;
        Some(b)
    }

    fn text(&mut self) -> Option<String> {
        std::str::from_utf8(self.bytes()?).ok().map(str::to_owned)
    }

    fn wstr(&mut self) -> Option<WStr> {
        let n = self.len(2)?;
        let out = self.bytes[self.pos..self.pos + n * 2]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        self.pos += n * 2;
        Some(out)
    }

    fn props(&mut self, depth: usize) -> Option<Vec<(WStr, SerializedValue)>> {
        let n = self.len(2)?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            let k = self.wstr()?;
            out.push((k, self.value(depth + 1)?));
        }
        Some(out)
    }

    fn value(&mut self, depth: usize) -> Option<SerializedValue> {
        use SerializedValue as S;
        if depth > MAX_WIRE_DEPTH {
            return None;
        }
        Some(match self.byte()? {
            0 => S::Undefined,
            33 => S::WorkerFailed,
            1 => S::Null,
            2 => S::Bool(false),
            3 => S::Bool(true),
            4 => S::Number(self.f64()?),
            5 => S::BigInt(self.text()?),
            6 => S::String(self.wstr()?),
            7 => S::Ref(self.u32()?),
            8 => S::Object(self.props(depth)?),
            9 => {
                let len = self.u32()?;
                S::Array(len, self.props(depth)?)
            }
            10 => S::Date(self.f64()?),
            11 => {
                let src = self.wstr()?;
                S::RegExp(src, self.text()?)
            }
            12 => S::BooleanObject(false),
            13 => S::BooleanObject(true),
            14 => S::NumberObject(self.f64()?),
            15 => S::StringObject(self.wstr()?),
            16 => S::BigIntObject(self.text()?),
            17 => {
                let n = self.len(2)?;
                let mut e = Vec::with_capacity(n);
                for _ in 0..n {
                    let k = self.value(depth + 1)?;
                    e.push((k, self.value(depth + 1)?));
                }
                S::Map(e)
            }
            18 => {
                let n = self.len(1)?;
                let mut e = Vec::with_capacity(n);
                for _ in 0..n {
                    e.push(self.value(depth + 1)?);
                }
                S::Set(e)
            }
            19 => S::ArrayBuffer(self.bytes()?.to_vec()),
            20 => {
                let kind = self.byte()?;
                if usize::from(kind) >= TYPED_ARRAYS.len() {
                    return None;
                }
                let buffer = Box::new(self.value(depth + 1)?);
                S::TypedArray {
                    kind,
                    buffer,
                    offset: self.u64()?,
                    length: self.u64()?,
                }
            }
            21 => {
                let buffer = Box::new(self.value(depth + 1)?);
                S::DataView {
                    buffer,
                    offset: self.u64()?,
                    length: self.u64()?,
                }
            }
            22 => {
                let name = self.text()?;
                let mut parts = [None, None];
                for p in &mut parts {
                    *p = match self.byte()? {
                        0 => None,
                        1 => Some(self.wstr()?),
                        _ => return None,
                    };
                }
                let [message, stack] = parts;
                S::Error {
                    name,
                    message,
                    stack,
                }
            }
            23 => {
                let name = self.text()?;
                let message = self.wstr()?;
                let stack = match self.byte()? {
                    0 => None,
                    1 => Some(self.wstr()?),
                    _ => return None,
                };
                S::DomException {
                    name,
                    message,
                    stack,
                }
            }
            24 => {
                let mime = self.text()?;
                S::Blob {
                    mime,
                    bytes: Arc::from(self.bytes()?),
                }
            }
            25 => {
                let name = self.wstr()?;
                let mime = self.text()?;
                let last_modified = self.f64()?;
                S::File {
                    name,
                    mime,
                    last_modified,
                    bytes: Arc::from(self.bytes()?),
                }
            }
            26 => S::Port(self.u32()?),
            27 => S::WasmModule(Arc::from(self.bytes()?)),
            28 => {
                let width = self.u32()?;
                let height = self.u32()?;
                let color_space = self.text()?;
                S::ImageData {
                    width,
                    height,
                    color_space,
                    data: Arc::from(self.bytes()?),
                }
            }
            29 => {
                let width = self.u32()?;
                let height = self.u32()?;
                S::ImageBitmap {
                    width,
                    height,
                    data: Arc::from(self.bytes()?),
                }
            }
            30 => {
                let width = self.u32()?;
                let height = self.u32()?;
                S::OffscreenCanvas {
                    width,
                    height,
                    link: self.u64()?,
                }
            }
            31 => S::CryptoKey(crate::crypto::SealedKey::decode(self.bytes()?)?),
            32 => S::FsHandle(String::from_utf8(self.bytes()?.to_vec()).ok()?),
            34 => {
                let name = String::from_utf8(self.bytes()?.to_vec()).ok()?;
                let numbers = self
                    .bytes()?
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .take(MAX_GEOMETRY as usize)
                    .map(|b| f64::from_le_bytes(*b))
                    .collect();
                S::Geometry(name, numbers)
            }
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use SerializedValue as S;

    fn w(s: &str) -> WStr {
        s.encode_utf16().collect()
    }

    /// A value with every kind, shared sub-objects and a cycle.
    pub(crate) fn sample() -> SerializedValue {
        S::Object(vec![
            (w("n"), S::Number(1.5)),
            (w("s"), S::String(vec![0xD800, 0x41])),
            (w("big"), S::BigInt("123456789012345678901234567890".into())),
            (
                w("list"),
                S::Array(
                    3,
                    vec![
                        (w("0"), S::Date(5.0)),
                        (w("2"), S::RegExp(w("a+"), "gi".into())),
                    ],
                ),
            ),
            (
                w("map"),
                S::Map(vec![(
                    S::String(w("k")),
                    S::Set(vec![S::Null, S::Bool(true)]),
                )]),
            ),
            (
                w("view"),
                S::TypedArray {
                    kind: 1,
                    buffer: Box::new(S::ArrayBuffer(vec![1, 2, 3, 4])),
                    offset: 1,
                    length: 2,
                },
            ),
            (
                w("dv"),
                S::DataView {
                    buffer: Box::new(S::Ref(7)),
                    offset: 0,
                    length: 4,
                },
            ),
            (
                w("err"),
                S::Error {
                    name: "TypeError".into(),
                    message: Some(w("bad")),
                    stack: None,
                },
            ),
            (
                w("dom"),
                S::DomException {
                    name: "NotFoundError".into(),
                    message: w("gone"),
                    stack: Some(w("NotFoundError: gone
    at x.js:1:1")),
                },
            ),
            (
                w("blob"),
                S::Blob {
                    mime: "text/plain".into(),
                    bytes: Arc::from(&b"hi"[..]),
                },
            ),
            (w("wasm"), S::WasmModule(Arc::from(&b"\0asm\x01\0\0\0"[..]))),
            (
                w("file"),
                S::File {
                    name: w("a.txt"),
                    mime: String::new(),
                    last_modified: 42.0,
                    bytes: Arc::from(&b"x"[..]),
                },
            ),
            (
                w("boxed"),
                S::Set(vec![
                    S::BooleanObject(false),
                    S::NumberObject(2.0),
                    S::StringObject(w("x")),
                    S::BigIntObject("7".into()),
                ]),
            ),
            (
                w("key"),
                S::CryptoKey(crate::crypto::SealedKey {
                    key_type: "secret".into(),
                    extractable: false,
                    algorithm: r#"{"name":"AES-GCM","length":128}"#.into(),
                    usages: "encrypt,decrypt".into(),
                    data: vec![7; 16],
                }),
            ),
            (
                w("handle"),
                S::FsHandle(r#"["file","a",0,["a"],"https://a.test"]"#.into()),
            ),
            (
                w("point"),
                S::Geometry("DOMPoint".into(), vec![1.0, -0.0, f64::INFINITY, 0.5]),
            ),
            (w("self"), S::Ref(0)),
            (w("port"), S::Port(0)),
        ])
    }

    #[test]
    fn records_round_trip_through_a_vm() {
        let mut rt = oxide_js::Runtime::new_bare();
        let vm = rt.vm_mut();
        let v = sample();
        let rec = to_record(vm, &v);
        let back = from_record(vm, &rec).expect("valid record");
        assert_eq!(back, v);
    }

    #[test]
    fn serialized_values_move_between_threads() {
        let v = sample();
        let msg = SerializedMessage {
            value: v.clone(),
            ports: vec![PortId(9)],
        };
        let back = std::thread::spawn(move || {
            // Rebuilt and re-read in a runtime of another thread.
            let mut rt = oxide_js::Runtime::new_bare();
            let vm = rt.vm_mut();
            let rec = to_record(vm, &msg.value);
            let value = from_record(vm, &rec).expect("valid");
            SerializedMessage {
                value,
                ports: msg.ports,
            }
        })
        .join()
        .expect("thread");
        assert_eq!(back.value, v);
        assert_eq!(back.ports, vec![PortId(9)]);
        assert!(v.approx_size() > 0 && v.is_object());
    }

    #[test]
    fn invalid_records_are_data_clone_errors() {
        let mut rt = oxide_js::Runtime::new_bare();
        let vm = rt.vm_mut();
        let _env = crate::install(vm, rustomium_dom::Dom::new(), "about:blank");
        // Wrong ids, unknown tags and forward references are rejected.
        for src in [
            "['o', 1, []]",
            "['zz', 0]",
            "['ref', 0]",
            "['ta', 0, 'NoSuchArray', ['ab', 1, new ArrayBuffer(1)], 0, 1]",
            "['ab', 0, (() => { const b = new ArrayBuffer(1); b.transfer(); return b; })()]",
        ] {
            let realm = vm.realm;
            let rec = vm.eval_script_in(src, realm).expect("eval");
            vm.root(&rec);
            assert!(from_record(vm, &rec).is_err(), "{src}");
        }
    }

    #[test]
    fn wire_format_round_trips_and_rejects_garbage() {
        let v = sample();
        let bytes = encode(&v);
        assert_eq!(decode(&bytes), Some(v));
        for extra in [
            S::Port(3),
            S::Blob {
                mime: "text/plain".into(),
                bytes: Arc::from(&b"hi"[..]),
            },
            S::Error {
                name: "TypeError".into(),
                message: Some(w("m")),
                stack: None,
            },
        ] {
            assert_eq!(decode(&encode(&extra)), Some(extra));
        }
        // Truncations, trailing bytes, unknown tags, huge lengths and deep
        // nesting are refused, never panic.
        for n in 0..bytes.len() {
            assert_eq!(decode(&bytes[..n]), None);
        }
        let mut long = bytes.clone();
        long.push(0);
        assert_eq!(decode(&long), None);
        assert_eq!(decode(&[99]), None);
        assert_eq!(decode(&[6, 0xff, 0xff, 0xff, 0xff, 0x0f]), None);
        let deep: Vec<u8> = std::iter::repeat_n([18u8, 1], MAX_WIRE_DEPTH + 2)
            .flatten()
            .chain([0])
            .collect();
        assert_eq!(decode(&deep), None);
        let mut nested = S::Null;
        for _ in 0..MAX_WIRE_DEPTH + 5 {
            nested = S::Set(vec![nested]);
        }
        assert_eq!(decode(&encode(&nested)), None);
    }
}
