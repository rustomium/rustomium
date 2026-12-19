//! TypedArray objects ([§23.2](https://tc39.es/ecma262/#sec-typedarray-objects)):
//! %TypedArray%, %TypedArray.prototype% and the concrete constructors.
//! Also initializes ArrayBuffer/SharedArrayBuffer/DataView
//! ([`crate::buffer`]) and Atomics ([`crate::atomics`]).

use oxide_js_vm::conv::{same_value_zero, strict_equals};
use oxide_js_vm::object::{TypedArrayData, TypedKind};
use oxide_js_vm::shape::attrs;
use oxide_js_vm::{CallCtx, JsObject, JsResult, JsStr, ObjRef, ObjectKind, PropertyKey, Value, Vm};

use crate::array::{key, merge_sort};
use crate::buffer::{
    self, allocate_plain, buf_info, bytes, bytes_mut, is_detached, is_fixed_length, set_value,
};
use crate::iterator::create_array_iterator;
use crate::util::{define_global, relative_index, species_constructor, species_getter};

type R = JsResult<Value>;

/// All concrete element types, in constructor definition order.
pub(crate) const KINDS: [TypedKind; 12] = [
    TypedKind::Int8,
    TypedKind::Uint8,
    TypedKind::Uint8Clamped,
    TypedKind::Int16,
    TypedKind::Uint16,
    TypedKind::Int32,
    TypedKind::Uint32,
    TypedKind::Float16,
    TypedKind::Float32,
    TypedKind::Float64,
    TypedKind::BigInt64,
    TypedKind::BigUint64,
];

fn proto_name(k: TypedKind) -> &'static str {
    match k {
        TypedKind::Int8 => "Int8Array.prototype",
        TypedKind::Uint8 => "Uint8Array.prototype",
        TypedKind::Uint8Clamped => "Uint8ClampedArray.prototype",
        TypedKind::Int16 => "Int16Array.prototype",
        TypedKind::Uint16 => "Uint16Array.prototype",
        TypedKind::Int32 => "Int32Array.prototype",
        TypedKind::Uint32 => "Uint32Array.prototype",
        TypedKind::Float16 => "Float16Array.prototype",
        TypedKind::Float32 => "Float32Array.prototype",
        TypedKind::Float64 => "Float64Array.prototype",
        TypedKind::BigInt64 => "BigInt64Array.prototype",
        TypedKind::BigUint64 => "BigUint64Array.prototype",
    }
}

pub(crate) fn init(vm: &mut Vm) {
    buffer::init(vm);

    // §23.2.1 %TypedArray%
    let fp = vm.intrinsics().function_prototype;
    let proto = vm.new_object();
    vm.intrinsics_mut().typed_array_prototype = proto;
    let ta = vm.new_native(
        "TypedArray",
        0,
        |vm, _| Err(vm.type_error("Abstract class TypedArray not directly constructable")),
        true,
    );
    vm.set_proto_raw(ta, Some(fp));
    vm.define_value(ta, "prototype", Value::Object(proto), 0);
    vm.define_value(proto, "constructor", Value::Object(ta), attrs::WC);
    vm.intrinsics_mut().typed_array = ta;
    vm.define_method(ta, "from", 1, ta_from);
    vm.define_method(ta, "of", 0, ta_of);
    species_getter(vm, ta);

    // §23.2.3 %TypedArray.prototype%
    vm.define_getter(
        proto,
        "buffer",
        |vm, c| Ok(Value::Object(this_ta(vm, &c.this, "buffer")?.1)),
        None,
    );
    vm.define_getter(
        proto,
        "byteLength",
        |vm, c| {
            let (o, ..) = this_ta(vm, &c.this, "byteLength")?;
            let size = kind_of(vm, o).size();
            Ok(Value::Number(
                vm.typed_array_length(o).map_or(0, |l| l * size) as f64,
            ))
        },
        None,
    );
    vm.define_getter(
        proto,
        "byteOffset",
        |vm, c| {
            let (o, _, off) = this_ta(vm, &c.this, "byteOffset")?;
            Ok(Value::Number(if vm.typed_array_length(o).is_some() {
                off as f64
            } else {
                0.0
            }))
        },
        None,
    );
    vm.define_getter(
        proto,
        "length",
        |vm, c| {
            let (o, ..) = this_ta(vm, &c.this, "length")?;
            Ok(Value::Number(vm.typed_array_length(o).unwrap_or(0) as f64))
        },
        None,
    );
    // Guard of the VM's `length` shortcut (`Vm::typed_length_fast`).
    vm.guard_install(
        oxide_js_vm::guard::TYPED_ARRAY_PROTO,
        proto,
        vec![PropertyKey::from_static("length")],
        Vec::new(),
    );
    let tag = PropertyKey::Symbol(vm.symbols.to_string_tag.clone());
    vm.define_getter(
        proto,
        tag,
        |vm, c| {
            Ok(match &c.this {
                Value::Object(o) => match vm.typed_array_kind(*o) {
                    Some(k) => Value::str(k.name()),
                    None => Value::Undefined,
                },
                _ => Value::Undefined,
            })
        },
        None,
    );
    let methods: &[(&str, u32, oxide_js_vm::NativeFn)] = &[
        ("at", 1, at),
        ("copyWithin", 2, copy_within),
        ("entries", 0, |vm, c| iter(vm, c, 2)),
        ("every", 1, every),
        ("fill", 1, fill),
        ("filter", 1, filter),
        ("find", 1, find),
        ("findIndex", 1, find_index),
        ("findLast", 1, find_last),
        ("findLastIndex", 1, find_last_index),
        ("forEach", 1, for_each),
        ("includes", 1, includes),
        ("indexOf", 1, index_of),
        ("join", 1, join),
        ("keys", 0, |vm, c| iter(vm, c, 0)),
        ("lastIndexOf", 1, last_index_of),
        ("map", 1, map),
        ("reduce", 1, reduce),
        ("reduceRight", 1, reduce_right),
        ("reverse", 0, reverse),
        ("set", 1, set),
        ("slice", 2, slice),
        ("some", 1, some),
        ("sort", 1, sort),
        ("subarray", 2, subarray),
        ("toLocaleString", 0, to_locale_string),
        ("toReversed", 0, to_reversed),
        ("toSorted", 1, to_sorted),
        ("with", 2, with),
    ];
    for &(name, len, f) in methods {
        vm.define_method(proto, name, len, f);
    }
    let values = vm.define_method(proto, "values", 0, |vm, c| iter(vm, c, 1));
    let ik = PropertyKey::Symbol(vm.symbols.iterator.clone());
    vm.define_value(proto, ik, Value::Object(values), attrs::WC);
    if let Some(ts) = vm.intrinsic("Array.prototype.toString") {
        vm.define_value(proto, "toString", Value::Object(ts), attrs::WC);
    }

    // §23.2.6 / §23.2.7 concrete constructors.
    for (i, kind) in KINDS.iter().enumerate() {
        let p = vm.new_object_with(Some(proto), ObjectKind::Ordinary);
        let c = vm.new_native(kind.name(), 3, ta_ctor, true);
        if let ObjectKind::Native(n) = &mut vm.obj_mut(c).kind {
            n.slots = vec![Value::Number(i as f64)];
        }
        vm.set_proto_raw(c, Some(ta));
        vm.define_value(c, "prototype", Value::Object(p), 0);
        vm.define_value(p, "constructor", Value::Object(c), attrs::WC);
        let bpe = Value::Number(kind.size() as f64);
        vm.define_value(c, "BYTES_PER_ELEMENT", bpe.clone(), 0);
        vm.define_value(p, "BYTES_PER_ELEMENT", bpe, 0);
        define_global(vm, kind.name(), Value::Object(c));
        vm.intrinsics_mut().extra.insert(kind.name(), c);
        vm.intrinsics_mut().extra.insert(proto_name(*kind), p);
    }

    if let (Some(c), Some(p)) = (
        vm.intrinsic("Uint8Array"),
        vm.intrinsic("Uint8Array.prototype"),
    ) {
        crate::base64::init(vm, c, p);
    }
    crate::atomics::init(vm);
    crate::array::init_from_async(vm);
}

