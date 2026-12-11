//! ArrayBuffer ([§25.1](https://tc39.es/ecma262/#sec-arraybuffer-objects)),
//! SharedArrayBuffer ([§25.2](https://tc39.es/ecma262/#sec-sharedarraybuffer-objects))
//! and DataView ([§25.3](https://tc39.es/ecma262/#sec-dataview-objects)).

use oxide_js_vm::object::{ArrayBufferData, DataViewData, TypedKind};
use oxide_js_vm::typed::{raw_to_value, value_to_raw};
use oxide_js_vm::{CallCtx, JsObject, JsResult, ObjRef, ObjectKind, PropertyKey, Value, Vm};

use crate::util::{make_ctor, relative_index, species_constructor, species_getter, to_string_tag};

/// Largest data block we are willing to allocate (bytes).
pub(crate) const MAX_ALLOC: usize = 1 << 30;

type R = JsResult<Value>;

pub(crate) fn init(vm: &mut Vm) {
    init_array_buffer(vm);
    init_shared_array_buffer(vm);
    init_data_view(vm);
}

// ------------------------------------------------------------ helpers

/// (shared, detached, byte length, max length) of an ArrayBuffer object.
pub(crate) fn buf_info(vm: &Vm, o: ObjRef) -> Option<(bool, bool, usize, Option<usize>)> {
    match &vm.obj_for_kind(o).kind {
        ObjectKind::ArrayBuffer(d) => Some((d.shared, d.bytes.is_none(), d.bytes.len(), d.max_len)),
        _ => None,
    }
}

/// IsDetachedBuffer.
pub(crate) fn is_detached(vm: &Vm, b: ObjRef) -> bool {
    matches!(&vm.obj_for_kind(b).kind, ObjectKind::ArrayBuffer(d) if d.bytes.is_none())
}

/// IsFixedLengthArrayBuffer.
pub(crate) fn is_fixed_length(vm: &Vm, b: ObjRef) -> bool {
    !matches!(&vm.obj_for_kind(b).kind, ObjectKind::ArrayBuffer(d) if d.max_len.is_some())
}

/// The bytes of a (non-detached) buffer.
pub(crate) fn bytes(vm: &Vm, b: ObjRef) -> Option<&[u8]> {
    match &vm.obj_for_kind(b).kind {
        ObjectKind::ArrayBuffer(d) => d.bytes.get(),
        _ => None,
    }
}

/// Mutable bytes of a (non-detached) buffer.
pub(crate) fn bytes_mut(vm: &mut Vm, b: ObjRef) -> Option<&mut [u8]> {
    match &mut vm.obj_mut(b).kind {
        ObjectKind::ArrayBuffer(d) => d.bytes.get_mut(),
        _ => None,
    }
}

/// GetValueFromBuffer (little-endian unless `big`).
pub(crate) fn get_value(
    vm: &Vm,
    b: ObjRef,
    index: usize,
    kind: TypedKind,
    little: bool,
) -> Option<Value> {
    let data = bytes(vm, b)?;
    let end = index.checked_add(kind.size())?;
    let mut raw = data.get(index..end)?.to_vec();
    if !little {
        raw.reverse();
    }
    Some(raw_to_value(kind, &raw))
}

/// SetValueInBuffer (value already converted).
pub(crate) fn set_value(
    vm: &mut Vm,
    b: ObjRef,
    index: usize,
    kind: TypedKind,
    v: &Value,
    little: bool,
) {
    let mut raw = value_to_raw(kind, &f16_exact(kind, v));
    if !little {
        raw.reverse();
    }
    if let Some(data) = bytes_mut(vm, b)
        && let Some(end) = index.checked_add(raw.len())
        && let Some(dst) = data.get_mut(index..end)
    {
        dst.copy_from_slice(&raw);
    }
}

/// Rounds `x` to the nearest IEEE binary16 value (ties to even), as an f64.
pub(crate) fn round_f16(x: f64) -> f64 {
    if x.is_nan() || x.is_infinite() || x == 0.0 {
        return x;
    }
    let a = x.abs();
    if a >= 65520.0 {
        return f64::INFINITY.copysign(x);
    }
    // Unbiased exponent of `a` (a is a normal f64 here unless tiny).
    let e = ((a.to_bits() >> 52) & 0x7ff) as i32 - 1023;
    let q = 2f64.powi(e.max(-14) - 10);
    let r = (a / q).round_ties_even() * q;
    r.copysign(x)
}

