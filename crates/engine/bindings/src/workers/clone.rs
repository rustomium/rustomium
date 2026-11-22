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
    /// A transferred `MessagePort`: index into [`SerializedMessage::ports`].
    Port(u32),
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
            S::DomException { message, .. } => 32 + message.len() * 2,
            S::Blob { bytes, .. } | S::File { bytes, .. } => 32 + bytes.len(),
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
    match &vm.obj(o).kind {
        ObjectKind::ArrayBuffer(b) => match &b.bytes {
            Some(bytes) => Ok(bytes.clone()),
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
                S::DomException {
                    name: rstr(vm, &name)?,
                    message: wstr(vm, &message)?,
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
            "blob" => {
                let mime = a(vm, 2)?;
                let b = a(vm, 3)?;
                S::Blob {
                    mime: rstr(vm, &mime)?,
                    bytes: buffer_bytes(vm, &b)?.into(),
                }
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

/// A new `ArrayBuffer` in the current realm.
pub(crate) fn new_array_buffer(vm: &mut Vm, bytes: Vec<u8>) -> Value {
    let proto = vm.current_realm().intrinsics.array_buffer_prototype;
    let o = vm.new_object_with(
        Some(proto),
        ObjectKind::ArrayBuffer(Box::new(ArrayBufferData {
            bytes: Some(bytes),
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
            S::Undefined => return Self::arr(vm, vec![tag("p"), Value::Undefined]),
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
            S::DomException { name, message } => vec![tag("x"), id, s(message), Value::str(name)],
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
            S::Undefined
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
                },
            ),
            (
                w("blob"),
                S::Blob {
                    mime: "text/plain".into(),
                    bytes: Arc::from(&b"hi"[..]),
                },
            ),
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
}