// ------------------------------------------------------------ helpers

fn kind_of(vm: &Vm, o: ObjRef) -> TypedKind {
    vm.typed_array_kind(o).unwrap_or(TypedKind::Uint8)
}

fn ta_parts(vm: &Vm, o: ObjRef) -> Option<(TypedKind, ObjRef, usize, Option<usize>)> {
    match &vm.obj_for_kind(o).kind {
        ObjectKind::TypedArray(t) => Some((t.kind, t.buffer, t.offset, t.length)),
        _ => None,
    }
}

/// RequireInternalSlot(O, [[TypedArrayName]]): (object, buffer, offset).
fn this_ta(vm: &mut Vm, this: &Value, method: &str) -> JsResult<(ObjRef, ObjRef, usize)> {
    if let Value::Object(o) = this
        && let Some((_, b, off, _)) = ta_parts(vm, *o)
    {
        return Ok((*o, b, off));
    }
    Err(vm.type_error(&format!(
        "%TypedArray%.prototype.{method} called on incompatible receiver"
    )))
}

/// ValidateTypedArray ([§23.2.4.4](https://tc39.es/ecma262/#sec-validatetypedarray)): (object, length).
fn validate(vm: &mut Vm, v: &Value, method: &str) -> JsResult<(ObjRef, usize)> {
    validate_mode(vm, v, method, false)
}

/// ValidateTypedArray with access mode ~write~.
fn validate_w(vm: &mut Vm, v: &Value, method: &str) -> JsResult<(ObjRef, usize)> {
    validate_mode(vm, v, method, true)
}

fn validate_mode(vm: &mut Vm, v: &Value, method: &str, write: bool) -> JsResult<(ObjRef, usize)> {
    let Value::Object(o) = v else {
        return Err(vm.type_error(&format!("{method}: not a typed array")));
    };
    let Some((_, b, _, _)) = ta_parts(vm, *o) else {
        return Err(vm.type_error(&format!("{method}: not a typed array")));
    };
    if write && buffer::is_immutable(vm, b) {
        return Err(vm.type_error(&format!(
            "{method}: typed array is backed by an immutable buffer"
        )));
    }
    match vm.typed_array_length(*o) {
        Some(l) => Ok((*o, l)),
        None => Err(vm.type_error(&format!(
            "{method}: typed array is detached or out of bounds"
        ))),
    }
}

/// Reads element `i` (Get(O, i) for a typed array; undefined if invalid).
fn get_el(vm: &mut Vm, o: ObjRef, i: f64) -> Value {
    if i < 0.0 {
        return Value::Undefined;
    }
    match vm.typed_array_length(o) {
        Some(l) if (i as usize) < l => vm
            .typed_array_read(o, i as usize)
            .unwrap_or(Value::Undefined),
        _ => Value::Undefined,
    }
}

/// TypedArraySetElement: converts then writes if the index is valid.
fn set_el(vm: &mut Vm, o: ObjRef, i: f64, v: &Value) -> JsResult<()> {
    let kind = kind_of(vm, o);
    let nv = vm.typed_array_coerce(kind, v)?;
    write_el(vm, o, i, &nv);
    Ok(())
}

