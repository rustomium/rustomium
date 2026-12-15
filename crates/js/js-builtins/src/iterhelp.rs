//! The `Iterator` constructor and iterator helpers
//! ([§27.1.3](https://tc39.es/ecma262/#sec-iterator-objects)):
//! `Iterator`, `Iterator.from`, `Iterator.concat`, the
//! `Iterator.prototype` methods, %WrapForValidIteratorPrototype% and
//! %IteratorHelperPrototype%.
//!
//! Iterator helper objects are native state machines over
//! `ObjectKind::Slots(HELPER, …)` (see the `S_*` slot indices); they emulate
//! the generator states of the spec's abstract closures (suspended-start,
//! suspended-yield, executing, completed).
//!
//! Slots tags used here: [`HELPER`] = 122, [`WRAP`] = 123
//! (`[iterator, next method]`).

use oxide_js_vm::{CallCtx, JsObject, JsResult, ObjRef, ObjectKind, PropertyKey, Throw, Value, Vm};

use crate::collections::close_with;
use crate::util::make_ctor;

/// Slots tag: iterator helper object.
pub(crate) const HELPER: u32 = 122;
/// Slots tag: %WrapForValidIteratorPrototype% object `[iterator, next]`.
pub(crate) const WRAP: u32 = 123;

// Helper slot indices.
const S_STATE: usize = 0;
const S_KIND: usize = 1;
const S_ITER: usize = 2;
const S_NEXT: usize = 3;
const S_FN: usize = 4;
const S_COUNTER: usize = 5;
/// take/drop: remaining; flatMap/concat: inner iterator.
const S_A: usize = 6;
/// flatMap/concat: inner next method.
const S_B: usize = 7;
/// concat: index of the next iterable to open.
const S_C: usize = 8;
/// concat: `[open method, iterable]` pairs start here.
const S_PAIRS: usize = 9;

// Generator states.
const ST_START: u8 = 0;
const ST_YIELD: u8 = 1;
const ST_RUNNING: u8 = 2;
const ST_DONE: u8 = 3;

// Helper kinds.
const K_MAP: u8 = 0;
const K_FILTER: u8 = 1;
const K_TAKE: u8 = 2;
const K_DROP: u8 = 3;
const K_FLATMAP: u8 = 4;
const K_CONCAT: u8 = 5;
const K_CHUNKS: u8 = 6;
const K_WINDOWS: u8 = 7;
const K_ZIP: u8 = 8;

/// zip: stride of the per-iterator records `[iter, next, open, padding,
/// key]` stored from `S_PAIRS` on.
const ZIP_STRIDE: usize = 5;
// zip modes (stored in `S_FN`).
const Z_SHORTEST: u8 = 0;
const Z_LONGEST: u8 = 1;
const Z_STRICT: u8 = 2;

pub(crate) fn init(vm: &mut Vm) {
    let ip = vm.intrinsics().iterator_prototype;
    let ctor = make_ctor(vm, "Iterator", 0, iterator_ctor, ip);
    vm.intrinsics_mut().extra.insert("Iterator", ctor);
    vm.define_method(ctor, "from", 1, iterator_from);
    vm.define_method(ctor, "concat", 0, iterator_concat);
    vm.define_method(ctor, "zip", 1, iterator_zip);
    vm.define_method(ctor, "zipKeyed", 1, iterator_zip_keyed);

    // §27.1.4.1 / §27.1.4.14: the odd accessor properties.
    vm.define_getter(ip, "constructor", proto_ctor_get, Some(proto_ctor_set));
    let tag = PropertyKey::Symbol(vm.symbols.to_string_tag.clone());
    vm.define_getter(ip, tag, proto_tag_get, Some(proto_tag_set));

    vm.define_method(ip, "drop", 1, proto_drop);
    vm.define_method(ip, "every", 1, proto_every);
    vm.define_method(ip, "filter", 1, proto_filter);
    vm.define_method(ip, "find", 1, proto_find);
    vm.define_method(ip, "flatMap", 1, proto_flat_map);
    vm.define_method(ip, "forEach", 1, proto_for_each);
    vm.define_method(ip, "map", 1, proto_map);
    vm.define_method(ip, "reduce", 1, proto_reduce);
    vm.define_method(ip, "some", 1, proto_some);
    vm.define_method(ip, "take", 1, proto_take);
    vm.define_method(ip, "toArray", 0, proto_to_array);
    vm.define_method(ip, "includes", 1, proto_includes);
    vm.define_method(ip, "join", 1, proto_join);
    vm.define_method(ip, "chunks", 1, proto_chunks);
    vm.define_method(ip, "windows", 1, proto_windows);
    let dispose = PropertyKey::Symbol(vm.symbols.dispose.clone());
    vm.define_method(ip, dispose, 0, proto_dispose);

    // %IteratorHelperPrototype% (§27.1.2.1).
    let hp = vm.new_object_with(Some(ip), ObjectKind::Ordinary);
    vm.define_method(hp, "next", 0, helper_next);
    vm.define_method(hp, "return", 0, helper_return);
    crate::util::to_string_tag(vm, hp, "Iterator Helper");
    vm.intrinsics_mut()
        .extra
        .insert("IteratorHelperPrototype", hp);

    // %WrapForValidIteratorPrototype% (§27.1.3.2.1.1).
    let wp = vm.new_object_with(Some(ip), ObjectKind::Ordinary);
    vm.define_method(wp, "next", 0, wrap_next);
    vm.define_method(wp, "return", 0, wrap_return);
    vm.intrinsics_mut()
        .extra
        .insert("WrapForValidIteratorPrototype", wp);
}

/// Iterator ( ) ([§27.1.3.1](https://tc39.es/ecma262/#sec-iterator-constructor)).
fn iterator_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    match c.new_target {
        Some(nt) if nt != c.callee => {
            let o = vm.ordinary_create_from_constructor(nt, |i| i.iterator_prototype)?;
            Ok(Value::Object(o))
        }
        _ => Err(vm.type_error("Iterator is an abstract class and cannot be constructed directly")),
    }
}

fn proto_ctor_get(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(vm
        .intrinsic("Iterator")
        .map_or(Value::Undefined, Value::Object))
}

