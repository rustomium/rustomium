//! Promise objects ([§27.2](https://tc39.es/ecma262/#sec-promise-objects)).

use oxide_js_vm::shape::attrs;
use oxide_js_vm::{CallCtx, JsResult, ObjRef, ObjectKind, PropertyKey, Throw, Value, Vm};

use crate::util::{invoke, make_ctor, species_constructor, species_getter, to_string_tag};

const REC: u32 = 110;
const FLAG: u32 = 111;

type Cap = (Value, Value, Value);

pub(crate) fn init(vm: &mut Vm) {
    let proto = vm.new_object();
    let ctor = make_ctor(vm, "Promise", 1, promise_ctor, proto);
    {
        let i = vm.intrinsics_mut();
        i.promise = ctor;
        i.promise_prototype = proto;
    }
    species_getter(vm, ctor);
    to_string_tag(vm, proto, "Promise");
    vm.define_method(proto, "then", 2, then);
    vm.define_method(proto, "catch", 1, |vm, c| {
        invoke(vm, &c.this, "then", &[Value::Undefined, c.arg(0)])
    });
    vm.define_method(proto, "finally", 1, finally);
    vm.define_method(ctor, "resolve", 1, |vm, c| {
        if !c.this.is_object() {
            return Err(vm.type_error("Promise.resolve called on non-object"));
        }
        vm.promise_resolve(&c.this, c.arg(0))
    });
    vm.define_method(ctor, "reject", 1, |vm, c| {
        let (p, _, rej) = vm.new_promise_capability(&c.this)?;
        vm.call(&rej, Value::Undefined, &[c.arg(0)])?;
        Ok(p)
    });
    vm.define_method(ctor, "withResolvers", 0, |vm, c| {
        let (p, res, rej) = vm.new_promise_capability(&c.this)?;
        let o = vm.new_object();
        vm.define_value(o, "promise", p, attrs::WEC);
        vm.define_value(o, "resolve", res, attrs::WEC);
        vm.define_value(o, "reject", rej, attrs::WEC);
        Ok(Value::Object(o))
    });
    vm.define_method(ctor, "try", 1, |vm, c| {
        if !c.this.is_object() {
            return Err(vm.type_error("Promise.try called on non-object"));
        }
        let rest = c.args.get(1..).unwrap_or_default().to_vec();
        match vm.call(&c.arg(0), Value::Undefined, &rest) {
            // A promise of this constructor is returned as is
            // (PromiseResolve).
            Ok(v) => vm.promise_resolve(&c.this, v),
            Err(Throw::Value(e)) => {
                let cap = vm.new_promise_capability(&c.this)?;
                vm.call(&cap.2, Value::Undefined, &[e])?;
                Ok(cap.0)
            }
            Err(h) => Err(h),
        }
    });
    vm.define_method(ctor, "all", 1, |vm, c| combinator(vm, c, Kind::All));
    vm.define_method(ctor, "allSettled", 1, |vm, c| {
        combinator(vm, c, Kind::AllSettled)
    });
    vm.define_method(ctor, "allKeyed", 1, |vm, c| {
        keyed_combinator(vm, c, Kind::AllKeyed)
    });
    vm.define_method(ctor, "allSettledKeyed", 1, |vm, c| {
        keyed_combinator(vm, c, Kind::AllSettledKeyed)
    });
    vm.define_method(ctor, "any", 1, |vm, c| combinator(vm, c, Kind::Any));
    vm.define_method(ctor, "race", 1, |vm, c| combinator(vm, c, Kind::Race));
}

fn promise_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("Promise constructor cannot be invoked without 'new'"));
    };
    let exec = c.arg(0);
    if !vm.is_callable(&exec) {
        return Err(vm.type_error("Promise resolver is not a function"));
    }
    let proto = vm.get_prototype_from_constructor(nt, |i| i.promise_prototype)?;
    let p = vm.new_promise_object(proto);
    let (res, rej) = vm.create_resolving_functions(p);
    match vm.call(&exec, Value::Undefined, &[res, rej.clone()]) {
        Ok(_) => {}
        Err(Throw::Value(e)) => {
            vm.call(&rej, Value::Undefined, &[e])?;
        }
        Err(h) => return Err(h),
    }
    Ok(Value::Object(p))
}

fn then(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(p) = c.this.as_object().filter(|_| vm.is_promise(&c.this)) else {
        return Err(vm.type_error("Promise.prototype.then called on incompatible receiver"));
    };
    let default = vm.intrinsics().promise;
    let ctor = species_constructor(vm, p, default)?;
    let cap = vm.new_promise_capability(&ctor)?;
    let promise = cap.0.clone();
    vm.perform_promise_then(p, c.arg(0), c.arg(1), Some(cap));
    Ok(promise)
}