/// Writes an already converted value if the index is valid.
fn write_el(vm: &mut Vm, o: ObjRef, i: f64, nv: &Value) {
    let nv = &buffer::f16_exact(kind_of(vm, o), nv);
    if i >= 0.0
        && let Some(l) = vm.typed_array_length(o)
        && (i as usize) < l
    {
        vm.typed_array_write(o, i as usize, nv);
    }
}

fn callback(vm: &mut Vm, f: &Value, method: &str) -> JsResult<()> {
    if !vm.is_callable(f) {
        return Err(vm.type_error(&format!(
            "%TypedArray%.prototype.{method}: callback is not a function"
        )));
    }
    Ok(())
}

/// Creates a typed array object over `buffer`.
fn make_ta(
    vm: &mut Vm,
    proto: ObjRef,
    kind: TypedKind,
    buffer: ObjRef,
    offset: usize,
    length: Option<usize>,
) -> ObjRef {
    vm.alloc(JsObject::new(
        Some(proto),
        ObjectKind::TypedArray(Box::new(TypedArrayData {
            kind,
            buffer,
            offset,
            length,
        })),
    ))
}

/// AllocateTypedArrayBuffer: a fresh typed array of `len` elements.
fn alloc_ta(vm: &mut Vm, proto: ObjRef, kind: TypedKind, len: usize) -> JsResult<ObjRef> {
    let Some(bytes) = len.checked_mul(kind.size()) else {
        return Err(vm.range_error("Invalid typed array length"));
    };
    let b = allocate_plain(vm, bytes)?;
    Ok(make_ta(vm, proto, kind, b, 0, Some(len)))
}

/// TypedArrayCreateFromConstructor ([§23.2.4.2](https://tc39.es/ecma262/#sec-typedarraycreatefromconstructor)).
fn create_from_ctor(vm: &mut Vm, ctor: &Value, args: &[Value]) -> JsResult<ObjRef> {
    create_from_ctor_mode(vm, ctor, args, false)
}

fn create_from_ctor_mode(
    vm: &mut Vm,
    ctor: &Value,
    args: &[Value],
    write: bool,
) -> JsResult<ObjRef> {
    let r = vm.construct(ctor, args, None)?;
    let (o, len) = validate_mode(vm, &r, "TypedArray constructor", write)?;
    if let [Value::Number(n)] = args
        && (len as f64) < *n
    {
        return Err(
            vm.type_error("Derived TypedArray constructor created an array which was too small")
        );
    }
    Ok(o)
}

/// TypedArraySpeciesCreate ([§23.2.4.1](https://tc39.es/ecma262/#sec-typedarray-species-create)).
fn species_create(vm: &mut Vm, exemplar: ObjRef, args: &[Value]) -> JsResult<ObjRef> {
    let kind = kind_of(vm, exemplar);
    let default = vm
        .intrinsic(kind.name())
        .unwrap_or(vm.intrinsics().typed_array);
    let ctor = species_constructor(vm, exemplar, default)?;
    let r = create_from_ctor_mode(vm, &ctor, args, true)?;
    if kind_of(vm, r).is_bigint() != kind.is_bigint() {
        return Err(vm.type_error(
            "TypedArray species constructor returned an array with a different content type",
        ));
    }
    Ok(r)
}

/// TypedArrayCreateSameType.
fn create_same_type(vm: &mut Vm, exemplar: ObjRef, len: usize) -> JsResult<ObjRef> {
    let kind = kind_of(vm, exemplar);
    let ctor = vm
        .intrinsic(kind.name())
        .unwrap_or(vm.intrinsics().typed_array);
    create_from_ctor(vm, &Value::Object(ctor), &[Value::Number(len as f64)])
}

// --------------------------------------------------------- constructors