fn proto_ctor_set(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    setter_ignoring_proto(
        vm,
        &c.this,
        PropertyKey::from_static("constructor"),
        c.arg(0),
    )?;
    Ok(Value::Undefined)
}

fn proto_tag_get(_vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::str("Iterator"))
}

fn proto_tag_set(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let k = PropertyKey::Symbol(vm.symbols.to_string_tag.clone());
    setter_ignoring_proto(vm, &c.this, k, c.arg(0))?;
    Ok(Value::Undefined)
}

/// SetterThatIgnoresPrototypeProperties(this, %Iterator.prototype%, p, v)
/// ([§27.1.4.14.1](https://tc39.es/ecma262/#sec-SetterThatIgnoresPrototypeProperties)).
fn setter_ignoring_proto(vm: &mut Vm, this: &Value, p: PropertyKey, v: Value) -> JsResult<()> {
    let Value::Object(o) = this else {
        return Err(vm.type_error("setter called on non-object"));
    };
    if *o == vm.intrinsics().iterator_prototype {
        return Err(vm.type_error("Cannot assign to this property of Iterator.prototype"));
    }
    if vm.get_own_property(*o, &p)?.is_none() {
        vm.create_data_property_or_throw(*o, p, v)
    } else {
        vm.set_v(this, p, v, true)
    }
}

/// GetIteratorDirect ([§7.4.2](https://tc39.es/ecma262/#sec-getiteratordirect)).
fn get_iterator_direct(vm: &mut Vm, o: &Value) -> JsResult<Value> {
    let next = vm.get_v(o, &PropertyKey::from_static("next"))?;
    vm.root(&next);
    Ok(next)
}

/// GetIteratorFlattenable ([§7.4.4](https://tc39.es/ecma262/#sec-getiteratorflattenable)).
fn get_iterator_flattenable(
    vm: &mut Vm,
    obj: &Value,
    allow_strings: bool,
) -> JsResult<(Value, Value)> {
    if !obj.is_object() && !(allow_strings && matches!(obj, Value::String(_))) {
        return Err(vm.type_error("value is not an object"));
    }
    let key = PropertyKey::Symbol(vm.symbols.iterator.clone());
    let m = vm.get_method(obj, &key)?;
    let it = if m.is_undefined() {
        obj.clone()
    } else {
        vm.call(&m, obj.clone(), &[])?
    };
    if !it.is_object() {
        return Err(vm.type_error("iterator is not an object"));
    }
    vm.root(&it);
    let next = get_iterator_direct(vm, &it)?;
    Ok((it, next))
}

/// IteratorStep without reading `value`: `false` when done.
fn iterator_step(vm: &mut Vm, it: &Value, next: &Value) -> JsResult<bool> {
    let r = vm.call(next, it.clone(), &[])?;
    let Value::Object(ro) = r else {
        return Err(vm.type_error("Iterator result is not an object"));
    };
    let done = vm.get(ro, &PropertyKey::from_static("done"), &r)?;
    Ok(!vm.truthy(&done))
}

// ------------------------------------------------------- Iterator.from

/// Iterator.from ( O ) ([§27.1.3.2.1](https://tc39.es/ecma262/#sec-iterator.from)).
fn iterator_from(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let (it, next) = get_iterator_flattenable(vm, &c.arg(0), true)?;
    let ctor = vm
        .intrinsic("Iterator")
        .map_or(Value::Undefined, Value::Object);
    if vm.ordinary_has_instance(&ctor, &it)? {
        return Ok(it);
    }
    let wp = vm
        .intrinsic("WrapForValidIteratorPrototype")
        .unwrap_or(vm.intrinsics().iterator_prototype);
    let slots = vm.slot_values([it, next]);
    Ok(Value::Object(vm.alloc(JsObject::new(
        Some(wp),
        ObjectKind::Slots(WRAP, slots),
    ))))
}

fn wrap_record(vm: &mut Vm, this: &Value) -> JsResult<(Value, Value)> {
    if let Value::Object(o) = this
        && let ObjectKind::Slots(WRAP, s) = &vm.obj_for_kind(*o).kind
        && s.len() == 2
    {
        return Ok((s[0].clone(), s[1].clone()));
    }
    Err(vm.type_error("not a wrapped iterator"))
}

/// %WrapForValidIteratorPrototype%.next ( ).
fn wrap_next(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let (it, next) = wrap_record(vm, &c.this)?;
    vm.call(&next, it, &[])
}

/// %WrapForValidIteratorPrototype%.return ( ).
fn wrap_return(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let (it, _) = wrap_record(vm, &c.this)?;
    let m = vm.get_method(&it, &PropertyKey::from_static("return"))?;
    if m.is_undefined() {
        return Ok(vm.create_iter_result(Value::Undefined, true));
    }
    vm.call(&m, it, &[])
}

// ----------------------------------------------------- Iterator.concat

/// Iterator.concat ( ...items ) (iterator sequencing).
fn iterator_concat(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let key = PropertyKey::Symbol(vm.symbols.iterator.clone());
    let mut slots = vec![
        Value::Number(f64::from(ST_START)),
        Value::Number(f64::from(K_CONCAT)),
        Value::Undefined,
        Value::Undefined,
        Value::Undefined,
        Value::Number(0.0),
        Value::Undefined,
        Value::Undefined,
        Value::Number(0.0),
    ];
    for item in c.args {
        if !item.is_object() {
            return Err(vm.type_error("Iterator.concat: argument is not an object"));
        }
        let m = vm.get_method(item, &key)?;
        if m.is_undefined() {
            return Err(vm.type_error("Iterator.concat: argument is not iterable"));
        }
        vm.root(&m);
        slots.push(m);
        slots.push(item.clone());
    }
    Ok(Value::Object(new_helper(vm, slots)))
}

fn new_helper(vm: &mut Vm, slots: Vec<Value>) -> ObjRef {
    let hp = vm
        .intrinsic("IteratorHelperPrototype")
        .unwrap_or(vm.intrinsics().iterator_prototype);
    let slots = vm.slot_values_from(slots);
    vm.alloc(JsObject::new(Some(hp), ObjectKind::Slots(HELPER, slots)))
}