fn finally(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Value::Object(p) = c.this else {
        return Err(vm.type_error("Promise.prototype.finally called on non-object"));
    };
    let default = vm.intrinsics().promise;
    let ctor = species_constructor(vm, p, default)?;
    let on_finally = c.arg(0);
    let (tf, cf) = if !vm.is_callable(&on_finally) {
        (on_finally.clone(), on_finally)
    } else {
        let tf = vm.new_native_closure(then_finally, vec![on_finally.clone(), ctor.clone()], 1);
        let cf = vm.new_native_closure(catch_finally, vec![on_finally, ctor], 1);
        (Value::Object(tf), Value::Object(cf))
    };
    invoke(vm, &c.this, "then", &[tf, cf])
}

fn then_finally(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = vm.native_slots(c.callee).to_vec();
    let result = vm.call(&s[0], Value::Undefined, &[])?;
    let p = vm.promise_resolve(&s[1], result)?;
    let thunk = vm.new_native_closure(
        |vm, c| Ok(vm.native_slots(c.callee)[0].clone()),
        vec![c.arg(0)],
        0,
    );
    invoke(vm, &p, "then", &[Value::Object(thunk)])
}

fn catch_finally(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = vm.native_slots(c.callee).to_vec();
    let result = vm.call(&s[0], Value::Undefined, &[])?;
    let p = vm.promise_resolve(&s[1], result)?;
    let thrower = vm.new_native_closure(
        |vm, c| Err(Throw::Value(vm.native_slots(c.callee)[0].clone())),
        vec![c.arg(0)],
        0,
    );
    invoke(vm, &p, "then", &[Value::Object(thrower)])
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    All,
    AllSettled,
    Any,
    Race,
    /// `Promise.allKeyed` (await dictionary proposal).
    AllKeyed,
    /// `Promise.allSettledKeyed`.
    AllSettledKeyed,
}

impl Kind {
    fn number(self) -> f64 {
        match self {
            Kind::All => 0.0,
            Kind::AllSettled => 1.0,
            Kind::Any => 2.0,
            Kind::Race => 5.0,
            Kind::AllKeyed => 3.0,
            Kind::AllSettledKeyed => 4.0,
        }
    }

    fn settled(self) -> bool {
        matches!(self, Kind::AllSettled | Kind::AllSettledKeyed)
    }
}

fn rec_slots(vm: &Vm, rec: ObjRef) -> Vec<Value> {
    match &vm.obj_for_kind(rec).kind {
        ObjectKind::Slots(_, v) => v.to_vec(),
        _ => Vec::new(),
    }
}

fn rec_set(vm: &mut Vm, rec: ObjRef, i: usize, v: Value) {
    if let ObjectKind::Slots(_, s) = &mut vm.obj_mut(rec).kind {
        s[i] = v;
    }
}

/// Decrements remainingElements; returns true when it reaches zero.
fn rec_dec(vm: &mut Vm, rec: ObjRef) -> bool {
    let n = match rec_slots(vm, rec)[1] {
        Value::Number(n) => n - 1.0,
        _ => 0.0,
    };
    rec_set(vm, rec, 1, Value::Number(n));
    n == 0.0
}

fn finish(vm: &mut Vm, rec: ObjRef, kind: Kind) -> JsResult<()> {
    let s = rec_slots(vm, rec);
    let values = vm.array_values_of(&s[0]);
    if matches!(kind, Kind::AllKeyed | Kind::AllSettledKeyed) {
        // CreateKeyedPromiseCombinatorResultObject.
        let keys = vm.array_values_of(&s[4]);
        let o = vm.new_object_with(None, ObjectKind::Ordinary);
        for (k, v) in keys.iter().zip(values) {
            let k = vm.to_property_key(k)?;
            vm.create_data_property_or_throw(o, k, v)?;
        }
        vm.call(&s[2], Value::Undefined, &[Value::Object(o)])?;
        return Ok(());
    }
    let arr = vm.new_array(values);
    if kind == Kind::Any {
        let e = vm.make_error(oxide_js_vm::ErrorType::Error, "All promises were rejected");
        if let Value::Object(eo) = e {
            let ap = vm.intrinsics().aggregate_error_prototype;
            vm.set_proto_raw(eo, Some(ap));
            vm.define_value(eo, "errors", Value::Object(arr), attrs::WC);
        }
        vm.call(&s[3], Value::Undefined, &[e])?;
    } else {
        vm.call(&s[2], Value::Undefined, &[Value::Object(arr)])?;
    }
    Ok(())
}

