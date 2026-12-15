//! Iterator prototypes ([§27.1](https://tc39.es/ecma262/#sec-iteration)):
//! %IteratorPrototype%, %AsyncIteratorPrototype%, %ArrayIteratorPrototype%,
//! %StringIteratorPrototype% and %AsyncFromSyncIteratorPrototype%.

use oxide_js_vm::object::tags;
use oxide_js_vm::shape::attrs;
use oxide_js_vm::{CallCtx, JsObject, JsResult, ObjRef, ObjectKind, PropertyKey, Throw, Value, Vm};

use crate::util::to_string_tag;

/// Slots tag: array iterator [iterated, index, kind].
pub(crate) const ARRAY_ITER: u32 = oxide_js_vm::object::tags::ARRAY_ITERATOR;
/// Slots tag: string iterator [string, position].
pub(crate) const STRING_ITER: u32 = 101;

pub(crate) fn init(vm: &mut Vm) {
    let ip = vm.new_object();
    let it_key = PropertyKey::Symbol(vm.symbols.iterator.clone());
    let f = vm.new_native(it_key.clone(), 0, |_, c| Ok(c.this.clone()), false);
    vm.define_value(ip, it_key, Value::Object(f), attrs::WC);
    vm.intrinsics_mut().iterator_prototype = ip;

    let aip = vm.new_object();
    let ait_key = PropertyKey::Symbol(vm.symbols.async_iterator.clone());
    let f = vm.new_native(ait_key.clone(), 0, |_, c| Ok(c.this.clone()), false);
    vm.define_value(aip, ait_key, Value::Object(f), attrs::WC);
    vm.intrinsics_mut().async_iterator_prototype = aip;

    let aip_p = vm.new_object_with(Some(ip), ObjectKind::Ordinary);
    let next = vm.define_method(aip_p, "next", 0, array_iter_next);
    vm.intrinsics_mut().array_iterator_next = next;
    to_string_tag(vm, aip_p, "Array Iterator");
    vm.intrinsics_mut().array_iterator_prototype = aip_p;

    let sip = vm.new_object_with(Some(ip), ObjectKind::Ordinary);
    vm.define_method(sip, "next", 0, string_iter_next);
    to_string_tag(vm, sip, "String Iterator");
    vm.intrinsics_mut()
        .extra
        .insert("StringIteratorPrototype", sip);

    let fip = vm.new_object_with(Some(ip), ObjectKind::Ordinary);
    vm.intrinsics_mut().for_in_iterator_prototype = fip;

    let afs = vm.new_object_with(Some(aip), ObjectKind::Ordinary);
    vm.define_method(afs, "next", 1, afs_next);
    vm.define_method(afs, "return", 1, afs_return);
    vm.define_method(afs, "throw", 1, afs_throw);
    vm.intrinsics_mut().async_from_sync_iterator_prototype = afs;
}

/// CreateArrayIterator (kind: 0 keys, 1 values, 2 entries).
pub(crate) fn create_array_iterator(vm: &mut Vm, o: Value, kind: u8) -> Value {
    let p = vm.intrinsics().array_iterator_prototype;
    let slots = vm.slot_values([o, Value::Number(0.0), Value::Number(f64::from(kind))]);
    let it = vm.alloc(JsObject::new(Some(p), ObjectKind::Slots(ARRAY_ITER, slots)));
    Value::Object(it)
}

/// The first `N` internal slots of an iterator object with tag `tag`
/// (copied without allocating; missing ones are `undefined`).
fn slots<const N: usize>(vm: &Vm, o: ObjRef, tag: u32) -> Option<[Value; N]> {
    match &vm.obj_for_kind(o).kind {
        ObjectKind::Slots(t, v) if *t == tag => Some(std::array::from_fn(|i| {
            v.get(i).cloned().unwrap_or_default()
        })),
        _ => None,
    }
}

fn set_slot(vm: &mut Vm, o: ObjRef, i: usize, v: Value) {
    if let ObjectKind::Slots(_, s) = &mut vm.obj_mut(o).kind {
        s[i] = v;
    }
}