// -------------------------------------------------- prototype methods

/// Common prologue: `this` must be an object; `f` must be callable or the
/// receiver is closed with a TypeError; then GetIteratorDirect.
fn prologue_callable(
    vm: &mut Vm,
    c: &CallCtx<'_>,
    method: &str,
) -> JsResult<(Value, Value, Value)> {
    let o = c.this.clone();
    if !o.is_object() {
        return Err(vm.type_error(&format!("Iterator.prototype.{method} called on non-object")));
    }
    let f = c.arg(0);
    if !vm.is_callable(&f) {
        let e = vm.type_error(&format!(
            "Iterator.prototype.{method}: argument is not a function"
        ));
        return Err(close_with(vm, &o, e));
    }
    let next = get_iterator_direct(vm, &o)?;
    Ok((o, next, f))
}

fn helper_slots(kind: u8, it: Value, next: Value, f: Value, a: Value) -> Vec<Value> {
    vec![
        Value::Number(f64::from(ST_START)),
        Value::Number(f64::from(kind)),
        it,
        next,
        f,
        Value::Number(0.0),
        a,
        Value::Undefined,
        Value::Undefined,
    ]
}

fn make_fn_helper(vm: &mut Vm, c: &CallCtx<'_>, method: &str, kind: u8) -> JsResult<Value> {
    let (it, next, f) = prologue_callable(vm, c, method)?;
    let slots = helper_slots(kind, it, next, f, Value::Undefined);
    Ok(Value::Object(new_helper(vm, slots)))
}

/// Iterator.prototype.map ([§27.1.4.8](https://tc39.es/ecma262/#sec-iterator.prototype.map)).
fn proto_map(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    make_fn_helper(vm, c, "map", K_MAP)
}

/// Iterator.prototype.filter ([§27.1.4.4](https://tc39.es/ecma262/#sec-iterator.prototype.filter)).
fn proto_filter(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    make_fn_helper(vm, c, "filter", K_FILTER)
}

/// Iterator.prototype.flatMap ([§27.1.4.6](https://tc39.es/ecma262/#sec-iterator.prototype.flatmap)).
fn proto_flat_map(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    make_fn_helper(vm, c, "flatMap", K_FLATMAP)
}

/// Shared limit validation of take/drop.
fn limit_helper(vm: &mut Vm, c: &CallCtx<'_>, method: &str, kind: u8) -> JsResult<Value> {
    let o = c.this.clone();
    if !o.is_object() {
        return Err(vm.type_error(&format!("Iterator.prototype.{method} called on non-object")));
    }
    let num = match vm.to_number(&c.arg(0)) {
        Ok(n) => n,
        Err(e) => return Err(close_with(vm, &o, e)),
    };
    if num.is_nan() {
        let e = vm.range_error(&format!("Iterator.prototype.{method}: limit is NaN"));
        return Err(close_with(vm, &o, e));
    }
    if num.is_finite() && num > 9_007_199_254_740_991.0 {
        let e = vm.range_error(&format!("Iterator.prototype.{method}: limit is too large"));
        return Err(close_with(vm, &o, e));
    }
    let limit = vm.to_integer_or_infinity(&Value::Number(num))?;
    if limit < 0.0 {
        let e = vm.range_error(&format!("Iterator.prototype.{method}: limit is negative"));
        return Err(close_with(vm, &o, e));
    }
    let next = get_iterator_direct(vm, &o)?;
    let slots = helper_slots(kind, o, next, Value::Undefined, Value::Number(limit));
    Ok(Value::Object(new_helper(vm, slots)))
}

/// Iterator.prototype.take ([§27.1.4.12](https://tc39.es/ecma262/#sec-iterator.prototype.take)).
fn proto_take(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    limit_helper(vm, c, "take", K_TAKE)
}

/// Iterator.prototype.drop ([§27.1.4.2](https://tc39.es/ecma262/#sec-iterator.prototype.drop)).
fn proto_drop(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    limit_helper(vm, c, "drop", K_DROP)
}

/// Iterator.prototype.reduce ([§27.1.4.9](https://tc39.es/ecma262/#sec-iterator.prototype.reduce)).
fn proto_reduce(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let (it, next, f) = prologue_callable(vm, c, "reduce")?;
    let (mut acc, mut counter) = if c.args.len() < 2 {
        match vm.iterator_step_value(&it, &next)? {
            Some(v) => (v, 1.0),
            None => return Err(vm.type_error("Reduce of empty iterator with no initial value")),
        }
    } else {
        (c.arg(1), 0.0)
    };
    loop {
        vm.root(&acc);
        let Some(v) = vm.iterator_step_value(&it, &next)? else {
            return Ok(acc);
        };
        match vm.call(&f, Value::Undefined, &[acc, v, Value::Number(counter)]) {
            Ok(r) => acc = r,
            Err(e) => return Err(close_with(vm, &it, e)),
        }
        counter += 1.0;
    }
}

/// Iterator.prototype.toArray ([§27.1.4.13](https://tc39.es/ecma262/#sec-iterator.prototype.toarray)).
fn proto_to_array(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = c.this.clone();
    if !o.is_object() {
        return Err(vm.type_error("Iterator.prototype.toArray called on non-object"));
    }
    let next = get_iterator_direct(vm, &o)?;
    let mut items = Vec::new();
    while let Some(v) = vm.iterator_step_value(&o, &next)? {
        vm.root(&v);
        items.push(v);
    }
    Ok(Value::Object(vm.new_array(items)))
}

/// Iterator.prototype.forEach ([§27.1.4.7](https://tc39.es/ecma262/#sec-iterator.prototype.foreach)).
fn proto_for_each(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let (it, next, f) = prologue_callable(vm, c, "forEach")?;
    let mut counter = 0.0;
    while let Some(v) = vm.iterator_step_value(&it, &next)? {
        if let Err(e) = vm.call(&f, Value::Undefined, &[v, Value::Number(counter)]) {
            return Err(close_with(vm, &it, e));
        }
        counter += 1.0;
    }
    Ok(Value::Undefined)
}