/// TypedArray ( ...args ) ([§23.2.5.1](https://tc39.es/ecma262/#sec-typedarray)).
fn ta_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let idx = match vm.native_slots(c.callee).first() {
        Some(Value::Number(n)) => *n as usize,
        _ => 0,
    };
    let kind = KINDS[idx.min(KINDS.len() - 1)];
    let Some(nt) = c.new_target else {
        return Err(vm.type_error(&format!("Constructor {} requires 'new'", kind.name())));
    };
    let pname = proto_name(kind);
    let first = c.arg(0);
    let Value::Object(fo) = first else {
        // Length (or no arguments).
        let len = if c.args.is_empty() {
            0
        } else {
            vm.to_index(&first)?
        };
        let proto = vm.get_prototype_from_constructor_named(nt, pname)?;
        return Ok(Value::Object(alloc_ta(vm, proto, kind, len)?));
    };
    let proto = vm.get_prototype_from_constructor_named(nt, pname)?;
    // InitializeTypedArrayFromTypedArray
    if let Some((skind, _, _, _)) = ta_parts(vm, fo) {
        let Some(len) = vm.typed_array_length(fo) else {
            return Err(vm.type_error("source typed array is detached or out of bounds"));
        };
        if skind.is_bigint() != kind.is_bigint() {
            return Err(vm.type_error("Cannot mix BigInt and other types"));
        }
        let o = alloc_ta(vm, proto, kind, len)?;
        copy_elements(vm, fo, 0, o, 0, len);
        return Ok(Value::Object(o));
    }
    // InitializeTypedArrayFromArrayBuffer
    if buf_info(vm, fo).is_some() {
        let size = kind.size();
        let offset = vm.to_index(&c.arg(1))?;
        if !offset.is_multiple_of(size) {
            return Err(vm.range_error(&format!(
                "start offset of {} should be a multiple of {size}",
                kind.name()
            )));
        }
        let len_arg = c.arg(2);
        let new_len = if len_arg.is_undefined() {
            None
        } else {
            Some(vm.to_index(&len_arg)?)
        };
        if is_detached(vm, fo) {
            return Err(vm.type_error("ArrayBuffer is detached"));
        }
        let blen = buf_info(vm, fo).map_or(0, |i| i.2);
        let o = if new_len.is_none() && !is_fixed_length(vm, fo) {
            if offset > blen {
                return Err(vm.range_error("Start offset is outside the bounds of the buffer"));
            }
            make_ta(vm, proto, kind, fo, offset, None)
        } else {
            let len = match new_len {
                None => {
                    if !blen.is_multiple_of(size) {
                        return Err(vm.range_error(&format!(
                            "byte length of {} should be a multiple of {size}",
                            kind.name()
                        )));
                    }
                    if offset > blen {
                        return Err(
                            vm.range_error("Start offset is outside the bounds of the buffer")
                        );
                    }
                    (blen - offset) / size
                }
                Some(l) => {
                    if l.checked_mul(size)
                        .and_then(|b| b.checked_add(offset))
                        .is_none_or(|e| e > blen)
                    {
                        return Err(vm.range_error("Invalid typed array length"));
                    }
                    l
                }
            };
            make_ta(vm, proto, kind, fo, offset, Some(len))
        };
        return Ok(Value::Object(o));
    }
    // InitializeTypedArrayFromList / FromArrayLike
    let ik = PropertyKey::Symbol(vm.symbols.iterator.clone());
    let using = vm.get_method(&first, &ik)?;
    if !using.is_undefined() {
        let (it, next) = vm.get_iterator_from_method(&first, &using)?;
        vm.root(&it);
        vm.root(&next);
        let mut values = Vec::new();
        while let Some(v) = vm.iterator_step_value(&it, &next)? {
            vm.root(&v);
            values.push(v);
        }
        let o = alloc_ta(vm, proto, kind, values.len())?;
        for (k, v) in values.iter().enumerate() {
            set_el(vm, o, k as f64, v)?;
        }
        return Ok(Value::Object(o));
    }
    let len = crate::array::len_of(vm, fo)?;
    if len > buffer::MAX_ALLOC as f64 {
        return Err(vm.range_error("Invalid typed array length"));
    }
    let o = alloc_ta(vm, proto, kind, len as usize)?;
    let mut k = 0.0;
    while k < len {
        vm.tick(1)?;
        let v = vm.get(fo, &key(k), &first)?;
        vm.root(&v);
        set_el(vm, o, k, &v)?;
        k += 1.0;
    }
    Ok(Value::Object(o))
}

/// Copies `count` elements between typed arrays, converting element
/// types as needed (preserving bits for the same type).
fn copy_elements(vm: &mut Vm, src: ObjRef, si: usize, dst: ObjRef, di: usize, count: usize) {
    let (Some((sk, sb, so, _)), Some((dk, db, doff, _))) = (ta_parts(vm, src), ta_parts(vm, dst))
    else {
        return;
    };
    if sk == dk {
        let size = sk.size();
        let from = so + si * size;
        let n = count * size;
        let data: Vec<u8> = bytes(vm, sb)
            .and_then(|d| d.get(from..from + n))
            .map(<[u8]>::to_vec)
            .unwrap_or_default();
        let to = doff + di * size;
        if let Some(d) = bytes_mut(vm, db)
            && let Some(dst) = d.get_mut(to..to + data.len())
        {
            dst.copy_from_slice(&data);
        }
        return;
    }
    // Snapshot the source bytes first (handles overlapping buffers).
    let es = sk.size();
    let from = so + si * es;
    let raw: Vec<u8> = bytes(vm, sb)
        .and_then(|d| d.get(from..from + count * es))
        .map(<[u8]>::to_vec)
        .unwrap_or_default();
    for (k, chunk) in raw.chunks_exact(es).enumerate() {
        let v = oxide_js_vm::typed::raw_to_value(sk, chunk);
        set_value(vm, db, doff + (di + k) * dk.size(), dk, &v, true);
    }
}

/// %TypedArray%.from ( source [ , mapfn [ , thisArg ] ] ) ([§23.2.2.1](https://tc39.es/ecma262/#sec-%typedarray%.from)).
fn ta_from(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let ctor = c.this.clone();
    if !vm.is_constructor(&ctor) {
        return Err(vm.type_error("%TypedArray%.from: this is not a constructor"));
    }
    let mapfn = c.arg(1);
    let this_arg = c.arg(2);
    let mapping = !mapfn.is_undefined();
    if mapping && !vm.is_callable(&mapfn) {
        return Err(vm.type_error("%TypedArray%.from: mapper is not a function"));
    }
    let source = c.arg(0);
    let ik = PropertyKey::Symbol(vm.symbols.iterator.clone());
    let using = vm.get_method(&source, &ik)?;
    if !using.is_undefined() {
        let (it, next) = vm.get_iterator_from_method(&source, &using)?;
        vm.root(&it);
        vm.root(&next);
        let mut values = Vec::new();
        while let Some(v) = vm.iterator_step_value(&it, &next)? {
            vm.root(&v);
            values.push(v);
        }
        let t = create_from_ctor_mode(vm, &ctor, &[Value::Number(values.len() as f64)], true)?;
        for (k, v) in values.into_iter().enumerate() {
            let v = if mapping {
                vm.call(&mapfn, this_arg.clone(), &[v, Value::Number(k as f64)])?
            } else {
                v
            };
            set_el(vm, t, k as f64, &v)?;
        }
        return Ok(Value::Object(t));
    }
    let al = vm.to_object(&source)?;
    let len = crate::array::len_of(vm, al)?;
    let t = create_from_ctor_mode(vm, &ctor, &[Value::Number(len)], true)?;
    let mut k = 0.0;
    while k < len {
        vm.tick(1)?;
        let v = vm.get(al, &key(k), &Value::Object(al))?;
        vm.root(&v);
        let v = if mapping {
            vm.call(&mapfn, this_arg.clone(), &[v, Value::Number(k)])?
        } else {
            v
        };
        set_el(vm, t, k, &v)?;
        k += 1.0;
    }
    Ok(Value::Object(t))
}