/// For Float16 targets, pre-rounds Numbers to an exactly representable
/// value so the VM's conversion is exact.
pub(crate) fn f16_exact(kind: TypedKind, v: &Value) -> Value {
    match (kind, v) {
        (TypedKind::Float16, Value::Number(n)) => Value::Number(round_f16(*n)),
        _ => v.clone(),
    }
}

/// Allocates a buffer object with the given prototype.
pub(crate) fn new_buffer(
    vm: &mut Vm,
    proto: ObjRef,
    len: usize,
    max: Option<usize>,
    shared: bool,
) -> ObjRef {
    vm.alloc(JsObject::new(
        Some(proto),
        ObjectKind::ArrayBuffer(Box::new(ArrayBufferData {
            // A fixed-length SharedArrayBuffer's memory can be shared with
            // other agents (threads); a growable one stays in this agent.
            bytes: match vm.shared_memory {
                Some(alloc) if shared && max.is_none() => alloc(len).into(),
                _ => Some(vec![0; len]).into(),
            },
            max_len: max,
            shared,
            detach_key: Value::Undefined,
        })),
    ))
}

/// AllocateArrayBuffer / AllocateSharedArrayBuffer
/// ([§25.1.3.1](https://tc39.es/ecma262/#sec-allocatearraybuffer)).
pub(crate) fn allocate_buffer(
    vm: &mut Vm,
    ctor: ObjRef,
    len: usize,
    max: Option<usize>,
    shared: bool,
) -> JsResult<ObjRef> {
    if let Some(m) = max
        && len > m
    {
        return Err(vm.range_error("byteLength exceeds maxByteLength"));
    }
    let proto = if shared {
        vm.get_prototype_from_constructor(ctor, |i| i.shared_array_buffer_prototype)?
    } else {
        vm.get_prototype_from_constructor(ctor, |i| i.array_buffer_prototype)?
    };
    if len > MAX_ALLOC {
        return Err(vm.range_error("Array buffer allocation failed"));
    }
    Ok(new_buffer(vm, proto, len, max, shared))
}

/// AllocateArrayBuffer(%ArrayBuffer%, len) without user-visible lookups.
pub(crate) fn allocate_plain(vm: &mut Vm, len: usize) -> JsResult<ObjRef> {
    if len > MAX_ALLOC {
        return Err(vm.range_error("Array buffer allocation failed"));
    }
    let proto = vm.intrinsics().array_buffer_prototype;
    Ok(new_buffer(vm, proto, len, None, false))
}

fn this_buffer(vm: &mut Vm, this: &Value, shared: bool, method: &str) -> JsResult<ObjRef> {
    if let Value::Object(o) = this
        && let Some((s, ..)) = buf_info(vm, *o)
        && s == shared
    {
        return Ok(*o);
    }
    Err(vm.type_error(&format!("{method} called on incompatible receiver")))
}

/// GetArrayBufferMaxByteLengthOption.
fn max_byte_length_option(vm: &mut Vm, options: &Value) -> JsResult<Option<usize>> {
    let Value::Object(o) = options else {
        return Ok(None);
    };
    let m = vm.get(*o, &PropertyKey::from_static("maxByteLength"), options)?;
    if m.is_undefined() {
        return Ok(None);
    }
    let m = vm.to_index(&m)?;
    if m > MAX_ALLOC {
        return Err(vm.range_error("maxByteLength is too large"));
    }
    Ok(Some(m))
}

// -------------------------------------------------------- ArrayBuffer