/// Shared loop of some/every/find. `want` is the predicate outcome that
/// stops the iteration; returns the stopping value, if any.
fn short_circuit(
    vm: &mut Vm,
    c: &CallCtx<'_>,
    method: &str,
    want: bool,
) -> JsResult<Option<Value>> {
    let (it, next, f) = prologue_callable(vm, c, method)?;
    let mut counter = 0.0;
    while let Some(v) = vm.iterator_step_value(&it, &next)? {
        vm.root(&v);
        let r = match vm.call(&f, Value::Undefined, &[v.clone(), Value::Number(counter)]) {
            Ok(r) => r,
            Err(e) => return Err(close_with(vm, &it, e)),
        };
        if r.to_boolean() == want {
            vm.iterator_close(&it)?;
            return Ok(Some(v));
        }
        counter += 1.0;
    }
    Ok(None)
}

/// Iterator.prototype.some ([§27.1.4.11](https://tc39.es/ecma262/#sec-iterator.prototype.some)).
fn proto_some(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Bool(short_circuit(vm, c, "some", true)?.is_some()))
}

/// Iterator.prototype.every ([§27.1.4.3](https://tc39.es/ecma262/#sec-iterator.prototype.every)).
fn proto_every(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Bool(short_circuit(vm, c, "every", false)?.is_none()))
}

/// Iterator.prototype.find ([§27.1.4.5](https://tc39.es/ecma262/#sec-iterator.prototype.find)).
fn proto_find(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(short_circuit(vm, c, "find", true)?.unwrap_or_default())
}

/// Iterator.prototype [ %Symbol.dispose% ] ( ) (explicit resource management).
fn proto_dispose(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let m = vm.get_method(&c.this, &PropertyKey::from_static("return"))?;
    if !m.is_undefined() {
        vm.call(&m, c.this.clone(), &[])?;
    }
    Ok(Value::Undefined)
}

// --------------------------------------------- %IteratorHelperPrototype%

fn slot(vm: &Vm, o: ObjRef, i: usize) -> Value {
    match &vm.obj_for_kind(o).kind {
        ObjectKind::Slots(_, s) => s.get(i).cloned().unwrap_or_default(),
        _ => Value::Undefined,
    }
}

fn set_slot(vm: &mut Vm, o: ObjRef, i: usize, v: Value) {
    if let ObjectKind::Slots(_, s) = &mut vm.obj_mut(o).kind
        && let Some(x) = s.get_mut(i)
    {
        *x = v;
    }
}

fn num_slot(vm: &Vm, o: ObjRef, i: usize) -> f64 {
    match slot(vm, o, i) {
        Value::Number(n) => n,
        _ => 0.0,
    }
}

fn state(vm: &Vm, o: ObjRef) -> u8 {
    num_slot(vm, o, S_STATE) as u8
}

fn set_state(vm: &mut Vm, o: ObjRef, st: u8) {
    set_slot(vm, o, S_STATE, Value::Number(f64::from(st)));
}

/// GeneratorValidate with brand "Iterator Helper".
fn this_helper(vm: &mut Vm, this: &Value) -> JsResult<ObjRef> {
    if let Value::Object(o) = this
        && let ObjectKind::Slots(HELPER, s) = &vm.obj_for_kind(*o).kind
        && s.len() >= S_PAIRS
    {
        return Ok(*o);
    }
    Err(vm.type_error("not an Iterator Helper object"))
}

/// %IteratorHelperPrototype%.next ( ) ([§27.1.2.1.1](https://tc39.es/ecma262/#sec-%iteratorhelperprototype%.next)).
fn helper_next(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_helper(vm, &c.this)?;
    match state(vm, o) {
        ST_RUNNING => return Err(vm.type_error("Iterator Helper is already running")),
        ST_DONE => return Ok(vm.create_iter_result(Value::Undefined, true)),
        _ => {}
    }
    set_state(vm, o, ST_RUNNING);
    match run_helper(vm, o) {
        Ok(Some(v)) => {
            set_state(vm, o, ST_YIELD);
            Ok(vm.create_iter_result(v, false))
        }
        Ok(None) => {
            set_state(vm, o, ST_DONE);
            Ok(vm.create_iter_result(Value::Undefined, true))
        }
        Err(e) => {
            set_state(vm, o, ST_DONE);
            Err(e)
        }
    }
}

