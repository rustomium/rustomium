//! The Atomics object ([§25.4](https://tc39.es/ecma262/#sec-atomics-object)).
//!
//! oxide-js runs a single agent, so every operation is trivially atomic;
//! `wait` never blocks indefinitely (no other agent could notify it).

use std::rc::Rc;

use oxide_js_vm::bigint::BigInt;
use oxide_js_vm::object::TypedKind;
use oxide_js_vm::typed::{raw_to_value, value_to_raw};
use oxide_js_vm::{CallCtx, JsObject, JsResult, ObjRef, ObjectKind, Value, Vm};

use crate::buffer::{buf_info, bytes, bytes_mut};
use crate::util::{define_global, to_string_tag};

type R = JsResult<Value>;

pub(crate) fn init(vm: &mut Vm) {
    let a = vm.new_object();
    define_global(vm, "Atomics", Value::Object(a));
    to_string_tag(vm, a, "Atomics");
    vm.define_method(a, "add", 3, |vm, c| rmw(vm, c, |o, v| o.wrapping_add(v)));
    vm.define_method(a, "and", 3, |vm, c| rmw(vm, c, |o, v| o & v));
    vm.define_method(a, "compareExchange", 4, compare_exchange);
    vm.define_method(a, "exchange", 3, |vm, c| rmw(vm, c, |_, v| v));
    vm.define_method(a, "isLockFree", 1, |vm, c| {
        let n = vm.to_integer_or_infinity(&c.arg(0))?;
        Ok(Value::Bool(n == 1.0 || n == 2.0 || n == 4.0 || n == 8.0))
    });
    vm.define_method(a, "load", 2, load);
    vm.define_method(a, "or", 3, |vm, c| rmw(vm, c, |o, v| o | v));
    vm.define_method(a, "store", 3, store);
    vm.define_method(a, "sub", 3, |vm, c| rmw(vm, c, |o, v| o.wrapping_sub(v)));
    vm.define_method(a, "wait", 4, |vm, c| wait(vm, c, false));
    vm.define_method(a, "waitAsync", 4, |vm, c| wait(vm, c, true));
    vm.define_method(a, "notify", 3, notify);
    vm.define_method(a, "xor", 3, |vm, c| rmw(vm, c, |o, v| o ^ v));
    vm.define_method(a, "pause", 0, |vm, c| {
        let n = c.arg(0);
        match n {
            Value::Undefined => {}
            Value::Number(x) if x.is_finite() && x.fract() == 0.0 => {}
            _ => return Err(vm.type_error("Atomics.pause: argument must be an integral Number")),
        }
        Ok(Value::Undefined)
    });
}

/// ValidateIntegerTypedArray ([§25.4.3.1](https://tc39.es/ecma262/#sec-validateintegertypedarray)):
/// (typed array, kind, buffer, byte offset, length).
fn validate_integer_ta(
    vm: &mut Vm,
    v: &Value,
    waitable: bool,
) -> JsResult<(ObjRef, TypedKind, ObjRef, usize, usize)> {
    validate_integer_ta_mode(vm, v, waitable, false)
}

fn validate_integer_ta_mode(
    vm: &mut Vm,
    v: &Value,
    waitable: bool,
    write: bool,
) -> JsResult<(ObjRef, TypedKind, ObjRef, usize, usize)> {
    let parts = match v {
        Value::Object(o) => match &vm.obj(*o).kind {
            ObjectKind::TypedArray(t) => Some((*o, t.kind, t.buffer, t.offset)),
            _ => None,
        },
        _ => None,
    };
    let Some((o, kind, b, off)) = parts else {
        return Err(vm.type_error("Atomics operation requires an integer typed array"));
    };
    if write && crate::buffer::is_immutable(vm, b) {
        return Err(vm.type_error("Atomics write on an immutable buffer"));
    }
    let Some(len) = vm.typed_array_length(o) else {
        return Err(vm.type_error("typed array is detached or out of bounds"));
    };
    let ok = if waitable {
        matches!(kind, TypedKind::Int32 | TypedKind::BigInt64)
    } else {
        !matches!(
            kind,
            TypedKind::Uint8Clamped | TypedKind::Float16 | TypedKind::Float32 | TypedKind::Float64
        )
    };
    if !ok {
        return Err(vm.type_error("Atomics operation on an invalid typed array type"));
    }
    Ok((o, kind, b, off, len))
}

/// ValidateAtomicAccess: the byte index in the buffer.
fn validate_access(
    vm: &mut Vm,
    kind: TypedKind,
    off: usize,
    len: usize,
    index: &Value,
) -> JsResult<usize> {
    let i = vm.to_index(index)?;
    if i >= len {
        return Err(vm.range_error("Atomics access index out of range"));
    }
    Ok(i * kind.size() + off)
}