fn array_iter_next(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(o) = c.this.as_object() else {
        return Err(vm.type_error("next called on incompatible receiver"));
    };
    let Some(s) = slots::<3>(vm, o, ARRAY_ITER) else {
        return Err(vm.type_error("next called on incompatible receiver"));
    };
    let target = s[0].clone();
    let Value::Object(t) = target else {
        return Ok(vm.create_iter_result(Value::Undefined, true));
    };
    let index = match s[1] {
        Value::Number(n) => n as usize,
        _ => 0,
    };
    let kind = match s[2] {
        Value::Number(n) => n as u8,
        _ => 1,
    };
    let len = if matches!(vm.obj_for_kind(t).kind, ObjectKind::TypedArray(_)) {
        match vm.typed_array_length(t) {
            Some(l) => l,
            None => return Err(vm.type_error("TypedArray is detached or out of bounds")),
        }
    } else {
        vm.length_of_array_like(t)?
    };
    if index >= len {
        set_slot(vm, o, 0, Value::Undefined);
        return Ok(vm.create_iter_result(Value::Undefined, true));
    }
    set_slot(vm, o, 1, Value::Number((index + 1) as f64));
    let key = Value::Number(index as f64);
    let v = match kind {
        0 => key,
        _ => {
            let e = vm.get(t, &PropertyKey::from_u64(index as u64), &target)?;
            if kind == 1 {
                e
            } else {
                Value::Object(vm.new_array(vec![key, e]))
            }
        }
    };
    Ok(vm.create_iter_result(v, false))
}

/// CreateStringIterator.
pub(crate) fn create_string_iterator(vm: &mut Vm, s: Value) -> Value {
    let p = vm
        .intrinsic("StringIteratorPrototype")
        .unwrap_or(vm.intrinsics().iterator_prototype);
    let slots = vm.slot_values([s, Value::Number(0.0)]);
    Value::Object(vm.alloc(JsObject::new(
        Some(p),
        ObjectKind::Slots(STRING_ITER, slots),
    )))
}

fn string_iter_next(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(o) = c.this.as_object() else {
        return Err(vm.type_error("next called on incompatible receiver"));
    };
    let Some(s) = slots::<2>(vm, o, STRING_ITER) else {
        return Err(vm.type_error("next called on incompatible receiver"));
    };
    let Value::String(st) = &s[0] else {
        return Ok(vm.create_iter_result(Value::Undefined, true));
    };
    let pos = match s[1] {
        Value::Number(n) => n as usize,
        _ => 0,
    };
    let u = st.units();
    if pos >= u.len() {
        set_slot(vm, o, 0, Value::Undefined);
        return Ok(vm.create_iter_result(Value::Undefined, true));
    }
    let mut end = pos + 1;
    if (0xD800..0xDC00).contains(&u[pos])
        && pos + 1 < u.len()
        && (0xDC00..0xE000).contains(&u[pos + 1])
    {
        end += 1;
    }
    let piece = st.slice(pos, end);
    set_slot(vm, o, 1, Value::Number(end as f64));
    Ok(vm.create_iter_result(Value::String(piece), false))
}

// ------------------------------------------------- async-from-sync iterator

fn afs_record(vm: &Vm, this: &Value) -> Option<(Value, Value)> {
    let o = this.as_object()?;
    match &vm.obj_for_kind(o).kind {
        ObjectKind::Slots(t, v) if *t == tags::ASYNC_FROM_SYNC => {
            Some((v[0].clone(), v[1].clone()))
        }
        _ => None,
    }
}

type Cap = (Value, Value, Value);

fn reject(vm: &mut Vm, cap: &Cap, e: Value) -> JsResult<Value> {
    vm.call(&cap.2, Value::Undefined, &[e])?;
    Ok(cap.0.clone())
}

macro_rules! try_cap {
    ($vm:expr, $cap:expr, $e:expr) => {
        match $e {
            Ok(v) => v,
            Err(Throw::Value(err)) => return reject($vm, &$cap, err),
            Err(h) => return Err(h),
        }
    };
}

fn unwrap_fulfilled(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let done = matches!(vm.native_slots(c.callee).first(), Some(Value::Bool(true)));
    Ok(vm.create_iter_result(c.arg(0), done))
}

fn close_rejected(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let it = vm
        .native_slots(c.callee)
        .first()
        .cloned()
        .unwrap_or_default();
    let e = c.arg(0);
    vm.root(&e);
    vm.iterator_close_quiet(&it).map_err(Throw::Halt)?;
    Err(Throw::Value(e))
}