fn init_array_buffer(vm: &mut Vm) {
    let proto = vm.new_object();
    vm.intrinsics_mut().array_buffer_prototype = proto;
    let ctor = make_ctor(vm, "ArrayBuffer", 1, array_buffer_ctor, proto);
    vm.intrinsics_mut().extra.insert("ArrayBuffer", ctor);
    vm.define_method(ctor, "isView", 1, |vm, c| {
        Ok(Value::Bool(match c.arg(0) {
            Value::Object(o) => matches!(
                vm.obj_for_kind(o).kind,
                ObjectKind::TypedArray(_) | ObjectKind::DataView(_)
            ),
            _ => false,
        }))
    });
    species_getter(vm, ctor);
    vm.define_getter(
        proto,
        "byteLength",
        |vm, c| {
            let b = this_buffer(vm, &c.this, false, "ArrayBuffer.prototype.byteLength")?;
            Ok(Value::Number(buf_info(vm, b).map_or(0, |i| i.2) as f64))
        },
        None,
    );
    vm.define_getter(
        proto,
        "detached",
        |vm, c| {
            let b = this_buffer(vm, &c.this, false, "ArrayBuffer.prototype.detached")?;
            Ok(Value::Bool(is_detached(vm, b)))
        },
        None,
    );
    vm.define_getter(
        proto,
        "maxByteLength",
        |vm, c| {
            let b = this_buffer(vm, &c.this, false, "ArrayBuffer.prototype.maxByteLength")?;
            let (_, det, len, max) = buf_info(vm, b).unwrap_or((false, true, 0, None));
            Ok(Value::Number(if det {
                0.0
            } else {
                max.unwrap_or(len) as f64
            }))
        },
        None,
    );
    vm.define_getter(
        proto,
        "resizable",
        |vm, c| {
            let b = this_buffer(vm, &c.this, false, "ArrayBuffer.prototype.resizable")?;
            Ok(Value::Bool(!is_fixed_length(vm, b)))
        },
        None,
    );
    vm.define_method(proto, "resize", 1, array_buffer_resize);
    vm.define_method(proto, "slice", 2, |vm, c| buffer_slice(vm, c, false));
    vm.define_method(proto, "transfer", 0, |vm, c| {
        array_buffer_transfer(vm, c, TransferMode::Preserve)
    });
    vm.define_method(proto, "transferToFixedLength", 0, |vm, c| {
        array_buffer_transfer(vm, c, TransferMode::Fixed)
    });
    vm.define_method(proto, "transferToImmutable", 0, |vm, c| {
        array_buffer_transfer(vm, c, TransferMode::Immutable)
    });
    vm.define_method(proto, "sliceToImmutable", 2, slice_to_immutable);
    vm.define_getter(
        proto,
        "immutable",
        |vm, c| {
            let b = this_buffer(vm, &c.this, false, "ArrayBuffer.prototype.immutable")?;
            Ok(Value::Bool(is_immutable(vm, b)))
        },
        None,
    );
    to_string_tag(vm, proto, "ArrayBuffer");
}

/// ArrayBuffer ( length [ , options ] ) ([§25.1.4.1](https://tc39.es/ecma262/#sec-arraybuffer-length)).
fn array_buffer_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("Constructor ArrayBuffer requires 'new'"));
    };
    let len = vm.to_index(&c.arg(0))?;
    let max = max_byte_length_option(vm, &c.arg(1))?;
    Ok(Value::Object(allocate_buffer(vm, nt, len, max, false)?))
}

/// ArrayBuffer.prototype.resize ( newLength ) ([§25.1.6.6](https://tc39.es/ecma262/#sec-arraybuffer.prototype.resize)).
fn array_buffer_resize(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let b = this_buffer(vm, &c.this, false, "ArrayBuffer.prototype.resize")?;
    let Some((_, _, _, Some(max))) = buf_info(vm, b) else {
        return Err(vm.type_error("ArrayBuffer.prototype.resize called on a fixed-length buffer"));
    };
    let new_len = vm.to_index(&c.arg(0))?;
    if is_detached(vm, b) {
        return Err(vm.type_error("ArrayBuffer is detached"));
    }
    if new_len > max {
        return Err(vm.range_error("new length exceeds maxByteLength"));
    }
    if new_len > MAX_ALLOC {
        return Err(vm.range_error("Array buffer allocation failed"));
    }
    if let ObjectKind::ArrayBuffer(d) = &mut vm.obj_mut(b).kind
        && !d.bytes.resize(new_len)
    {
        return Err(vm.range_error("Array buffer allocation failed"));
    }
    Ok(Value::Undefined)
}