/// %TypedArray%.of ( ...items ) ([§23.2.2.2](https://tc39.es/ecma262/#sec-%typedarray%.of)).
fn ta_of(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let ctor = c.this.clone();
    if !vm.is_constructor(&ctor) {
        return Err(vm.type_error("%TypedArray%.of: this is not a constructor"));
    }
    let t = create_from_ctor_mode(vm, &ctor, &[Value::Number(c.args.len() as f64)], true)?;
    for (k, v) in c.args.iter().enumerate() {
        set_el(vm, t, k as f64, v)?;
    }
    Ok(Value::Object(t))
}

// ------------------------------------------------------------ prototype

fn iter(vm: &mut Vm, c: &CallCtx<'_>, kind: u8) -> R {
    let (o, _) = validate(vm, &c.this, "%TypedArray%.prototype iterator")?;
    Ok(create_array_iterator(vm, Value::Object(o), kind))
}

/// §23.2.3.1 %TypedArray%.prototype.at
fn at(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, len) = validate(vm, &c.this, "%TypedArray%.prototype.at")?;
    let len = len as f64;
    let rel = vm.to_integer_or_infinity(&c.arg(0))?;
    let k = if rel >= 0.0 { rel } else { len + rel };
    if k < 0.0 || k >= len {
        return Ok(Value::Undefined);
    }
    Ok(get_el(vm, o, k))
}

/// §23.2.3.6 %TypedArray%.prototype.copyWithin
fn copy_within(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, len) = validate_w(vm, &c.this, "%TypedArray%.prototype.copyWithin")?;
    let len = len as f64;
    let to = relative_index(vm, &c.arg(0), len, 0.0)?;
    let from = relative_index(vm, &c.arg(1), len, 0.0)?;
    let fin = relative_index(vm, &c.arg(2), len, len)?;
    let count = (fin - from).min(len - to);
    if count > 0.0 {
        let Some(len) = vm.typed_array_length(o) else {
            return Err(vm.type_error("typed array is detached or out of bounds"));
        };
        let Some((kind, b, off, _)) = ta_parts(vm, o) else {
            return Ok(Value::Object(o));
        };
        let es = kind.size();
        let limit = len * es + off;
        let to_b = to as usize * es + off;
        let from_b = from as usize * es + off;
        // Clamp to the (possibly shrunk) current bounds.
        let cb = (count as usize * es).min(limit.saturating_sub(to_b.max(from_b)));
        if cb > 0
            && let Some(d) = bytes_mut(vm, b)
            && from_b + cb <= d.len()
            && to_b + cb <= d.len()
        {
            d.copy_within(from_b..from_b + cb, to_b);
        }
    }
    Ok(Value::Object(o))
}

/// Shared loop of every/some/forEach/find*: calls `f(value, index, O)`
/// for each index in order (descending when `rev`); stops when `stop`
/// returns true. Returns the stopping (index, value).
fn scan(
    vm: &mut Vm,
    c: &CallCtx<'_>,
    method: &str,
    rev: bool,
    stop: fn(&Value) -> bool,
) -> JsResult<Option<(f64, Value)>> {
    let (o, len) = validate(vm, &c.this, method)?;
    let f = c.arg(0);
    callback(vm, &f, method)?;
    let this_arg = c.arg(1);
    let len = len as f64;
    let mut i = 0.0;
    while i < len {
        vm.tick(1)?;
        let k = if rev { len - 1.0 - i } else { i };
        let v = get_el(vm, o, k);
        let r = vm.call(
            &f,
            this_arg.clone(),
            &[v.clone(), Value::Number(k), Value::Object(o)],
        )?;
        if stop(&r) {
            return Ok(Some((k, v)));
        }
        i += 1.0;
    }
    Ok(None)
}

fn every(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    Ok(Value::Bool(
        scan(vm, c, "every", false, |r| !r.to_boolean())?.is_none(),
    ))
}

fn some(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    Ok(Value::Bool(
        scan(vm, c, "some", false, Value::to_boolean)?.is_some(),
    ))
}

fn for_each(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    scan(vm, c, "forEach", false, |_| false)?;
    Ok(Value::Undefined)
}

fn find(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    Ok(scan(vm, c, "find", false, Value::to_boolean)?.map_or(Value::Undefined, |r| r.1))
}

fn find_index(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    Ok(Value::Number(
        scan(vm, c, "findIndex", false, Value::to_boolean)?.map_or(-1.0, |r| r.0),
    ))
}

fn find_last(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    Ok(scan(vm, c, "findLast", true, Value::to_boolean)?.map_or(Value::Undefined, |r| r.1))
}

fn find_last_index(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    Ok(Value::Number(
        scan(vm, c, "findLastIndex", true, Value::to_boolean)?.map_or(-1.0, |r| r.0),
    ))
}

/// §23.2.3.9 %TypedArray%.prototype.fill
fn fill(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, len) = validate_w(vm, &c.this, "%TypedArray%.prototype.fill")?;
    let kind = kind_of(vm, o);
    let v = vm.typed_array_coerce(kind, &c.arg(0))?;
    let v = buffer::f16_exact(kind, &v);
    let len = len as f64;
    let mut k = relative_index(vm, &c.arg(1), len, 0.0)?;
    let fin = relative_index(vm, &c.arg(2), len, len)?;
    let Some(len) = vm.typed_array_length(o) else {
        return Err(vm.type_error("typed array is detached or out of bounds"));
    };
    let fin = fin.min(len as f64);
    while k < fin {
        vm.typed_array_write(o, k as usize, &v);
        k += 1.0;
    }
    Ok(Value::Object(o))
}