/// Resumes the helper's closure until its next Yield (`Some`) or its end
/// (`None`).
fn run_helper(vm: &mut Vm, o: ObjRef) -> JsResult<Option<Value>> {
    let kind = num_slot(vm, o, S_KIND) as u8;
    let it = slot(vm, o, S_ITER);
    let next = slot(vm, o, S_NEXT);
    let f = slot(vm, o, S_FN);
    match kind {
        K_MAP => {
            let Some(v) = vm.iterator_step_value(&it, &next)? else {
                return Ok(None);
            };
            let counter = num_slot(vm, o, S_COUNTER);
            let mapped = match vm.call(&f, Value::Undefined, &[v, Value::Number(counter)]) {
                Ok(m) => m,
                Err(e) => return Err(close_with(vm, &it, e)),
            };
            set_slot(vm, o, S_COUNTER, Value::Number(counter + 1.0));
            Ok(Some(mapped))
        }
        K_FILTER => loop {
            let Some(v) = vm.iterator_step_value(&it, &next)? else {
                return Ok(None);
            };
            vm.root(&v);
            let counter = num_slot(vm, o, S_COUNTER);
            let sel = match vm.call(&f, Value::Undefined, &[v.clone(), Value::Number(counter)]) {
                Ok(m) => m,
                Err(e) => return Err(close_with(vm, &it, e)),
            };
            set_slot(vm, o, S_COUNTER, Value::Number(counter + 1.0));
            if sel.to_boolean() {
                return Ok(Some(v));
            }
        },
        K_TAKE => {
            let rem = num_slot(vm, o, S_A);
            if rem <= 0.0 {
                vm.iterator_close(&it)?;
                return Ok(None);
            }
            if rem.is_finite() {
                set_slot(vm, o, S_A, Value::Number(rem - 1.0));
            }
            vm.iterator_step_value(&it, &next)
        }
        K_DROP => {
            let mut rem = num_slot(vm, o, S_A);
            while rem > 0.0 {
                if rem.is_finite() {
                    rem -= 1.0;
                    set_slot(vm, o, S_A, Value::Number(rem));
                }
                if !iterator_step(vm, &it, &next)? {
                    return Ok(None);
                }
            }
            vm.iterator_step_value(&it, &next)
        }
        K_FLATMAP => loop {
            let mut inner = slot(vm, o, S_A);
            let mut inner_next = slot(vm, o, S_B);
            if inner.is_undefined() {
                let Some(v) = vm.iterator_step_value(&it, &next)? else {
                    return Ok(None);
                };
                let counter = num_slot(vm, o, S_COUNTER);
                let r = vm
                    .call(&f, Value::Undefined, &[v, Value::Number(counter)])
                    .and_then(|mapped| get_iterator_flattenable(vm, &mapped, false));
                match r {
                    Ok((i, n)) => {
                        set_slot(vm, o, S_A, i.clone());
                        set_slot(vm, o, S_B, n.clone());
                        inner = i;
                        inner_next = n;
                    }
                    Err(e) => return Err(close_with(vm, &it, e)),
                }
            }
            match vm.iterator_step_value(&inner, &inner_next) {
                Ok(Some(v)) => return Ok(Some(v)),
                Ok(None) => {
                    set_slot(vm, o, S_A, Value::Undefined);
                    set_slot(vm, o, S_B, Value::Undefined);
                    let counter = num_slot(vm, o, S_COUNTER);
                    set_slot(vm, o, S_COUNTER, Value::Number(counter + 1.0));
                }
                Err(e) => return Err(close_with(vm, &it, e)),
            }
        },
        K_CONCAT => loop {
            let mut inner = slot(vm, o, S_A);
            let mut inner_next = slot(vm, o, S_B);
            if inner.is_undefined() {
                let idx = num_slot(vm, o, S_C) as usize;
                let base = S_PAIRS + 2 * idx;
                let len = match &vm.obj_for_kind(o).kind {
                    ObjectKind::Slots(_, s) => s.len(),
                    _ => 0,
                };
                if base + 1 >= len {
                    return Ok(None);
                }
                set_slot(vm, o, S_C, Value::Number((idx + 1) as f64));
                let m = slot(vm, o, base);
                let iterable = slot(vm, o, base + 1);
                let i = vm.call(&m, iterable, &[])?;
                if !i.is_object() {
                    return Err(vm.type_error("Iterator.concat: iterator is not an object"));
                }
                vm.root(&i);
                let n = get_iterator_direct(vm, &i)?;
                set_slot(vm, o, S_A, i.clone());
                set_slot(vm, o, S_B, n.clone());
                inner = i;
                inner_next = n;
            }
            match vm.iterator_step_value(&inner, &inner_next)? {
                Some(v) => return Ok(Some(v)),
                None => {
                    set_slot(vm, o, S_A, Value::Undefined);
                    set_slot(vm, o, S_B, Value::Undefined);
                }
            }
        },
        K_CHUNKS => run_chunks(vm, o, &it, &next),
        K_WINDOWS => run_windows(vm, o, &it, &next),
        K_ZIP => run_zip(vm, o),
        _ => Ok(None),
    }
}

/// %IteratorHelperPrototype%.return ( ) ([§27.1.2.1.2](https://tc39.es/ecma262/#sec-%iteratorhelperprototype%.return)).
fn helper_return(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_helper(vm, &c.this)?;
    let kind = num_slot(vm, o, S_KIND) as u8;
    let it = slot(vm, o, S_ITER);
    match state(vm, o) {
        ST_START => {
            set_state(vm, o, ST_DONE);
            if kind == K_ZIP {
                zip_close_all(vm, o, None)?;
            } else if kind != K_CONCAT {
                vm.iterator_close(&it)?;
            }
            return Ok(vm.create_iter_result(Value::Undefined, true));
        }
        ST_RUNNING => return Err(vm.type_error("Iterator Helper is already running")),
        ST_DONE => return Ok(vm.create_iter_result(Value::Undefined, true)),
        _ => {}
    }
    // Suspended at a Yield: resume with a return completion.
    set_state(vm, o, ST_RUNNING);
    let inner = slot(vm, o, S_A);
    let r: JsResult<()> = match kind {
        K_FLATMAP if !inner.is_undefined() => match vm.iterator_close(&inner) {
            Ok(()) => vm.iterator_close(&it),
            Err(e) => Err(close_with(vm, &it, e)),
        },
        K_CONCAT => {
            if inner.is_undefined() {
                Ok(())
            } else {
                vm.iterator_close(&inner)
            }
        }
        K_ZIP => zip_close_all(vm, o, None),
        K_CHUNKS | K_WINDOWS if matches!(slot(vm, o, S_C), Value::Bool(true)) => Ok(()),
        _ => vm.iterator_close(&it),
    };
    set_state(vm, o, ST_DONE);
    r?;
    Ok(vm.create_iter_result(Value::Undefined, true))
}

// ------------------------------------------------ proposal: includes/join

/// Iterator.prototype.includes ( searchElement [ , skippedElements ] )
/// (proposal-iterator-includes).
fn proto_includes(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = c.this.clone();
    if !o.is_object() {
        return Err(vm.type_error("Iterator.prototype.includes called on non-object"));
    }
    let to_skip = match c.arg(1) {
        Value::Undefined => 0.0,
        Value::Number(n) if n.is_infinite() || (n.is_finite() && n.trunc() == n) => n,
        _ => {
            let e = vm.type_error(
                "Iterator.prototype.includes: skippedElements must be an integral number",
            );
            return Err(close_with(vm, &o, e));
        }
    };
    if to_skip < 0.0 {
        let e = vm.range_error("Iterator.prototype.includes: skippedElements is negative");
        return Err(close_with(vm, &o, e));
    }
    if to_skip.is_finite() && to_skip > 9_007_199_254_740_991.0 {
        let e = vm.range_error("Iterator.prototype.includes: skippedElements is too large");
        return Err(close_with(vm, &o, e));
    }
    let next = get_iterator_direct(vm, &o)?;
    let search = c.arg(0);
    let mut skipped = 0.0;
    while let Some(v) = vm.iterator_step_value(&o, &next)? {
        if skipped < to_skip {
            skipped += 1.0;
        } else if oxide_js_vm::conv::same_value_zero(&v, &search) {
            vm.iterator_close(&o)?;
            return Ok(Value::Bool(true));
        }
    }
    Ok(Value::Bool(false))
}