/// Element functions: slots = [record, index, flag object, kind number, fulfilled?]
fn element_fn(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = vm.native_slots(c.callee).to_vec();
    let (
        Value::Object(rec),
        Value::Number(idx),
        Value::Object(flag),
        Value::Number(kind),
        Value::Bool(ful),
    ) = (&s[0], &s[1], &s[2], &s[3], &s[4])
    else {
        return Ok(Value::Undefined);
    };
    if matches!(rec_slots(vm, *flag).first(), Some(Value::Bool(true))) {
        return Ok(Value::Undefined);
    }
    rec_set(vm, *flag, 0, Value::Bool(true));
    let kind = match *kind as u8 {
        0 => Kind::All,
        1 => Kind::AllSettled,
        3 => Kind::AllKeyed,
        4 => Kind::AllSettledKeyed,
        _ => Kind::Any,
    };
    let v = match kind {
        _ if kind.settled() => {
            let o = vm.new_object();
            if *ful {
                vm.define_value(o, "status", Value::str("fulfilled"), attrs::WEC);
                vm.define_value(o, "value", c.arg(0), attrs::WEC);
            } else {
                vm.define_value(o, "status", Value::str("rejected"), attrs::WEC);
                vm.define_value(o, "reason", c.arg(0), attrs::WEC);
            }
            Value::Object(o)
        }
        _ => c.arg(0),
    };
    let values = rec_slots(vm, *rec)[0].clone();
    if let Value::Object(va) = values {
        vm.define_value(va, PropertyKey::Index(*idx as u32), v, attrs::WEC);
    }
    if rec_dec(vm, *rec) {
        finish(vm, *rec, kind)?;
    }
    Ok(Value::Undefined)
}

fn combinator(vm: &mut Vm, c: &CallCtx<'_>, kind: Kind) -> JsResult<Value> {
    let ctor = c.this.clone();
    let cap: Cap = vm.new_promise_capability(&ctor)?;
    let reject = |vm: &mut Vm, cap: &Cap, e: Value| -> JsResult<Value> {
        vm.call(&cap.2, Value::Undefined, &[e])?;
        Ok(cap.0.clone())
    };
    let resolve_fn = match vm.get_v(&ctor, &PropertyKey::from_static("resolve")) {
        Ok(r) if vm.is_callable(&r) => r,
        Ok(_) => {
            let e = vm.make_error(
                oxide_js_vm::ErrorType::Type,
                "Promise resolve is not a function",
            );
            return reject(vm, &cap, e);
        }
        Err(Throw::Value(e)) => return reject(vm, &cap, e),
        Err(h) => return Err(h),
    };
    let (it, next) = match vm.get_iterator(&c.arg(0)) {
        Ok(r) => r,
        Err(Throw::Value(e)) => return reject(vm, &cap, e),
        Err(h) => return Err(h),
    };
    vm.root(&it);
    let values = vm.new_array(Vec::new());
    let op = vm.intrinsics().object_prototype;
    let slots = vm.slot_values([
        Value::Object(values),
        Value::Number(1.0),
        cap.1.clone(),
        cap.2.clone(),
    ]);
    let rec = vm.new_object_with(Some(op), ObjectKind::Slots(REC, slots));
    let mut index = 0u32;
    let mut done = false;
    let r = (|| -> JsResult<()> {
        loop {
            let step = vm.iterator_step_value(&it, &next);
            let v = match step {
                Ok(Some(v)) => v,
                Ok(None) => {
                    done = true;
                    if kind != Kind::Race && rec_dec(vm, rec) {
                        finish(vm, rec, kind)?;
                    }
                    return Ok(());
                }
                Err(e) => {
                    done = true;
                    return Err(e);
                }
            };
            let p = vm.call(&resolve_fn, ctor.clone(), &[v])?;
            vm.root(&p);
            if kind == Kind::Race {
                invoke(vm, &p, "then", &[cap.1.clone(), cap.2.clone()])?;
                continue;
            }
            vm.create_data_property_or_throw(values, PropertyKey::Index(index), Value::Undefined)?;
            let slots = vm.slot_values([Value::Bool(false)]);
            let flag = vm.new_object_with(Some(op), ObjectKind::Slots(FLAG, slots));
            let kn = Value::Number(kind.number());
            let mk = |vm: &mut Vm, ful: bool| {
                let f = vm.new_native_closure(
                    element_fn,
                    vec![
                        Value::Object(rec),
                        Value::Number(f64::from(index)),
                        Value::Object(flag),
                        kn.clone(),
                        Value::Bool(ful),
                    ],
                    1,
                );
                Value::Object(f)
            };
            let (on_f, on_r) = match kind {
                Kind::All => (mk(vm, true), cap.2.clone()),
                Kind::AllSettled => (mk(vm, true), mk(vm, false)),
                _ => (cap.1.clone(), mk(vm, false)),
            };
            let n = match rec_slots(vm, rec)[1] {
                Value::Number(n) => n,
                _ => 0.0,
            };
            rec_set(vm, rec, 1, Value::Number(n + 1.0));
            invoke(vm, &p, "then", &[on_f, on_r])?;
            index += 1;
        }
    })();
    match r {
        Ok(()) => Ok(cap.0),
        Err(Throw::Value(e)) => {
            if !done {
                vm.root(&e);
                vm.iterator_close_quiet(&it).map_err(Throw::Halt)?;
            }
            reject(vm, &cap, e)
        }
        Err(h) => Err(h),
    }
}