fn continuation(
    vm: &mut Vm,
    result: Value,
    cap: Cap,
    it: Value,
    close_on_rejection: bool,
) -> JsResult<Value> {
    let Value::Object(ro) = result else {
        let e = vm.make_error(
            oxide_js_vm::ErrorType::Type,
            "iterator result is not an object",
        );
        return reject(vm, &cap, e);
    };
    let done = try_cap!(
        vm,
        cap,
        vm.get(ro, &PropertyKey::from_static("done"), &result)
    );
    let done = vm.truthy(&done);
    let value = try_cap!(
        vm,
        cap,
        vm.get(ro, &PropertyKey::from_static("value"), &result)
    );
    let pc = Value::Object(vm.intrinsics().promise);
    let wrapper = match vm.promise_resolve(&pc, value) {
        Ok(w) => w,
        Err(Throw::Value(e)) => {
            if !done && close_on_rejection {
                vm.root(&e);
                vm.iterator_close_quiet(&it).map_err(Throw::Halt)?;
            }
            return reject(vm, &cap, e);
        }
        Err(h) => return Err(h),
    };
    let on_f = vm.new_native_closure(unwrap_fulfilled, vec![Value::Bool(done)], 1);
    let on_r = if done || !close_on_rejection {
        Value::Undefined
    } else {
        Value::Object(vm.new_native_closure(close_rejected, vec![it], 1))
    };
    if let Value::Object(w) = wrapper {
        vm.perform_promise_then(w, Value::Object(on_f), on_r, Some(cap.clone()));
    }
    Ok(cap.0)
}

fn afs_next(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let cap = vm.new_intrinsic_capability();
    let Some((it, next)) = afs_record(vm, &c.this) else {
        let e = vm.make_error(
            oxide_js_vm::ErrorType::Type,
            "not an async-from-sync iterator",
        );
        return reject(vm, &cap, e);
    };
    let args: Vec<Value> = c.args.first().cloned().into_iter().collect();
    let result = try_cap!(vm, cap, vm.call(&next, it.clone(), &args));
    continuation(vm, result, cap, it, true)
}

fn afs_return(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let cap = vm.new_intrinsic_capability();
    let Some((it, _)) = afs_record(vm, &c.this) else {
        let e = vm.make_error(
            oxide_js_vm::ErrorType::Type,
            "not an async-from-sync iterator",
        );
        return reject(vm, &cap, e);
    };
    let m = try_cap!(
        vm,
        cap,
        vm.get_method(&it, &PropertyKey::from_static("return"))
    );
    if m.is_undefined() {
        let r = vm.create_iter_result(c.arg(0), true);
        vm.call(&cap.1, Value::Undefined, &[r])?;
        return Ok(cap.0);
    }
    let args: Vec<Value> = c.args.first().cloned().into_iter().collect();
    let result = try_cap!(vm, cap, vm.call(&m, it.clone(), &args));
    if !result.is_object() {
        let e = vm.make_error(
            oxide_js_vm::ErrorType::Type,
            "iterator return() result is not an object",
        );
        return reject(vm, &cap, e);
    }
    continuation(vm, result, cap, it, false)
}

fn afs_throw(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let cap = vm.new_intrinsic_capability();
    let Some((it, _)) = afs_record(vm, &c.this) else {
        let e = vm.make_error(
            oxide_js_vm::ErrorType::Type,
            "not an async-from-sync iterator",
        );
        return reject(vm, &cap, e);
    };
    let m = try_cap!(
        vm,
        cap,
        vm.get_method(&it, &PropertyKey::from_static("throw"))
    );
    if m.is_undefined() {
        try_cap!(vm, cap, vm.iterator_close(&it));
        let e = vm.make_error(
            oxide_js_vm::ErrorType::Type,
            "The iterator does not provide a 'throw' method",
        );
        return reject(vm, &cap, e);
    }
    let args: Vec<Value> = c.args.first().cloned().into_iter().collect();
    let result = try_cap!(vm, cap, vm.call(&m, it.clone(), &args));
    if !result.is_object() {
        let e = vm.make_error(
            oxide_js_vm::ErrorType::Type,
            "iterator throw() result is not an object",
        );
        return reject(vm, &cap, e);
    }
    continuation(vm, result, cap, it, true)
}