/// Iterator.prototype.join ( separator ) (proposal-iterator-join).
fn proto_join(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = c.this.clone();
    if !o.is_object() {
        return Err(vm.type_error("Iterator.prototype.join called on non-object"));
    }
    let sep = match c.arg(0) {
        Value::Undefined => oxide_js_vm::JsStr::from(","),
        s => match vm.to_string(&s) {
            Ok(s) => s,
            Err(e) => return Err(close_with(vm, &o, e)),
        },
    };
    let next = get_iterator_direct(vm, &o)?;
    let mut out: Vec<u16> = Vec::new();
    let mut first = true;
    while let Some(v) = vm.iterator_step_value(&o, &next)? {
        if !first {
            out.extend_from_slice(sep.units());
        }
        first = false;
        if !v.is_nullish() {
            match vm.to_string(&v) {
                Ok(s) => out.extend_from_slice(s.units()),
                Err(e) => return Err(close_with(vm, &o, e)),
            }
        }
        if out.len() > oxide_js_vm::MAX_STRING_LEN {
            let e = vm.range_error("Invalid string length");
            return Err(close_with(vm, &o, e));
        }
    }
    Ok(Value::String(oxide_js_vm::JsStr::from_vec(out)))
}

// ---------------------------------------------- proposal: chunks/windows

/// Validates a chunk/window size (an integral Number in [1, 2^32 - 1]).
fn validate_size(vm: &mut Vm, o: &Value, v: &Value, method: &str) -> JsResult<f64> {
    let Value::Number(n) = *v else {
        let e = vm.type_error(&format!(
            "Iterator.prototype.{method}: size is not a number"
        ));
        return Err(close_with(vm, o, e));
    };
    if !n.is_finite() || n.trunc() != n {
        let e = vm.type_error(&format!(
            "Iterator.prototype.{method}: size is not an integral number"
        ));
        return Err(close_with(vm, o, e));
    }
    if !(1.0..=4_294_967_295.0).contains(&n) {
        let e = vm.range_error(&format!(
            "Iterator.prototype.{method}: size is out of range"
        ));
        return Err(close_with(vm, o, e));
    }
    Ok(n)
}

/// Iterator.prototype.chunks ( chunkSize ) (proposal-iterator-chunking).
fn proto_chunks(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = c.this.clone();
    if !o.is_object() {
        return Err(vm.type_error("Iterator.prototype.chunks called on non-object"));
    }
    let size = validate_size(vm, &o, &c.arg(0), "chunks")?;
    let next = get_iterator_direct(vm, &o)?;
    let mut slots = helper_slots(K_CHUNKS, o, next, Value::Number(size), Value::Undefined);
    slots[S_C] = Value::Bool(false);
    Ok(Value::Object(new_helper(vm, slots)))
}

/// Iterator.prototype.windows ( windowSize [ , undersized ] )
/// (proposal-iterator-chunking).
fn proto_windows(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = c.this.clone();
    if !o.is_object() {
        return Err(vm.type_error("Iterator.prototype.windows called on non-object"));
    }
    let size = validate_size(vm, &o, &c.arg(0), "windows")?;
    let allow_partial = match c.arg(1) {
        Value::Undefined => false,
        Value::String(s) if s.to_rust_string() == "only-full" => false,
        Value::String(s) if s.to_rust_string() == "allow-partial" => true,
        _ => {
            let e = vm.type_error("Iterator.prototype.windows: invalid 'undersized' value");
            return Err(close_with(vm, &o, e));
        }
    };
    let next = get_iterator_direct(vm, &o)?;
    let mut slots = helper_slots(
        K_WINDOWS,
        o,
        next,
        Value::Number(size),
        Value::Bool(allow_partial),
    );
    slots[S_C] = Value::Bool(false);
    Ok(Value::Object(new_helper(vm, slots)))
}

/// Runs `f` on the helper's buffer (the slots from `S_PAIRS` on).
fn with_buffer<R>(vm: &mut Vm, o: ObjRef, f: impl FnOnce(&mut Vec<Value>) -> R) -> Option<R> {
    match &mut vm.obj_mut(o).kind {
        ObjectKind::Slots(_, s) if s.len() >= S_PAIRS => {
            let mut b = s.split_off(S_PAIRS);
            let r = f(&mut b);
            s.extend(b);
            Some(r)
        }
        _ => None,
    }
}

fn run_chunks(vm: &mut Vm, o: ObjRef, it: &Value, next: &Value) -> JsResult<Option<Value>> {
    if matches!(slot(vm, o, S_C), Value::Bool(true)) {
        return Ok(None);
    }
    let size = num_slot(vm, o, S_FN) as usize;
    loop {
        match vm.iterator_step_value(it, next)? {
            None => {
                let buf = with_buffer(vm, o, std::mem::take).unwrap_or_default();
                if buf.is_empty() {
                    return Ok(None);
                }
                set_slot(vm, o, S_C, Value::Bool(true));
                return Ok(Some(Value::Object(vm.new_array(buf))));
            }
            Some(v) => {
                let full = with_buffer(vm, o, |b| {
                    b.push(v);
                    if b.len() >= size {
                        Some(std::mem::take(b))
                    } else {
                        None
                    }
                })
                .flatten();
                if let Some(buf) = full {
                    return Ok(Some(Value::Object(vm.new_array(buf))));
                }
            }
        }
    }
}