/// ArrayBuffer.prototype.slice / SharedArrayBuffer.prototype.slice
/// ([§25.1.6.7](https://tc39.es/ecma262/#sec-arraybuffer.prototype.slice),
/// [§25.2.5.6](https://tc39.es/ecma262/#sec-sharedarraybuffer.prototype.slice)).
fn buffer_slice(vm: &mut Vm, c: &CallCtx<'_>, shared: bool) -> R {
    let name = if shared {
        "SharedArrayBuffer"
    } else {
        "ArrayBuffer"
    };
    let o = this_buffer(vm, &c.this, shared, &format!("{name}.prototype.slice"))?;
    if is_detached(vm, o) {
        return Err(vm.type_error("ArrayBuffer is detached"));
    }
    let len = buf_info(vm, o).map_or(0, |i| i.2) as f64;
    let first = relative_index(vm, &c.arg(0), len, 0.0)?;
    let fin = relative_index(vm, &c.arg(1), len, len)?;
    let new_len = (fin - first).max(0.0);
    let default = vm.intrinsic(name).unwrap_or(vm.intrinsics().object);
    let ctor = species_constructor(vm, o, default)?;
    let new = vm.construct(&ctor, &[Value::Number(new_len)], None)?;
    let Value::Object(n) = new else {
        return Err(vm.type_error("species constructor returned a non-object"));
    };
    match buf_info(vm, n) {
        Some((s, ..)) if s == shared => {}
        _ => return Err(vm.type_error(&format!("species constructor did not return a {name}"))),
    }
    if !shared && is_detached(vm, n) {
        return Err(vm.type_error("species constructor returned a detached buffer"));
    }
    if !shared && is_immutable(vm, n) {
        return Err(vm.type_error("species constructor returned an immutable buffer"));
    }
    if n == o {
        return Err(vm.type_error("species constructor returned the same buffer"));
    }
    if (buf_info(vm, n).map_or(0, |i| i.2) as f64) < new_len {
        return Err(vm.type_error("species constructor returned a too small buffer"));
    }
    if is_detached(vm, o) {
        return Err(vm.type_error("ArrayBuffer is detached"));
    }
    let cur_len = buf_info(vm, o).map_or(0, |i| i.2) as f64;
    if first < cur_len {
        let count = new_len.min(cur_len - first) as usize;
        let first = first as usize;
        let src: Vec<u8> = bytes(vm, o)
            .and_then(|d| d.get(first..first + count))
            .map(<[u8]>::to_vec)
            .unwrap_or_default();
        if let Some(d) = bytes_mut(vm, n)
            && let Some(dst) = d.get_mut(..src.len())
        {
            dst.copy_from_slice(&src);
        }
    }
    Ok(new)
}

/// ArrayBufferCopyAndDetach ([§25.1.3.3](https://tc39.es/ecma262/#sec-arraybuffercopyanddetach)).
/// Result kind of ArrayBufferCopyAndDetach.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TransferMode {
    Preserve,
    Fixed,
    Immutable,
}

fn array_buffer_transfer(vm: &mut Vm, c: &CallCtx<'_>, mode: TransferMode) -> R {
    let o = this_buffer(vm, &c.this, false, "ArrayBuffer.prototype.transfer")?;
    let new_len = if c.arg(0).is_undefined() {
        buf_info(vm, o).map_or(0, |i| i.2)
    } else {
        vm.to_index(&c.arg(0))?
    };
    if is_detached(vm, o) {
        return Err(vm.type_error("ArrayBuffer is detached"));
    }
    if is_immutable(vm, o) {
        return Err(vm.type_error("ArrayBuffer is immutable"));
    }
    let (_, _, _, max) = buf_info(vm, o).unwrap_or((false, true, 0, None));
    let new_max = if mode == TransferMode::Preserve {
        max
    } else {
        None
    };
    if let ObjectKind::ArrayBuffer(d) = &vm.obj_for_kind(o).kind
        && !d.detach_key.is_undefined()
    {
        return Err(vm.type_error("ArrayBuffer is not detachable"));
    }
    let ab = vm
        .intrinsic("ArrayBuffer")
        .unwrap_or(vm.intrinsics().object);
    let n = allocate_buffer(vm, ab, new_len, new_max, false)?;
    let old = match &mut vm.obj_mut(o).kind {
        ObjectKind::ArrayBuffer(d) => d.bytes.take_vec().unwrap_or_default(),
        _ => Vec::new(),
    };
    if let Some(d) = bytes_mut(vm, n) {
        let k = old.len().min(new_len);
        d[..k].copy_from_slice(&old[..k]);
    }
    if mode == TransferMode::Immutable {
        set_immutable(vm, n);
    }
    Ok(Value::Object(n))
}