/// `Promise.allKeyed` / `Promise.allSettledKeyed` ( promises ):
/// PerformPromiseAllKeyed over the own enumerable properties.
fn keyed_combinator(vm: &mut Vm, c: &CallCtx<'_>, kind: Kind) -> JsResult<Value> {
    let ctor = c.this.clone();
    let cap: Cap = vm.new_promise_capability(&ctor)?;
    let reject = |vm: &mut Vm, cap: &Cap, e: Value| -> JsResult<Value> {
        vm.call(&cap.2, Value::Undefined, &[e])?;
        Ok(cap.0.clone())
    };
    let resolve_fn = match vm.get_v(&ctor, &PropertyKey::from_static("resolve")) {
        Ok(r) if vm.is_callable(&r) => r,
        Ok(_) => {
            let e = vm.make_error(
                oxide_js_vm::ErrorType::Type,
                "Promise resolve is not a function",
            );
            return reject(vm, &cap, e);
        }
        Err(Throw::Value(e)) => return reject(vm, &cap, e),
        Err(h) => return Err(h),
    };
    let Value::Object(promises) = c.arg(0) else {
        let e = vm.make_error(
            oxide_js_vm::ErrorType::Type,
            "Promise keyed combinator argument is not an object",
        );
        return reject(vm, &cap, e);
    };
    let values = vm.new_array(Vec::new());
    let keys = vm.new_array(Vec::new());
    let op = vm.intrinsics().object_prototype;
    let slots = vm.slot_values_from(vec![
        Value::Object(values),
        Value::Number(1.0),
        cap.1.clone(),
        cap.2.clone(),
        Value::Object(keys),
    ]);
    let rec = vm.new_object_with(Some(op), ObjectKind::Slots(REC, slots));
    let r = (|| -> JsResult<()> {
        let all_keys = vm.own_property_keys(promises)?;
        let mut index = 0u32;
        for key in all_keys {
            let Some(desc) = vm.get_own_property(promises, &key)? else {
                continue;
            };
            if desc.enumerable != Some(true) {
                continue;
            }
            let value = vm.get(promises, &key, &Value::Object(promises))?;
            let kv = key.to_value();
            vm.create_data_property_or_throw(keys, PropertyKey::Index(index), kv)?;
            vm.create_data_property_or_throw(values, PropertyKey::Index(index), Value::Undefined)?;
            let p = vm.call(&resolve_fn, ctor.clone(), &[value])?;
            vm.root(&p);
            let slots = vm.slot_values([Value::Bool(false)]);
            let flag = vm.new_object_with(Some(op), ObjectKind::Slots(FLAG, slots));
            let mk = |vm: &mut Vm, ful: bool| {
                let f = vm.new_native_closure(
                    element_fn,
                    vec![
                        Value::Object(rec),
                        Value::Number(f64::from(index)),
                        Value::Object(flag),
                        Value::Number(kind.number()),
                        Value::Bool(ful),
                    ],
                    1,
                );
                Value::Object(f)
            };
            let (on_f, on_r) = if kind.settled() {
                (mk(vm, true), mk(vm, false))
            } else {
                (mk(vm, true), cap.2.clone())
            };
            let n = match rec_slots(vm, rec)[1] {
                Value::Number(n) => n,
                _ => 0.0,
            };
            rec_set(vm, rec, 1, Value::Number(n + 1.0));
            invoke(vm, &p, "then", &[on_f, on_r])?;
            index += 1;
        }
        if rec_dec(vm, rec) {
            finish(vm, rec, kind)?;
        }
        Ok(())
    })();
    match r {
        Ok(()) => Ok(cap.0),
        Err(Throw::Value(e)) => reject(vm, &cap, e),
        Err(h) => Err(h),
    }
}

/// Helper trait: read the elements of an internal array.
trait ArrayValues {
    fn array_values_of(&self, v: &Value) -> Vec<Value>;
}

impl ArrayValues for Vm {
    fn array_values_of(&self, v: &Value) -> Vec<Value> {
        let Value::Object(o) = v else {
            return Vec::new();
        };
        let len = match self.obj_for_kind(*o).kind {
            ObjectKind::Array { length, .. } => length,
            _ => 0,
        };
        (0..len)
            .map(|i| {
                self.obj(*o)
                    .props
                    .get_data(&self.shapes, &PropertyKey::Index(i))
                    .unwrap_or_default()
            })
            .collect()
    }
}