fn run_windows(vm: &mut Vm, o: ObjRef, it: &Value, next: &Value) -> JsResult<Option<Value>> {
    if matches!(slot(vm, o, S_C), Value::Bool(true)) {
        return Ok(None);
    }
    let size = num_slot(vm, o, S_FN) as usize;
    let allow_partial = matches!(slot(vm, o, S_A), Value::Bool(true));
    loop {
        match vm.iterator_step_value(it, next)? {
            None => {
                let buf = with_buffer(vm, o, |b| b.clone()).unwrap_or_default();
                if allow_partial && !buf.is_empty() && buf.len() < size {
                    set_slot(vm, o, S_C, Value::Bool(true));
                    return Ok(Some(Value::Object(vm.new_array(buf))));
                }
                return Ok(None);
            }
            Some(v) => {
                let full = with_buffer(vm, o, |b| {
                    if b.len() >= size {
                        b.remove(0);
                    }
                    b.push(v);
                    if b.len() >= size {
                        Some(b.clone())
                    } else {
                        None
                    }
                })
                .flatten();
                if let Some(buf) = full {
                    return Ok(Some(Value::Object(vm.new_array(buf))));
                }
            }
        }
    }
}

// ------------------------------------------- proposal: zip / zipKeyed

/// IteratorCloseAll over `iters` (in reverse order) with a throw
/// completion `e`: returns `e` (or a halt).
fn close_all_throw(vm: &mut Vm, iters: &[Value], e: Throw) -> Throw {
    let v = match &e {
        Throw::Halt(_) => return e,
        Throw::Value(v) => v,
    };
    // Keep the exception alive while the `return` methods run.
    vm.root(v);
    for it in iters.iter().rev() {
        if let Err(h) = vm.iterator_close_quiet(it) {
            return Throw::Halt(h);
        }
    }
    e
}

/// GetOptionsObject + mode/padding reads: (mode, padding option).
fn zip_options(vm: &mut Vm, options: &Value) -> JsResult<(u8, Value)> {
    let opts = match options {
        Value::Undefined => return Ok((Z_SHORTEST, Value::Undefined)),
        Value::Object(o) => *o,
        _ => return Err(vm.type_error("options must be an object")),
    };
    let mode = vm.get(opts, &PropertyKey::from_static("mode"), options)?;
    let mode = match &mode {
        Value::Undefined => Z_SHORTEST,
        Value::String(s) => match s.to_rust_string().as_str() {
            "shortest" => Z_SHORTEST,
            "longest" => Z_LONGEST,
            "strict" => Z_STRICT,
            _ => return Err(vm.type_error("invalid zip mode")),
        },
        _ => return Err(vm.type_error("invalid zip mode")),
    };
    let mut padding = Value::Undefined;
    if mode == Z_LONGEST {
        padding = vm.get(opts, &PropertyKey::from_static("padding"), options)?;
        if !padding.is_undefined() && !padding.is_object() {
            return Err(vm.type_error("padding must be an object"));
        }
        vm.root(&padding);
    }
    Ok((mode, padding))
}

/// Iterator.zip ( iterables [ , options ] ) (proposal-joint-iteration).
fn iterator_zip(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let iterables = c.arg(0);
    if !iterables.is_object() {
        return Err(vm.type_error("Iterator.zip: iterables is not an object"));
    }
    let (mode, pad_opt) = zip_options(vm, &c.arg(1))?;
    let (input, input_next) = vm.get_iterator(&iterables)?;
    vm.root(&input);
    vm.root(&input_next);
    let mut iters: Vec<Value> = Vec::new();
    let mut nexts: Vec<Value> = Vec::new();
    loop {
        let v = match vm.iterator_step_value(&input, &input_next) {
            Ok(Some(v)) => v,
            Ok(None) => break,
            Err(e) => return Err(close_all_throw(vm, &iters, e)),
        };
        match get_iterator_flattenable(vm, &v, false) {
            Ok((i, n)) => {
                iters.push(i);
                nexts.push(n);
            }
            Err(e) => {
                let mut all = vec![input.clone()];
                all.extend(iters.iter().cloned());
                return Err(close_all_throw(vm, &all, e));
            }
        }
    }
    let n = iters.len();
    let mut padding = vec![Value::Undefined; n];
    if mode == Z_LONGEST && !pad_opt.is_undefined() {
        let (pi, pn) = match vm.get_iterator(&pad_opt) {
            Ok(x) => x,
            Err(e) => return Err(close_all_throw(vm, &iters, e)),
        };
        vm.root(&pi);
        vm.root(&pn);
        let mut using = true;
        for p in padding.iter_mut() {
            match vm.iterator_step_value(&pi, &pn) {
                Ok(Some(v)) => {
                    vm.root(&v);
                    *p = v;
                }
                Ok(None) => {
                    using = false;
                    break;
                }
                Err(e) => return Err(close_all_throw(vm, &iters, e)),
            }
        }
        if using && let Err(e) = vm.iterator_close(&pi) {
            return Err(close_all_throw(vm, &iters, e));
        }
    }
    let keys = vec![Value::Undefined; n];
    Ok(Value::Object(make_zip(
        vm, mode, false, iters, nexts, padding, keys,
    )))
}

/// Iterator.zipKeyed ( iterables [ , options ] ) (proposal-joint-iteration).
fn iterator_zip_keyed(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let iterables = c.arg(0);
    let Value::Object(io) = iterables else {
        return Err(vm.type_error("Iterator.zipKeyed: iterables is not an object"));
    };
    let (mode, pad_opt) = zip_options(vm, &c.arg(1))?;
    let all_keys = vm.own_property_keys(io)?;
    let mut iters: Vec<Value> = Vec::new();
    let mut nexts: Vec<Value> = Vec::new();
    let mut keys: Vec<Value> = Vec::new();
    for key in all_keys {
        let desc = match vm.get_own_property(io, &key) {
            Ok(d) => d,
            Err(e) => return Err(close_all_throw(vm, &iters, e)),
        };
        if !desc.is_some_and(|d| d.enumerable == Some(true)) {
            continue;
        }
        let v = match vm.get(io, &key, &iterables) {
            Ok(v) => v,
            Err(e) => return Err(close_all_throw(vm, &iters, e)),
        };
        if v.is_undefined() {
            continue;
        }
        match get_iterator_flattenable(vm, &v, false) {
            Ok((i, n)) => {
                iters.push(i);
                nexts.push(n);
                keys.push(key.to_value());
            }
            Err(e) => return Err(close_all_throw(vm, &iters, e)),
        }
    }
    let n = iters.len();
    let mut padding = vec![Value::Undefined; n];
    if mode == Z_LONGEST
        && let Value::Object(po) = pad_opt
    {
        for (p, k) in padding.iter_mut().zip(keys.iter()) {
            let r = vm
                .to_property_key(k)
                .and_then(|pk| vm.get(po, &pk, &pad_opt));
            match r {
                Ok(v) => {
                    vm.root(&v);
                    *p = v;
                }
                Err(e) => return Err(close_all_throw(vm, &iters, e)),
            }
        }
    }
    Ok(Value::Object(make_zip(
        vm, mode, true, iters, nexts, padding, keys,
    )))
}