/// RevalidateAtomicAccess.
fn revalidate(vm: &mut Vm, o: ObjRef, b: ObjRef, byte_index: usize) -> JsResult<()> {
    if vm.typed_array_length(o).is_none() {
        return Err(vm.type_error("typed array is detached or out of bounds"));
    }
    let blen = buf_info(vm, b).map_or(0, |i| i.2);
    if byte_index >= blen {
        return Err(vm.range_error("Atomics access index out of range"));
    }
    Ok(())
}

/// Converts the operand: ToBigInt for BigInt arrays, else
/// 𝔽(ToIntegerOrInfinity(v)).
fn operand(vm: &mut Vm, kind: TypedKind, v: &Value) -> R {
    if kind.is_bigint() {
        Ok(Value::BigInt(vm.to_bigint(v)?))
    } else {
        let n = vm.to_integer_or_infinity(v)?;
        Ok(Value::Number(if n == 0.0 { 0.0 } else { n }))
    }
}

fn to_bits(kind: TypedKind, v: &Value) -> u64 {
    let raw = value_to_raw(kind, v);
    let mut b = [0u8; 8];
    b[..raw.len()].copy_from_slice(&raw);
    u64::from_le_bytes(b)
}

fn read_raw(vm: &Vm, b: ObjRef, at: usize, kind: TypedKind) -> Option<u64> {
    let d = bytes(vm, b)?;
    let s = d.get(at..at + kind.size())?;
    let mut r = [0u8; 8];
    r[..s.len()].copy_from_slice(s);
    Some(u64::from_le_bytes(r))
}

fn write_raw(vm: &mut Vm, b: ObjRef, at: usize, kind: TypedKind, bits: u64) {
    let size = kind.size();
    if let Some(d) = bytes_mut(vm, b)
        && let Some(dst) = d.get_mut(at..at + size)
    {
        dst.copy_from_slice(&bits.to_le_bytes()[..size]);
    }
}

fn bits_to_value(kind: TypedKind, bits: u64) -> Value {
    raw_to_value(kind, &bits.to_le_bytes()[..kind.size()])
}

/// AtomicReadModifyWrite ([§25.4.3.17](https://tc39.es/ecma262/#sec-atomicreadmodifywrite)).
fn rmw(vm: &mut Vm, c: &CallCtx<'_>, op: fn(u64, u64) -> u64) -> R {
    let (o, kind, b, off, len) = validate_integer_ta_mode(vm, &c.arg(0), false, true)?;
    let at = validate_access(vm, kind, off, len, &c.arg(1))?;
    let v = operand(vm, kind, &c.arg(2))?;
    revalidate(vm, o, b, at)?;
    let old = read_raw(vm, b, at, kind).unwrap_or(0);
    write_raw(vm, b, at, kind, op(old, to_bits(kind, &v)));
    Ok(bits_to_value(kind, old))
}

/// Atomics.compareExchange ([§25.4.5](https://tc39.es/ecma262/#sec-atomics.compareexchange)).
fn compare_exchange(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, kind, b, off, len) = validate_integer_ta_mode(vm, &c.arg(0), false, true)?;
    let at = validate_access(vm, kind, off, len, &c.arg(1))?;
    let expected = operand(vm, kind, &c.arg(2))?;
    let replacement = operand(vm, kind, &c.arg(3))?;
    revalidate(vm, o, b, at)?;
    let old = read_raw(vm, b, at, kind).unwrap_or(0);
    if old == to_bits(kind, &expected) {
        write_raw(vm, b, at, kind, to_bits(kind, &replacement));
    }
    Ok(bits_to_value(kind, old))
}

/// Atomics.load ([§25.4.9](https://tc39.es/ecma262/#sec-atomics.load)).
fn load(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, kind, b, off, len) = validate_integer_ta(vm, &c.arg(0), false)?;
    let at = validate_access(vm, kind, off, len, &c.arg(1))?;
    revalidate(vm, o, b, at)?;
    Ok(bits_to_value(kind, read_raw(vm, b, at, kind).unwrap_or(0)))
}

/// Atomics.store ([§25.4.12](https://tc39.es/ecma262/#sec-atomics.store)).
fn store(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, kind, b, off, len) = validate_integer_ta_mode(vm, &c.arg(0), false, true)?;
    let at = validate_access(vm, kind, off, len, &c.arg(1))?;
    let v = operand(vm, kind, &c.arg(2))?;
    revalidate(vm, o, b, at)?;
    write_raw(vm, b, at, kind, to_bits(kind, &v));
    Ok(v)
}