/// §23.2.3.10 %TypedArray%.prototype.filter
fn filter(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, len) = validate(vm, &c.this, "%TypedArray%.prototype.filter")?;
    let f = c.arg(0);
    callback(vm, &f, "filter")?;
    let this_arg = c.arg(1);
    let mut kept = Vec::new();
    for k in 0..len {
        vm.tick(1)?;
        let v = get_el(vm, o, k as f64);
        let r = vm.call(
            &f,
            this_arg.clone(),
            &[v.clone(), Value::Number(k as f64), Value::Object(o)],
        )?;
        if r.to_boolean() {
            kept.push(v);
        }
    }
    let a = species_create(vm, o, &[Value::Number(kept.len() as f64)])?;
    for (n, v) in kept.iter().enumerate() {
        set_el(vm, a, n as f64, v)?;
    }
    Ok(Value::Object(a))
}

/// §23.2.3.16 %TypedArray%.prototype.includes
fn includes(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, len) = validate(vm, &c.this, "%TypedArray%.prototype.includes")?;
    let len = len as f64;
    if len == 0.0 {
        return Ok(Value::Bool(false));
    }
    let n = vm.to_integer_or_infinity(&c.arg(1))?;
    if n == f64::INFINITY {
        return Ok(Value::Bool(false));
    }
    let n = if n == f64::NEG_INFINITY { 0.0 } else { n };
    let mut k = if n >= 0.0 { n } else { (len + n).max(0.0) };
    let target = c.arg(0);
    while k < len {
        vm.tick(1)?;
        if same_value_zero(&get_el(vm, o, k), &target) {
            return Ok(Value::Bool(true));
        }
        k += 1.0;
    }
    Ok(Value::Bool(false))
}

/// §23.2.3.17 %TypedArray%.prototype.indexOf
fn index_of(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, len) = validate(vm, &c.this, "%TypedArray%.prototype.indexOf")?;
    let len = len as f64;
    if len == 0.0 {
        return Ok(Value::Number(-1.0));
    }
    let n = vm.to_integer_or_infinity(&c.arg(1))?;
    if n == f64::INFINITY {
        return Ok(Value::Number(-1.0));
    }
    let n = if n == f64::NEG_INFINITY { 0.0 } else { n };
    let mut k = if n >= 0.0 { n } else { (len + n).max(0.0) };
    let target = c.arg(0);
    // Elements beyond the current length are absent (HasProperty false).
    let cur = vm.typed_array_length(o).unwrap_or(0) as f64;
    let end = len.min(cur);
    while k < end {
        vm.tick(1)?;
        if strict_equals(&get_el(vm, o, k), &target) {
            return Ok(Value::Number(k));
        }
        k += 1.0;
    }
    Ok(Value::Number(-1.0))
}

/// §23.2.3.20 %TypedArray%.prototype.lastIndexOf
fn last_index_of(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, len) = validate(vm, &c.this, "%TypedArray%.prototype.lastIndexOf")?;
    let len = len as f64;
    if len == 0.0 {
        return Ok(Value::Number(-1.0));
    }
    let n = if c.args.len() > 1 {
        vm.to_integer_or_infinity(&c.arg(1))?
    } else {
        len - 1.0
    };
    if n == f64::NEG_INFINITY {
        return Ok(Value::Number(-1.0));
    }
    let mut k = if n >= 0.0 { n.min(len - 1.0) } else { len + n };
    let target = c.arg(0);
    while k >= 0.0 {
        vm.tick(1)?;
        let cur = vm.typed_array_length(o).unwrap_or(0) as f64;
        if k < cur && strict_equals(&get_el(vm, o, k), &target) {
            return Ok(Value::Number(k));
        }
        k -= 1.0;
    }
    Ok(Value::Number(-1.0))
}

/// §23.2.3.18 %TypedArray%.prototype.join
fn join(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, len) = validate(vm, &c.this, "%TypedArray%.prototype.join")?;
    let sep = if c.arg(0).is_undefined() {
        JsStr::from(",")
    } else {
        vm.to_string(&c.arg(0))?
    };
    let mut out: Vec<u16> = Vec::new();
    for k in 0..len {
        vm.tick(1)?;
        if k > 0 {
            out.extend_from_slice(sep.units());
        }
        let e = get_el(vm, o, k as f64);
        if !e.is_undefined() {
            out.extend_from_slice(vm.to_string(&e)?.units());
        }
        if out.len() > (1 << 30) {
            return Err(vm.range_error("Invalid string length"));
        }
    }
    Ok(Value::String(JsStr::from_vec(out)))
}

/// §23.2.3.31 %TypedArray%.prototype.toLocaleString
fn to_locale_string(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, len) = validate(vm, &c.this, "%TypedArray%.prototype.toLocaleString")?;
    let mut out: Vec<u16> = Vec::new();
    for k in 0..len {
        vm.tick(1)?;
        if k > 0 {
            out.push(u16::from(b','));
        }
        let e = get_el(vm, o, k as f64);
        if !e.is_nullish() {
            let r = crate::util::invoke(vm, &e, "toLocaleString", &[c.arg(0), c.arg(1)])?;
            out.extend_from_slice(vm.to_string(&r)?.units());
        }
    }
    Ok(Value::String(JsStr::from_vec(out)))
}

/// §23.2.3.21 %TypedArray%.prototype.map
fn map(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, len) = validate(vm, &c.this, "%TypedArray%.prototype.map")?;
    let f = c.arg(0);
    callback(vm, &f, "map")?;
    let this_arg = c.arg(1);
    let a = species_create(vm, o, &[Value::Number(len as f64)])?;
    for k in 0..len {
        vm.tick(1)?;
        let v = get_el(vm, o, k as f64);
        let r = vm.call(
            &f,
            this_arg.clone(),
            &[v, Value::Number(k as f64), Value::Object(o)],
        )?;
        set_el(vm, a, k as f64, &r)?;
    }
    Ok(Value::Object(a))
}