/// ArrayBuffer.prototype.sliceToImmutable ( start, end ) (immutable ArrayBuffer proposal).
fn slice_to_immutable(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let o = this_buffer(vm, &c.this, false, "ArrayBuffer.prototype.sliceToImmutable")?;
    if is_detached(vm, o) {
        return Err(vm.type_error("ArrayBuffer is detached"));
    }
    let len = buf_info(vm, o).map_or(0, |i| i.2) as f64;
    let first = relative_index(vm, &c.arg(0), len, 0.0)?;
    let fin = relative_index(vm, &c.arg(1), len, len)?;
    let new_len = (fin - first).max(0.0) as usize;
    if is_detached(vm, o) {
        return Err(vm.type_error("ArrayBuffer is detached"));
    }
    let cur = buf_info(vm, o).map_or(0, |i| i.2) as f64;
    if cur < fin {
        return Err(vm.range_error("ArrayBuffer was shrunk"));
    }
    let first = first as usize;
    let data: Vec<u8> = bytes(vm, o)
        .and_then(|d| d.get(first..first + new_len))
        .map(<[u8]>::to_vec)
        .unwrap_or_default();
    let n = allocate_plain(vm, new_len)?;
    if let Some(d) = bytes_mut(vm, n) {
        d[..data.len()].copy_from_slice(&data);
    }
    set_immutable(vm, n);
    Ok(Value::Object(n))
}

/// Marker stored in `[[ArrayBufferDetachKey]]` of immutable buffers (which
/// are also non-detachable).
const IMMUTABLE_KEY: &str = "oxide-js:immutable";

/// IsImmutableBuffer.
pub(crate) fn is_immutable(vm: &Vm, b: ObjRef) -> bool {
    matches!(&vm.obj_for_kind(b).kind, ObjectKind::ArrayBuffer(d) if matches!(&d.detach_key, Value::String(s) if s.eq_str(IMMUTABLE_KEY)))
}

fn set_immutable(vm: &mut Vm, b: ObjRef) {
    if let ObjectKind::ArrayBuffer(d) = &mut vm.obj_mut(b).kind {
        d.detach_key = Value::str(IMMUTABLE_KEY);
    }
}

// -------------------------------------------------- SharedArrayBuffer

fn init_shared_array_buffer(vm: &mut Vm) {
    let proto = vm.new_object();
    vm.intrinsics_mut().shared_array_buffer_prototype = proto;
    let ctor = make_ctor(vm, "SharedArrayBuffer", 1, shared_array_buffer_ctor, proto);
    vm.intrinsics_mut().extra.insert("SharedArrayBuffer", ctor);
    species_getter(vm, ctor);
    vm.define_getter(
        proto,
        "byteLength",
        |vm, c| {
            let b = this_buffer(vm, &c.this, true, "SharedArrayBuffer.prototype.byteLength")?;
            Ok(Value::Number(buf_info(vm, b).map_or(0, |i| i.2) as f64))
        },
        None,
    );
    vm.define_getter(
        proto,
        "growable",
        |vm, c| {
            let b = this_buffer(vm, &c.this, true, "SharedArrayBuffer.prototype.growable")?;
            Ok(Value::Bool(!is_fixed_length(vm, b)))
        },
        None,
    );
    vm.define_getter(
        proto,
        "maxByteLength",
        |vm, c| {
            let b = this_buffer(
                vm,
                &c.this,
                true,
                "SharedArrayBuffer.prototype.maxByteLength",
            )?;
            let (_, _, len, max) = buf_info(vm, b).unwrap_or((true, false, 0, None));
            Ok(Value::Number(max.unwrap_or(len) as f64))
        },
        None,
    );
    vm.define_method(proto, "grow", 1, |vm, c| {
        let b = this_buffer(vm, &c.this, true, "SharedArrayBuffer.prototype.grow")?;
        let Some((_, _, cur, Some(max))) = buf_info(vm, b) else {
            return Err(
                vm.type_error("SharedArrayBuffer.prototype.grow called on a non-growable buffer")
            );
        };
        let new_len = vm.to_index(&c.arg(0))?;
        if new_len > max {
            return Err(vm.range_error("new length exceeds maxByteLength"));
        }
        if new_len < cur {
            return Err(vm.range_error("SharedArrayBuffer cannot shrink"));
        }
        if new_len > MAX_ALLOC {
            return Err(vm.range_error("Array buffer allocation failed"));
        }
        if let ObjectKind::ArrayBuffer(d) = &mut vm.obj_mut(b).kind
            && !d.bytes.resize(new_len)
        {
            return Err(vm.range_error("Array buffer allocation failed"));
        }
        Ok(Value::Undefined)
    });
    vm.define_method(proto, "slice", 2, |vm, c| buffer_slice(vm, c, true));
    to_string_tag(vm, proto, "SharedArrayBuffer");
}