/// DoWait ([§25.4.3.14](https://tc39.es/ecma262/#sec-dowait)) for a single agent.
fn wait(vm: &mut Vm, c: &CallCtx<'_>, is_async: bool) -> R {
    let (_, kind, b, off, len) = validate_integer_ta(vm, &c.arg(0), true)?;
    if !buf_info(vm, b).is_some_and(|i| i.0) {
        return Err(vm.type_error("Atomics.wait requires a shared typed array"));
    }
    let at = validate_access(vm, kind, off, len, &c.arg(1))?;
    let v = if kind == TypedKind::BigInt64 {
        let bi = vm.to_bigint(&c.arg(2))?;
        Value::BigInt(Rc::new(BigInt::from_i64(bi.to_i64_wrapping())))
    } else {
        Value::Number(f64::from(vm.to_int32(&c.arg(2))?))
    };
    let q = vm.to_number(&c.arg(3))?;
    let t = if q.is_nan() {
        f64::INFINITY
    } else {
        q.max(0.0)
    };
    let cur = read_raw(vm, b, at, kind).unwrap_or(0);
    let equal = cur == to_bits(kind, &v);
    let result = if equal { "timed-out" } else { "not-equal" };
    if !is_async {
        if equal && t.is_finite() && t > 0.0 {
            // Nobody can notify us: sleep for the timeout (bounded).
            std::thread::sleep(std::time::Duration::from_millis(t.min(1000.0) as u64));
        }
        return Ok(Value::str(result));
    }
    let r = vm.new_object();
    if !equal || t == 0.0 {
        vm.set_prop(r, "async", Value::Bool(false), true)?;
        vm.set_prop(r, "value", Value::str(result), true)?;
    } else {
        // Register an async waiter; Atomics.notify resolves it with "ok".
        // (There is no timer facility, so finite timeouts never fire.)
        let (p, res, _) = vm.new_intrinsic_capability();
        let w = vm.alloc(JsObject::new(
            None,
            ObjectKind::Slots(
                WAITER,
                vec![Value::Object(b), Value::Number(at as f64), res],
            ),
        ));
        let list = waiter_list(vm);
        let n = crate::array::len_of(vm, list)?;
        vm.create_data_property_or_throw(list, crate::array::key(n), Value::Object(w))?;
        vm.set_prop(r, "async", Value::Bool(true), true)?;
        vm.set_prop(r, "value", p, true)?;
    }
    Ok(Value::Object(r))
}

/// Slots tag of an async waiter record: [buffer, byte index, resolve].
const WAITER: u32 = 140;
const WAITERS_KEY: &str = "oxide-js.atomics.waiters";

/// The agent's list of async waiters (an array kept in `host_data`).
fn waiter_list(vm: &mut Vm) -> ObjRef {
    if let Some(Value::Object(l)) = vm.host_data.get(WAITERS_KEY) {
        return *l;
    }
    let l = vm.new_array(Vec::new());
    vm.obj_mut(l).proto = None;
    vm.host_data.insert(WAITERS_KEY, Value::Object(l));
    l
}

/// Atomics.notify ([§25.4.11](https://tc39.es/ecma262/#sec-atomics.notify)).
fn notify(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (_, kind, b, off, len) = validate_integer_ta(vm, &c.arg(0), true)?;
    let at = validate_access(vm, kind, off, len, &c.arg(1))?;
    let count = if c.arg(2).is_undefined() {
        f64::INFINITY
    } else {
        vm.to_integer_or_infinity(&c.arg(2))?.max(0.0)
    };
    if !buf_info(vm, b).is_some_and(|i| i.0) {
        return Ok(Value::Number(0.0));
    }
    let list = waiter_list(vm);
    let n = crate::array::len_of(vm, list)?;
    let mut entries = Vec::new();
    let mut i = 0.0;
    while i < n {
        entries.push(crate::array::get_i(vm, list, i)?);
        i += 1.0;
    }
    let mut keep = Vec::new();
    let mut woken = Vec::new();
    for e in entries {
        let matches = match &e {
            Value::Object(w) => match &vm.obj(*w).kind {
                ObjectKind::Slots(WAITER, s) => {
                    matches!(s.first(), Some(Value::Object(wb)) if *wb == b)
                        && matches!(s.get(1), Some(Value::Number(n)) if *n == at as f64)
                }
                _ => false,
            },
            _ => false,
        };
        if matches && (woken.len() as f64) < count {
            woken.push(e);
        } else {
            keep.push(e);
        }
    }
    let n = woken.len();
    let new_list = vm.new_array(keep);
    vm.obj_mut(new_list).proto = None;
    vm.host_data.insert(WAITERS_KEY, Value::Object(new_list));
    for w in woken {
        let res = match &w {
            Value::Object(o) => match &vm.obj(*o).kind {
                ObjectKind::Slots(WAITER, s) => s.get(2).cloned().unwrap_or_default(),
                _ => Value::Undefined,
            },
            _ => Value::Undefined,
        };
        vm.root(&res);
        vm.call(&res, Value::Undefined, &[Value::str("ok")])?;
    }
    Ok(Value::Number(n as f64))
}