fn make_zip(
    vm: &mut Vm,
    mode: u8,
    keyed: bool,
    iters: Vec<Value>,
    nexts: Vec<Value>,
    padding: Vec<Value>,
    keys: Vec<Value>,
) -> ObjRef {
    let n = iters.len();
    let mut slots = helper_slots(
        K_ZIP,
        Value::Undefined,
        Value::Undefined,
        Value::Number(f64::from(mode)),
        Value::Undefined,
    );
    slots[S_B] = Value::Bool(keyed);
    slots[S_C] = Value::Number(n as f64);
    for (((it, next), pad), key) in iters.into_iter().zip(nexts).zip(padding).zip(keys) {
        slots.extend([it, next, Value::Bool(true), pad, key]);
    }
    new_helper(vm, slots)
}

fn zip_count(vm: &Vm, o: ObjRef) -> usize {
    num_slot(vm, o, S_C) as usize
}

fn zip_field(vm: &Vm, o: ObjRef, i: usize, f: usize) -> Value {
    slot(vm, o, S_PAIRS + i * ZIP_STRIDE + f)
}

fn zip_is_open(vm: &Vm, o: ObjRef, i: usize) -> bool {
    matches!(zip_field(vm, o, i, 2), Value::Bool(true))
}

fn zip_set_closed(vm: &mut Vm, o: ObjRef, i: usize) {
    set_slot(vm, o, S_PAIRS + i * ZIP_STRIDE + 2, Value::Bool(false));
}

/// IteratorCloseAll(openIters, completion): `err` is a pending throw
/// completion (`None` = a normal or return completion).
fn zip_close_all(vm: &mut Vm, o: ObjRef, err: Option<Throw>) -> JsResult<()> {
    let mut err = err;
    match &err {
        Some(Throw::Halt(h)) => return Err(Throw::Halt(*h)),
        // Keep the exception alive while the `return` methods run.
        Some(Throw::Value(v)) => vm.root(v),
        None => {}
    }
    let n = zip_count(vm, o);
    for i in (0..n).rev() {
        if !zip_is_open(vm, o, i) {
            continue;
        }
        zip_set_closed(vm, o, i);
        let it = zip_field(vm, o, i, 0);
        if err.is_some() {
            vm.iterator_close_quiet(&it).map_err(Throw::Halt)?;
        } else if let Err(e) = vm.iterator_close(&it) {
            match &e {
                Throw::Halt(_) => return Err(e),
                Throw::Value(v) => vm.root(v),
            }
            err = Some(e);
        }
    }
    match err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn zip_length_mismatch(vm: &mut Vm, o: ObjRef) -> JsResult<Option<Value>> {
    let e = vm.type_error("Iterator.zip: iterators have different lengths");
    zip_close_all(vm, o, Some(e))?;
    Ok(None)
}

/// The IteratorZip closure, resumed until its next Yield.
fn run_zip(vm: &mut Vm, o: ObjRef) -> JsResult<Option<Value>> {
    let n = zip_count(vm, o);
    if n == 0 {
        return Ok(None);
    }
    let mode = num_slot(vm, o, S_FN) as u8;
    let mut results: Vec<Value> = Vec::with_capacity(n);
    for i in 0..n {
        let result = if !zip_is_open(vm, o, i) {
            // Only reachable in "longest" mode (iters[i] is null).
            zip_field(vm, o, i, 3)
        } else {
            let it = zip_field(vm, o, i, 0);
            let next = zip_field(vm, o, i, 1);
            match vm.iterator_step_value(&it, &next) {
                Err(e) => {
                    zip_set_closed(vm, o, i);
                    zip_close_all(vm, o, Some(e))?;
                    return Ok(None);
                }
                Ok(Some(v)) => v,
                Ok(None) => {
                    zip_set_closed(vm, o, i);
                    match mode {
                        Z_SHORTEST => {
                            zip_close_all(vm, o, None)?;
                            return Ok(None);
                        }
                        Z_STRICT => {
                            if i != 0 {
                                return zip_length_mismatch(vm, o);
                            }
                            for k in 1..n {
                                let it = zip_field(vm, o, k, 0);
                                let next = zip_field(vm, o, k, 1);
                                match iterator_step(vm, &it, &next) {
                                    Err(e) => {
                                        zip_set_closed(vm, o, k);
                                        zip_close_all(vm, o, Some(e))?;
                                        return Ok(None);
                                    }
                                    Ok(false) => zip_set_closed(vm, o, k),
                                    Ok(true) => return zip_length_mismatch(vm, o),
                                }
                            }
                            return Ok(None);
                        }
                        _ => {
                            if (0..n).all(|k| !zip_is_open(vm, o, k)) {
                                return Ok(None);
                            }
                            zip_field(vm, o, i, 3)
                        }
                    }
                }
            }
        };
        vm.root(&result);
        results.push(result);
    }
    if matches!(slot(vm, o, S_B), Value::Bool(true)) {
        let obj = vm.new_object_with(None, ObjectKind::Ordinary);
        for (i, r) in results.into_iter().enumerate() {
            let k = zip_field(vm, o, i, 4);
            let pk = vm.to_property_key(&k)?;
            vm.create_data_property_or_throw(obj, pk, r)?;
        }
        Ok(Some(Value::Object(obj)))
    } else {
        Ok(Some(Value::Object(vm.new_array(results))))
    }
}