fn reduce_impl(vm: &mut Vm, c: &CallCtx<'_>, right: bool) -> R {
    let name = if right { "reduceRight" } else { "reduce" };
    let (o, len) = validate(vm, &c.this, name)?;
    let f = c.arg(0);
    callback(vm, &f, name)?;
    if len == 0 && c.args.len() < 2 {
        return Err(vm.type_error("Reduce of empty array with no initial value"));
    }
    let idx = |i: usize| if right { len - 1 - i } else { i };
    let mut i = 0;
    let mut acc = if c.args.len() >= 2 {
        c.arg(1)
    } else {
        i = 1;
        get_el(vm, o, idx(0) as f64)
    };
    while i < len {
        vm.tick(1)?;
        let k = idx(i);
        let v = get_el(vm, o, k as f64);
        acc = vm.call(
            &f,
            Value::Undefined,
            &[acc, v, Value::Number(k as f64), Value::Object(o)],
        )?;
        i += 1;
    }
    Ok(acc)
}

fn reduce(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    reduce_impl(vm, c, false)
}

fn reduce_right(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    reduce_impl(vm, c, true)
}

/// §23.2.3.25 %TypedArray%.prototype.reverse
fn reverse(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, len) = validate_w(vm, &c.this, "%TypedArray%.prototype.reverse")?;
    if len > 1 {
        let (lo, hi) = (0, len - 1);
        let (mut lo, mut hi) = (lo, hi);
        while lo < hi {
            let a = vm.typed_array_read(o, lo).unwrap_or(Value::Undefined);
            let b = vm.typed_array_read(o, hi).unwrap_or(Value::Undefined);
            vm.typed_array_write(o, lo, &b);
            vm.typed_array_write(o, hi, &a);
            lo += 1;
            hi -= 1;
        }
    }
    Ok(Value::Object(o))
}

/// §23.2.3.26 %TypedArray%.prototype.set
fn set(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (target, tb, _) = this_ta(vm, &c.this, "set")?;
    if buffer::is_immutable(vm, tb) {
        return Err(vm.type_error(
            "%TypedArray%.prototype.set: typed array is backed by an immutable buffer",
        ));
    }
    let off = vm.to_integer_or_infinity(&c.arg(1))?;
    if off < 0.0 {
        return Err(vm.range_error("offset is out of bounds"));
    }
    let source = c.arg(0);
    if let Value::Object(so) = source
        && ta_parts(vm, so).is_some()
    {
        // SetTypedArrayFromTypedArray
        let Some(tlen) = vm.typed_array_length(target) else {
            return Err(vm.type_error("typed array is detached or out of bounds"));
        };
        let Some(slen) = vm.typed_array_length(so) else {
            return Err(vm.type_error("source typed array is detached or out of bounds"));
        };
        if off == f64::INFINITY || slen as f64 + off > tlen as f64 {
            return Err(vm.range_error("offset is out of bounds"));
        }
        if kind_of(vm, so).is_bigint() != kind_of(vm, target).is_bigint() {
            return Err(vm.type_error("Cannot mix BigInt and other types"));
        }
        copy_elements(vm, so, 0, target, off as usize, slen);
        return Ok(Value::Undefined);
    }
    // SetTypedArrayFromArrayLike
    let Some(tlen) = vm.typed_array_length(target) else {
        return Err(vm.type_error("typed array is detached or out of bounds"));
    };
    let src = vm.to_object(&source)?;
    let slen = crate::array::len_of(vm, src)?;
    if off == f64::INFINITY || slen + off > tlen as f64 {
        return Err(vm.range_error("offset is out of bounds"));
    }
    let mut k = 0.0;
    while k < slen {
        vm.tick(1)?;
        let v = vm.get(src, &key(k), &Value::Object(src))?;
        vm.root(&v);
        set_el(vm, target, off + k, &v)?;
        k += 1.0;
    }
    Ok(Value::Undefined)
}

/// §23.2.3.27 %TypedArray%.prototype.slice
fn slice(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, len) = validate(vm, &c.this, "%TypedArray%.prototype.slice")?;
    let lenf = len as f64;
    let start = relative_index(vm, &c.arg(0), lenf, 0.0)?;
    let fin = relative_index(vm, &c.arg(1), lenf, lenf)?;
    let count = (fin - start).max(0.0);
    let a = species_create(vm, o, &[Value::Number(count)])?;
    if count > 0.0 {
        let Some(cur) = vm.typed_array_length(o) else {
            return Err(vm.type_error("typed array is detached or out of bounds"));
        };
        let fin = fin.min(cur as f64);
        let count = (fin - start).max(0.0) as usize;
        let start = start as usize;
        let (sk, ak) = (kind_of(vm, o), kind_of(vm, a));
        if sk == ak {
            let (Some((_, sb, so, _)), Some((_, ab, ao, _))) = (ta_parts(vm, o), ta_parts(vm, a))
            else {
                return Ok(Value::Object(a));
            };
            let es = sk.size();
            let mut si = start * es + so;
            let mut ti = ao;
            let end = ti + count * es;
            while ti < end {
                let byte = bytes(vm, sb).and_then(|d| d.get(si).copied());
                if let Some(byte) = byte
                    && let Some(d) = bytes_mut(vm, ab)
                    && let Some(t) = d.get_mut(ti)
                {
                    *t = byte;
                }
                si += 1;
                ti += 1;
            }
        } else {
            for n in 0..count {
                let v = get_el(vm, o, (start + n) as f64);
                set_el(vm, a, n as f64, &v)?;
            }
        }
    }
    Ok(Value::Object(a))
}