/// SharedArrayBuffer ( length [ , options ] ) ([§25.2.3.1](https://tc39.es/ecma262/#sec-sharedarraybuffer-length)).
fn shared_array_buffer_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("Constructor SharedArrayBuffer requires 'new'"));
    };
    let len = vm.to_index(&c.arg(0))?;
    let max = max_byte_length_option(vm, &c.arg(1))?;
    Ok(Value::Object(allocate_buffer(vm, nt, len, max, true)?))
}

// ----------------------------------------------------------- DataView

fn dv_info(vm: &Vm, o: ObjRef) -> Option<(ObjRef, usize, Option<usize>)> {
    match &vm.obj_for_kind(o).kind {
        ObjectKind::DataView(d) => Some((d.buffer, d.offset, d.length)),
        _ => None,
    }
}

fn this_view(
    vm: &mut Vm,
    this: &Value,
    method: &str,
) -> JsResult<(ObjRef, ObjRef, usize, Option<usize>)> {
    if let Value::Object(o) = this
        && let Some((b, off, len)) = dv_info(vm, *o)
    {
        return Ok((*o, b, off, len));
    }
    Err(vm.type_error(&format!("{method} called on incompatible receiver")))
}

/// GetViewByteLength, or `None` when IsViewOutOfBounds.
fn view_byte_length(vm: &Vm, b: ObjRef, off: usize, len: Option<usize>) -> Option<usize> {
    if is_detached(vm, b) {
        return None;
    }
    let blen = buf_info(vm, b).map_or(0, |i| i.2);
    match len {
        Some(l) => (off.checked_add(l)? <= blen).then_some(l),
        None => (off <= blen).then(|| blen - off),
    }
}

fn init_data_view(vm: &mut Vm) {
    let proto = vm.new_object();
    vm.intrinsics_mut().data_view_prototype = proto;
    let ctor = make_ctor(vm, "DataView", 1, data_view_ctor, proto);
    vm.intrinsics_mut().extra.insert("DataView", ctor);
    vm.define_getter(
        proto,
        "buffer",
        |vm, c| {
            let (_, b, ..) = this_view(vm, &c.this, "DataView.prototype.buffer")?;
            Ok(Value::Object(b))
        },
        None,
    );
    vm.define_getter(
        proto,
        "byteLength",
        |vm, c| {
            let (_, b, off, len) = this_view(vm, &c.this, "DataView.prototype.byteLength")?;
            // Out-of-bounds (or detached) views report +0.
            Ok(Value::Number(
                view_byte_length(vm, b, off, len).map_or(0.0, |l| l as f64),
            ))
        },
        None,
    );
    vm.define_getter(
        proto,
        "byteOffset",
        |vm, c| {
            let (_, b, off, len) = this_view(vm, &c.this, "DataView.prototype.byteOffset")?;
            Ok(Value::Number(
                if view_byte_length(vm, b, off, len).is_some() {
                    off as f64
                } else {
                    0.0
                },
            ))
        },
        None,
    );
    macro_rules! accessors {
        ($($get:literal, $set:literal, $kind:expr);* $(;)?) => {
            $(
                vm.define_method(proto, $get, 1, |vm, c| get_view_value(vm, c, $kind));
                vm.define_method(proto, $set, 2, |vm, c| set_view_value(vm, c, $kind));
            )*
        };
    }
    accessors! {
        "getBigInt64", "setBigInt64", TypedKind::BigInt64;
        "getBigUint64", "setBigUint64", TypedKind::BigUint64;
        "getFloat16", "setFloat16", TypedKind::Float16;
        "getFloat32", "setFloat32", TypedKind::Float32;
        "getFloat64", "setFloat64", TypedKind::Float64;
        "getInt8", "setInt8", TypedKind::Int8;
        "getInt16", "setInt16", TypedKind::Int16;
        "getInt32", "setInt32", TypedKind::Int32;
        "getUint8", "setUint8", TypedKind::Uint8;
        "getUint16", "setUint16", TypedKind::Uint16;
        "getUint32", "setUint32", TypedKind::Uint32;
    }
    to_string_tag(vm, proto, "DataView");
}