/// Numeric comparison for typed array sort (§23.2.4.7 CompareTypedArrayElements).
fn compare_elements(vm: &mut Vm, cmp: &Value, x: &Value, y: &Value) -> JsResult<f64> {
    if !cmp.is_undefined() {
        let r = vm.call(cmp, Value::Undefined, &[x.clone(), y.clone()])?;
        let v = vm.to_number(&r)?;
        return Ok(if v.is_nan() { 0.0 } else { v });
    }
    Ok(match (x, y) {
        (Value::Number(a), Value::Number(b)) => {
            if a.is_nan() && b.is_nan() {
                0.0
            } else if a.is_nan() {
                1.0
            } else if b.is_nan() || a < b {
                -1.0
            } else if a > b {
                1.0
            } else if *a == 0.0 && *b == 0.0 {
                match (a.is_sign_negative(), b.is_sign_negative()) {
                    (true, false) => -1.0,
                    (false, true) => 1.0,
                    _ => 0.0,
                }
            } else {
                0.0
            }
        }
        (Value::BigInt(a), Value::BigInt(b)) => match a.cmp(b) {
            std::cmp::Ordering::Less => -1.0,
            std::cmp::Ordering::Equal => 0.0,
            std::cmp::Ordering::Greater => 1.0,
        },
        _ => 0.0,
    })
}

fn sorted_values(vm: &mut Vm, o: ObjRef, len: usize, cmp: &Value) -> JsResult<Vec<Value>> {
    let items: Vec<Value> = (0..len).map(|k| get_el(vm, o, k as f64)).collect();
    let cmp = cmp.clone();
    merge_sort(vm, items, &mut |vm, x, y| compare_elements(vm, &cmp, x, y))
}

/// §23.2.3.29 %TypedArray%.prototype.sort
fn sort(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let cmp = c.arg(0);
    if !cmp.is_undefined() && !vm.is_callable(&cmp) {
        return Err(vm.type_error(
            "%TypedArray%.prototype.sort: comparator must be a function or undefined",
        ));
    }
    let (o, len) = validate_w(vm, &c.this, "%TypedArray%.prototype.sort")?;
    let sorted = sorted_values(vm, o, len, &cmp)?;
    for (j, v) in sorted.iter().enumerate() {
        set_el(vm, o, j as f64, v)?;
    }
    Ok(Value::Object(o))
}

/// §23.2.3.33 %TypedArray%.prototype.toSorted
fn to_sorted(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let cmp = c.arg(0);
    if !cmp.is_undefined() && !vm.is_callable(&cmp) {
        return Err(vm.type_error(
            "%TypedArray%.prototype.toSorted: comparator must be a function or undefined",
        ));
    }
    let (o, len) = validate(vm, &c.this, "%TypedArray%.prototype.toSorted")?;
    let a = create_same_type(vm, o, len)?;
    let sorted = sorted_values(vm, o, len, &cmp)?;
    for (j, v) in sorted.iter().enumerate() {
        set_el(vm, a, j as f64, v)?;
    }
    Ok(Value::Object(a))
}

/// §23.2.3.30 %TypedArray%.prototype.subarray
fn subarray(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, b, off) = this_ta(vm, &c.this, "subarray")?;
    let src_len = vm.typed_array_length(o).unwrap_or(0) as f64;
    let start = relative_index(vm, &c.arg(0), src_len, 0.0)?;
    let es = kind_of(vm, o).size() as f64;
    let begin = off as f64 + start * es;
    let tracking = matches!(ta_parts(vm, o), Some((_, _, _, None)));
    let args = if tracking && c.arg(1).is_undefined() {
        vec![Value::Object(b), Value::Number(begin)]
    } else {
        let fin = relative_index(vm, &c.arg(1), src_len, src_len)?;
        let new_len = (fin - start).max(0.0);
        vec![
            Value::Object(b),
            Value::Number(begin),
            Value::Number(new_len),
        ]
    };
    let kind = kind_of(vm, o);
    let default = vm
        .intrinsic(kind.name())
        .unwrap_or(vm.intrinsics().typed_array);
    let ctor = species_constructor(vm, o, default)?;
    let r = create_from_ctor(vm, &ctor, &args)?;
    if kind_of(vm, r).is_bigint() != kind.is_bigint() {
        return Err(vm.type_error(
            "TypedArray species constructor returned an array with a different content type",
        ));
    }
    Ok(Value::Object(r))
}

/// §23.2.3.32 %TypedArray%.prototype.toReversed
fn to_reversed(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, len) = validate(vm, &c.this, "%TypedArray%.prototype.toReversed")?;
    let a = create_same_type(vm, o, len)?;
    for k in 0..len {
        let v = get_el(vm, o, (len - k - 1) as f64);
        set_el(vm, a, k as f64, &v)?;
    }
    Ok(Value::Object(a))
}

/// §23.2.3.36 %TypedArray%.prototype.with
fn with(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, len) = validate(vm, &c.this, "%TypedArray%.prototype.with")?;
    let lenf = len as f64;
    let rel = vm.to_integer_or_infinity(&c.arg(0))?;
    let idx = if rel >= 0.0 { rel } else { lenf + rel };
    let kind = kind_of(vm, o);
    let v = vm.typed_array_coerce(kind, &c.arg(1))?;
    let valid = idx >= 0.0 && vm.typed_array_length(o).is_some_and(|l| idx < l as f64);
    if !valid {
        return Err(vm.range_error("%TypedArray%.prototype.with: index out of range"));
    }
    let a = create_same_type(vm, o, len)?;
    for k in 0..len {
        let e = if k as f64 == idx {
            v.clone()
        } else {
            get_el(vm, o, k as f64)
        };
        set_el(vm, a, k as f64, &e)?;
    }
    Ok(Value::Object(a))
}