/// DataView ( buffer [ , byteOffset [ , byteLength ] ] ) ([§25.3.2.1](https://tc39.es/ecma262/#sec-dataview-buffer-byteoffset-bytelength)).
fn data_view_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("Constructor DataView requires 'new'"));
    };
    let b = match c.arg(0) {
        Value::Object(b) if buf_info(vm, b).is_some() => b,
        _ => {
            return Err(
                vm.type_error("First argument to DataView constructor must be an ArrayBuffer")
            );
        }
    };
    let offset = vm.to_index(&c.arg(1))?;
    if is_detached(vm, b) {
        return Err(vm.type_error("ArrayBuffer is detached"));
    }
    let blen = buf_info(vm, b).map_or(0, |i| i.2);
    if offset > blen {
        return Err(vm.range_error("Start offset is outside the bounds of the buffer"));
    }
    let fixed = is_fixed_length(vm, b);
    let len_arg = c.arg(2);
    let view_len = if len_arg.is_undefined() {
        if fixed { Some(blen - offset) } else { None }
    } else {
        let l = vm.to_index(&len_arg)?;
        if offset.checked_add(l).is_none_or(|e| e > blen) {
            return Err(vm.range_error("Invalid DataView length"));
        }
        Some(l)
    };
    let proto = vm.get_prototype_from_constructor(nt, |i| i.data_view_prototype)?;
    if is_detached(vm, b) {
        return Err(vm.type_error("ArrayBuffer is detached"));
    }
    let blen = buf_info(vm, b).map_or(0, |i| i.2);
    if offset > blen {
        return Err(vm.range_error("Start offset is outside the bounds of the buffer"));
    }
    if !len_arg.is_undefined()
        && let Some(l) = view_len
        && offset + l > blen
    {
        return Err(vm.range_error("Invalid DataView length"));
    }
    let o = vm.alloc(JsObject::new(
        Some(proto),
        ObjectKind::DataView(Box::new(DataViewData {
            buffer: b,
            offset,
            length: view_len,
        })),
    ));
    Ok(Value::Object(o))
}

/// GetViewValue ([§25.3.1.5](https://tc39.es/ecma262/#sec-getviewvalue)).
fn get_view_value(vm: &mut Vm, c: &CallCtx<'_>, kind: TypedKind) -> R {
    let (_, b, off, len) = this_view(vm, &c.this, "DataView.prototype.get")?;
    let idx = vm.to_index(&c.arg(0))?;
    let little = c.arg(1).to_boolean();
    let Some(size) = view_byte_length(vm, b, off, len) else {
        return Err(vm.type_error("DataView is out of bounds"));
    };
    if idx.checked_add(kind.size()).is_none_or(|e| e > size) {
        return Err(vm.range_error("Offset is outside the bounds of the DataView"));
    }
    Ok(get_value(vm, b, idx + off, kind, little).unwrap_or(Value::Undefined))
}

/// SetViewValue ([§25.3.1.6](https://tc39.es/ecma262/#sec-setviewvalue)).
fn set_view_value(vm: &mut Vm, c: &CallCtx<'_>, kind: TypedKind) -> R {
    let (_, b, off, len) = this_view(vm, &c.this, "DataView.prototype.set")?;
    if is_immutable(vm, b) {
        return Err(vm.type_error("Cannot write to an immutable ArrayBuffer"));
    }
    let idx = vm.to_index(&c.arg(0))?;
    let v = vm.typed_array_coerce(kind, &c.arg(1))?;
    let little = c.arg(2).to_boolean();
    let Some(size) = view_byte_length(vm, b, off, len) else {
        return Err(vm.type_error("DataView is out of bounds"));
    };
    if idx.checked_add(kind.size()).is_none_or(|e| e > size) {
        return Err(vm.range_error("Offset is outside the bounds of the DataView"));
    }
    set_value(vm, b, idx + off, kind, &v, little);
    Ok(Value::Undefined)
}
