//! Keyed collections ([§24](https://tc39.es/ecma262/#sec-keyed-collections)):
//! Map, Set (including the ES2025 set methods), WeakMap, WeakSet, and the
//! managed-memory objects WeakRef and FinalizationRegistry
//! ([§26](https://tc39.es/ecma262/#sec-managing-memory)).
//!
//! WeakRef targets and the targets and unregister tokens of a
//! FinalizationRegistry are weak: the collector empties them once they
//! die (minor and full collections alike) and queues each registry with
//! collected targets for a cleanup task, which the host runs as a task of
//! its own (`Vm::run_finalization_cleanup`). Creating or dereferencing a
//! WeakRef keeps its target alive until the end of the current job
//! sequence (`Vm::keep_during_job`, `[[KeptAlive]]`).
//!
//! Slots tags used here: [`MAP_ITER`] = 120, [`SET_ITER`] = 121
//! (each `[collection, index, kind]`; kind 0 keys, 1 values, 2 entries).

use oxide_js_vm::object::{FinalizationCell, FinalizationCells, MapData};
use oxide_js_vm::shape::attrs;
use oxide_js_vm::{CallCtx, JsObject, JsResult, ObjRef, ObjectKind, PropertyKey, Throw, Value, Vm};

use crate::util::{make_ctor, species_getter, to_string_tag};

/// Slots tag: Map iterator `[map, index, kind]`.
pub(crate) const MAP_ITER: u32 = 120;
/// Slots tag: Set iterator `[set, index, kind]`.
pub(crate) const SET_ITER: u32 = 121;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Coll {
    Map,
    Set,
    WeakMap,
    WeakSet,
}

impl Coll {
    fn name(self) -> &'static str {
        match self {
            Coll::Map => "Map",
            Coll::Set => "Set",
            Coll::WeakMap => "WeakMap",
            Coll::WeakSet => "WeakSet",
        }
    }
}

fn data_mut(vm: &mut Vm, o: ObjRef, k: Coll) -> Option<&mut MapData> {
    match (&mut vm.obj_mut(o).kind, k) {
        (ObjectKind::Map(m), Coll::Map)
        | (ObjectKind::Set(m), Coll::Set)
        | (ObjectKind::WeakMap(m), Coll::WeakMap)
        | (ObjectKind::WeakSet(m), Coll::WeakSet) => Some(m),
        _ => None,
    }
}

fn data(vm: &Vm, o: ObjRef, k: Coll) -> Option<&MapData> {
    match (&vm.obj_for_kind(o).kind, k) {
        (ObjectKind::Map(m), Coll::Map)
        | (ObjectKind::Set(m), Coll::Set)
        | (ObjectKind::WeakMap(m), Coll::WeakMap)
        | (ObjectKind::WeakSet(m), Coll::WeakSet) => Some(m),
        _ => None,
    }
}

/// RequireInternalSlot(this, [[MapData]] / [[SetData]] / …).
fn this_coll(vm: &mut Vm, this: &Value, k: Coll, method: &str) -> JsResult<ObjRef> {
    if let Value::Object(o) = this
        && data(vm, *o, k).is_some()
    {
        return Ok(*o);
    }
    Err(vm.type_error(&format!(
        "{}.prototype.{method} called on incompatible receiver",
        k.name()
    )))
}

/// The entry at `index` of a collection: `None` past the end,
/// `Some(None)` for a deleted entry.
fn entry_at(vm: &Vm, o: ObjRef, k: Coll, index: usize) -> Option<Option<(Value, Value)>> {
    data(vm, o, k).and_then(|d| d.entries.get(index).cloned())
}

/// CanonicalizeKeyedCollectionKey: -0 becomes +0.
fn canon(v: Value) -> Value {
    match v {
        // -0 + 0 is +0; every other number is unchanged.
        Value::Number(n) => Value::Number(n + 0.0),
        v => v,
    }
}

/// CanBeHeldWeakly ([§9.13](https://tc39.es/ecma262/#sec-canbeheldweakly)).
pub(crate) fn can_be_held_weakly(v: &Value) -> bool {
    match v {
        Value::Object(_) => true,
        Value::Symbol(s) => !s.0.registered && !s.0.private,
        _ => false,
    }
}

/// Closes `it` after an abrupt completion `e` and returns `e` (halts are
/// propagated without closing).
pub(crate) fn close_with(vm: &mut Vm, it: &Value, e: Throw) -> Throw {
    match e {
        Throw::Value(ref v) => {
            // Keep the exception alive while `return` runs.
            vm.root(v);
            match vm.iterator_close_quiet(it) {
                Ok(()) => e,
                Err(h) => Throw::Halt(h),
            }
        }
        h => h,
    }
}

fn new_coll(vm: &mut Vm, proto: ObjRef, k: Coll) -> ObjRef {
    let d = Box::<MapData>::default();
    let kind = match k {
        Coll::Map => ObjectKind::Map(d),
        Coll::Set => ObjectKind::Set(d),
        Coll::WeakMap => ObjectKind::WeakMap(d),
        Coll::WeakSet => ObjectKind::WeakSet(d),
    };
    vm.alloc(JsObject::new(Some(proto), kind))
}

pub(crate) fn init(vm: &mut Vm) {
    init_map(vm);
    init_set(vm);
    init_weakmap(vm);
    init_weakset(vm);
    init_weakref(vm);
    init_finalization_registry(vm);
}

// ------------------------------------------------------------------ Map

fn init_map(vm: &mut Vm) {
    let proto = vm.new_object();
    let ctor = make_ctor(vm, "Map", 0, map_ctor, proto);
    vm.intrinsics_mut().map_prototype = proto;
    vm.define_method(ctor, "groupBy", 2, map_group_by);
    species_getter(vm, ctor);
    vm.define_method(proto, "clear", 0, map_clear);
    vm.define_method(proto, "delete", 1, map_delete);
    let entries = vm.define_method(proto, "entries", 0, map_entries);
    vm.define_method(proto, "forEach", 1, map_for_each);
    vm.define_method(proto, "get", 1, map_get);
    vm.define_method(proto, "getOrInsert", 2, map_get_or_insert);
    vm.define_method(proto, "getOrInsertComputed", 2, map_get_or_insert_computed);
    vm.define_method(proto, "has", 1, map_has);
    vm.define_method(proto, "keys", 0, map_keys);
    vm.define_method(proto, "set", 2, map_set);
    vm.define_getter(proto, "size", map_size, None);
    vm.define_method(proto, "values", 0, map_values);
    let it_key = PropertyKey::Symbol(vm.symbols.iterator.clone());
    vm.define_value(proto, it_key, Value::Object(entries), attrs::WC);
    to_string_tag(vm, proto, "Map");

    let ip = vm.intrinsics().iterator_prototype;
    let mip = vm.new_object_with(Some(ip), ObjectKind::Ordinary);
    vm.define_method(mip, "next", 0, map_iter_next);
    to_string_tag(vm, mip, "Map Iterator");
    vm.intrinsics_mut()
        .extra
        .insert("MapIteratorPrototype", mip);
}

/// Map ( [ iterable ] ) ([§24.1.1.1](https://tc39.es/ecma262/#sec-map-iterable)).
fn map_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    keyed_ctor(vm, c, Coll::Map)
}

fn keyed_ctor(vm: &mut Vm, c: &CallCtx<'_>, k: Coll) -> JsResult<Value> {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error(&format!("Constructor {} requires 'new'", k.name())));
    };
    let proto = match k {
        Coll::Map => vm.get_prototype_from_constructor(nt, |i| i.map_prototype)?,
        Coll::Set => vm.get_prototype_from_constructor(nt, |i| i.set_prototype)?,
        Coll::WeakMap => vm.get_prototype_from_constructor(nt, |i| i.weakmap_prototype)?,
        Coll::WeakSet => vm.get_prototype_from_constructor(nt, |i| i.weakset_prototype)?,
    };
    let o = new_coll(vm, proto, k);
    let ov = Value::Object(o);
    let iterable = c.arg(0);
    if iterable.is_nullish() {
        return Ok(ov);
    }
    let adder_name = match k {
        Coll::Map | Coll::WeakMap => "set",
        Coll::Set | Coll::WeakSet => "add",
    };
    let adder = vm.get(o, &PropertyKey::from_static(adder_name), &ov)?;
    if !vm.is_callable(&adder) {
        return Err(vm.type_error(&format!(
            "'{adder_name}' returned for property is not a function"
        )));
    }
    vm.root(&adder);
    let (it, next) = vm.get_iterator(&iterable)?;
    vm.root(&it);
    vm.root(&next);
    let pairs = matches!(k, Coll::Map | Coll::WeakMap);
    loop {
        let Some(item) = vm.iterator_step_value(&it, &next)? else {
            return Ok(ov);
        };
        vm.root(&item);
        let r = if pairs {
            add_entry(vm, &ov, &adder, &item)
        } else {
            vm.call(&adder, ov.clone(), &[item]).map(|_| ())
        };
        if let Err(e) = r {
            return Err(close_with(vm, &it, e));
        }
    }
}

/// One step of AddEntriesFromIterable ([§24.1.1.2](https://tc39.es/ecma262/#sec-add-entries-from-iterable)).
fn add_entry(vm: &mut Vm, target: &Value, adder: &Value, item: &Value) -> JsResult<()> {
    let Value::Object(io) = item else {
        return Err(vm.type_error("Iterator value is not an entry object"));
    };
    let k = vm.get(*io, &PropertyKey::from_u64(0), item)?;
    vm.root(&k);
    let v = vm.get(*io, &PropertyKey::from_u64(1), item)?;
    vm.root(&v);
    vm.call(adder, target.clone(), &[k, v])?;
    Ok(())
}

/// Map.groupBy ([§24.1.2.1](https://tc39.es/ecma262/#sec-map.groupby)).
fn map_group_by(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let groups = crate::object::group_by_impl(vm, &c.arg(0), &c.arg(1), false)?;
    let proto = vm.intrinsics().map_prototype;
    let m = new_coll(vm, proto, Coll::Map);
    for (k, list) in groups {
        let arr = vm.new_array(list);
        if let Some(d) = data_mut(vm, m, Coll::Map) {
            d.set(k, Value::Object(arr));
        }
    }
    Ok(Value::Object(m))
}

fn map_clear(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::Map, "clear")?;
    if let Some(d) = data_mut(vm, o, Coll::Map) {
        d.clear();
    }
    Ok(Value::Undefined)
}

fn map_delete(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::Map, "delete")?;
    let k = c.arg(0);
    Ok(Value::Bool(
        data_mut(vm, o, Coll::Map).is_some_and(|d| d.delete(&k)),
    ))
}

fn map_get(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::Map, "get")?;
    let k = c.arg(0);
    Ok(data(vm, o, Coll::Map)
        .and_then(|d| d.get(&k).cloned())
        .unwrap_or_default())
}

fn map_has(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::Map, "has")?;
    let k = c.arg(0);
    Ok(Value::Bool(
        data(vm, o, Coll::Map).is_some_and(|d| d.has(&k)),
    ))
}

fn map_set(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::Map, "set")?;
    let (k, v) = (canon(c.arg(0)), c.arg(1));
    if let Some(d) = data_mut(vm, o, Coll::Map) {
        d.set(k, v);
    }
    Ok(c.this.clone())
}

/// Map.prototype.getOrInsert (upsert).
fn map_get_or_insert(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::Map, "getOrInsert")?;
    get_or_insert(vm, o, Coll::Map, canon(c.arg(0)), c.arg(1))
}

fn get_or_insert(vm: &mut Vm, o: ObjRef, k: Coll, key: Value, value: Value) -> JsResult<Value> {
    let Some(d) = data_mut(vm, o, k) else {
        return Ok(Value::Undefined);
    };
    if let Some(v) = d.get(&key) {
        return Ok(v.clone());
    }
    d.set(key, value.clone());
    Ok(value)
}

/// Map.prototype.getOrInsertComputed (upsert).
fn map_get_or_insert_computed(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::Map, "getOrInsertComputed")?;
    let cb = c.arg(1);
    crate::util::require_callable(vm, &cb, "callbackfn")?;
    get_or_insert_computed(vm, o, Coll::Map, canon(c.arg(0)), &cb)
}

fn get_or_insert_computed(
    vm: &mut Vm,
    o: ObjRef,
    k: Coll,
    key: Value,
    cb: &Value,
) -> JsResult<Value> {
    if let Some(v) = data(vm, o, k).and_then(|d| d.get(&key).cloned()) {
        return Ok(v);
    }
    let value = vm.call(cb, Value::Undefined, std::slice::from_ref(&key))?;
    if let Some(d) = data_mut(vm, o, k) {
        d.set(key, value.clone());
    }
    Ok(value)
}

fn map_size(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::Map, "size")?;
    Ok(Value::Number(
        data(vm, o, Coll::Map).map_or(0, |d| d.size) as f64
    ))
}

/// Map.prototype.forEach ([§24.1.3.5](https://tc39.es/ecma262/#sec-map.prototype.foreach)):
/// visits entries added during iteration and skips deleted ones.
fn map_for_each(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    coll_for_each(vm, c, Coll::Map)
}

fn coll_for_each(vm: &mut Vm, c: &CallCtx<'_>, k: Coll) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, k, "forEach")?;
    let cb = c.arg(0);
    crate::util::require_callable(vm, &cb, "callbackfn")?;
    let this_arg = c.arg(1);
    let mut i = 0;
    loop {
        match entry_at(vm, o, k, i) {
            None => break,
            Some(None) => vm.tick(1)?,
            Some(Some((key, value))) => {
                let args = if k == Coll::Map {
                    [value, key, c.this.clone()]
                } else {
                    [key.clone(), key, c.this.clone()]
                };
                vm.call(&cb, this_arg.clone(), &args)?;
            }
        }
        i += 1;
    }
    Ok(Value::Undefined)
}

fn create_coll_iterator(
    vm: &mut Vm,
    this: &Value,
    k: Coll,
    kind: u8,
    method: &str,
) -> JsResult<Value> {
    let o = this_coll(vm, this, k, method)?;
    let (tag, pname) = if k == Coll::Map {
        (MAP_ITER, "MapIteratorPrototype")
    } else {
        (SET_ITER, "SetIteratorPrototype")
    };
    let p = vm
        .intrinsic(pname)
        .unwrap_or(vm.intrinsics().iterator_prototype);
    let slots = vm.slot_values([
        Value::Object(o),
        Value::Number(0.0),
        Value::Number(f64::from(kind)),
    ]);
    let it = vm.alloc(JsObject::new(Some(p), ObjectKind::Slots(tag, slots)));
    Ok(Value::Object(it))
}

fn map_entries(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    create_coll_iterator(vm, &c.this, Coll::Map, 2, "entries")
}

fn map_keys(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    create_coll_iterator(vm, &c.this, Coll::Map, 0, "keys")
}

fn map_values(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    create_coll_iterator(vm, &c.this, Coll::Map, 1, "values")
}

fn map_iter_next(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    coll_iter_next(vm, c, Coll::Map)
}

/// %MapIteratorPrototype%.next / %SetIteratorPrototype%.next
/// ([§24.1.5.2.1](https://tc39.es/ecma262/#sec-%mapiteratorprototype%.next)).
fn coll_iter_next(vm: &mut Vm, c: &CallCtx<'_>, k: Coll) -> JsResult<Value> {
    let tag = if k == Coll::Map { MAP_ITER } else { SET_ITER };
    let state = c
        .this
        .as_object()
        .and_then(|o| match &vm.obj_for_kind(o).kind {
            ObjectKind::Slots(t, s) if *t == tag && s.len() == 3 => {
                Some((o, s[0].clone(), s[1].clone(), s[2].clone()))
            }
            _ => None,
        });
    let Some((it, target, index, kind)) = state else {
        let name = if k == Coll::Map { "Map" } else { "Set" };
        return Err(vm.type_error(&format!(
            "%{name}IteratorPrototype%.next called on incompatible receiver"
        )));
    };
    let Value::Object(t) = target else {
        return Ok(vm.create_iter_result(Value::Undefined, true));
    };
    let mut i = match index {
        Value::Number(n) => n as usize,
        _ => 0,
    };
    let kind = match kind {
        Value::Number(n) => n as u8,
        _ => 1,
    };
    loop {
        match entry_at(vm, t, k, i) {
            None => {
                if let ObjectKind::Slots(_, s) = &mut vm.obj_mut(it).kind {
                    s[0] = Value::Undefined;
                }
                return Ok(vm.create_iter_result(Value::Undefined, true));
            }
            Some(None) => {
                i += 1;
                vm.tick(1)?;
            }
            Some(Some((key, value))) => {
                if let ObjectKind::Slots(_, s) = &mut vm.obj_mut(it).kind {
                    s[1] = Value::Number((i + 1) as f64);
                }
                let value = if k == Coll::Set { key.clone() } else { value };
                let r = match kind {
                    0 => key,
                    1 => value,
                    _ => Value::Object(vm.new_array(vec![key, value])),
                };
                return Ok(vm.create_iter_result(r, false));
            }
        }
    }
}

// ------------------------------------------------------------------ Set

fn init_set(vm: &mut Vm) {
    let proto = vm.new_object();
    let ctor = make_ctor(vm, "Set", 0, set_ctor, proto);
    vm.intrinsics_mut().set_prototype = proto;
    species_getter(vm, ctor);
    vm.define_method(proto, "add", 1, set_add);
    vm.define_method(proto, "clear", 0, set_clear);
    vm.define_method(proto, "delete", 1, set_delete);
    vm.define_method(proto, "difference", 1, set_difference);
    vm.define_method(proto, "entries", 0, set_entries);
    vm.define_method(proto, "forEach", 1, set_for_each);
    vm.define_method(proto, "has", 1, set_has);
    vm.define_method(proto, "intersection", 1, set_intersection);
    vm.define_method(proto, "isDisjointFrom", 1, set_is_disjoint_from);
    vm.define_method(proto, "isSubsetOf", 1, set_is_subset_of);
    vm.define_method(proto, "isSupersetOf", 1, set_is_superset_of);
    vm.define_getter(proto, "size", set_size, None);
    vm.define_method(proto, "symmetricDifference", 1, set_symmetric_difference);
    vm.define_method(proto, "union", 1, set_union);
    let values = vm.define_method(proto, "values", 0, set_values);
    vm.define_value(proto, "keys", Value::Object(values), attrs::WC);
    let it_key = PropertyKey::Symbol(vm.symbols.iterator.clone());
    vm.define_value(proto, it_key, Value::Object(values), attrs::WC);
    to_string_tag(vm, proto, "Set");

    let ip = vm.intrinsics().iterator_prototype;
    let sip = vm.new_object_with(Some(ip), ObjectKind::Ordinary);
    vm.define_method(sip, "next", 0, set_iter_next);
    to_string_tag(vm, sip, "Set Iterator");
    vm.intrinsics_mut()
        .extra
        .insert("SetIteratorPrototype", sip);
}

/// Set ( [ iterable ] ) ([§24.2.2.1](https://tc39.es/ecma262/#sec-set-iterable)).
fn set_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    keyed_ctor(vm, c, Coll::Set)
}

fn set_add(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::Set, "add")?;
    let v = canon(c.arg(0));
    if let Some(d) = data_mut(vm, o, Coll::Set)
        && !d.has(&v)
    {
        d.set(v, Value::Undefined);
    }
    Ok(c.this.clone())
}

fn set_clear(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::Set, "clear")?;
    if let Some(d) = data_mut(vm, o, Coll::Set) {
        d.clear();
    }
    Ok(Value::Undefined)
}

fn set_delete(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::Set, "delete")?;
    let k = c.arg(0);
    Ok(Value::Bool(
        data_mut(vm, o, Coll::Set).is_some_and(|d| d.delete(&k)),
    ))
}

fn set_has(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::Set, "has")?;
    let k = c.arg(0);
    Ok(Value::Bool(
        data(vm, o, Coll::Set).is_some_and(|d| d.has(&k)),
    ))
}

fn set_size(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::Set, "size")?;
    Ok(Value::Number(
        data(vm, o, Coll::Set).map_or(0, |d| d.size) as f64
    ))
}

fn set_for_each(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    coll_for_each(vm, c, Coll::Set)
}

fn set_entries(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    create_coll_iterator(vm, &c.this, Coll::Set, 2, "entries")
}

fn set_values(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    create_coll_iterator(vm, &c.this, Coll::Set, 1, "values")
}

fn set_iter_next(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    coll_iter_next(vm, c, Coll::Set)
}

/// A Set Record ([§24.2.1.2](https://tc39.es/ecma262/#sec-set-records)).
struct SetRecord {
    set: Value,
    size: f64,
    has: Value,
    keys: Value,
}

/// GetSetRecord ([§24.2.1.3](https://tc39.es/ecma262/#sec-getsetrecord)).
fn get_set_record(vm: &mut Vm, obj: &Value) -> JsResult<SetRecord> {
    let Value::Object(o) = obj else {
        return Err(vm.type_error("set-like argument is not an object"));
    };
    let raw = vm.get(*o, &PropertyKey::from_static("size"), obj)?;
    let num = vm.to_number(&raw)?;
    if num.is_nan() {
        return Err(vm.type_error("set-like 'size' is NaN"));
    }
    let size = vm.to_integer_or_infinity(&Value::Number(num))?;
    if size < 0.0 {
        return Err(vm.range_error("set-like 'size' is negative"));
    }
    let has = vm.get(*o, &PropertyKey::from_static("has"), obj)?;
    if !vm.is_callable(&has) {
        return Err(vm.type_error("set-like 'has' is not a function"));
    }
    vm.root(&has);
    let keys = vm.get(*o, &PropertyKey::from_static("keys"), obj)?;
    if !vm.is_callable(&keys) {
        return Err(vm.type_error("set-like 'keys' is not a function"));
    }
    vm.root(&keys);
    Ok(SetRecord {
        set: obj.clone(),
        size,
        has,
        keys,
    })
}

/// GetIteratorFromMethod(setRec.[[SetObject]], setRec.[[Keys]]).
fn keys_iter(vm: &mut Vm, rec: &SetRecord) -> JsResult<(Value, Value)> {
    let (it, next) = vm.get_iterator_from_method(&rec.set, &rec.keys)?;
    vm.root(&it);
    vm.root(&next);
    Ok((it, next))
}

fn set_live_size(vm: &Vm, o: ObjRef) -> usize {
    data(vm, o, Coll::Set).map_or(0, |d| d.size)
}

/// A compact copy of the elements of a Set.
fn copy_set_data(vm: &Vm, o: ObjRef) -> MapData {
    let mut d = MapData::default();
    if let Some(src) = data(vm, o, Coll::Set) {
        for (k, _) in src.entries.iter().flatten() {
            d.set(k.clone(), Value::Undefined);
        }
    }
    d
}

fn new_set_from(vm: &mut Vm, d: MapData) -> ObjRef {
    let proto = vm.intrinsics().set_prototype;
    vm.alloc(JsObject::new(Some(proto), ObjectKind::Set(Box::new(d))))
}

fn call_has(vm: &mut Vm, rec: &SetRecord, e: Value) -> JsResult<bool> {
    let r = vm.call(&rec.has, rec.set.clone(), &[e])?;
    Ok(r.to_boolean())
}

/// Set.prototype.union ([§24.2.4.19](https://tc39.es/ecma262/#sec-set.prototype.union)).
fn set_union(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::Set, "union")?;
    let rec = get_set_record(vm, &c.arg(0))?;
    let (it, next) = keys_iter(vm, &rec)?;
    let copy = copy_set_data(vm, o);
    let r = new_set_from(vm, copy);
    while let Some(v) = vm.iterator_step_value(&it, &next)? {
        let v = canon(v);
        if let Some(d) = data_mut(vm, r, Coll::Set)
            && !d.has(&v)
        {
            d.set(v, Value::Undefined);
        }
    }
    Ok(Value::Object(r))
}

/// Set.prototype.intersection ([§24.2.4.9](https://tc39.es/ecma262/#sec-set.prototype.intersection)).
fn set_intersection(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::Set, "intersection")?;
    let rec = get_set_record(vm, &c.arg(0))?;
    // The result is built in place inside a fresh Set so its elements stay
    // reachable while user code runs.
    let r = new_set_from(vm, MapData::default());
    if (set_live_size(vm, o) as f64) <= rec.size {
        let mut i = 0;
        while let Some(e) = entry_at(vm, o, Coll::Set, i) {
            i += 1;
            let Some((e, _)) = e else { continue };
            if call_has(vm, &rec, e.clone())?
                && let Some(d) = data_mut(vm, r, Coll::Set)
                && !d.has(&e)
            {
                d.set(e, Value::Undefined);
            }
        }
    } else {
        let (it, next) = keys_iter(vm, &rec)?;
        while let Some(v) = vm.iterator_step_value(&it, &next)? {
            let v = canon(v);
            let in_this = data(vm, o, Coll::Set).is_some_and(|d| d.has(&v));
            if in_this
                && let Some(d) = data_mut(vm, r, Coll::Set)
                && !d.has(&v)
            {
                d.set(v, Value::Undefined);
            }
        }
    }
    Ok(Value::Object(r))
}

/// Set.prototype.difference ([§24.2.4.5](https://tc39.es/ecma262/#sec-set.prototype.difference)).
fn set_difference(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::Set, "difference")?;
    let rec = get_set_record(vm, &c.arg(0))?;
    let copy = copy_set_data(vm, o);
    let r = new_set_from(vm, copy);
    if (set_live_size(vm, o) as f64) <= rec.size {
        let len = data(vm, r, Coll::Set).map_or(0, |d| d.entries.len());
        for i in 0..len {
            let Some(Some((e, _))) = entry_at(vm, r, Coll::Set, i) else {
                continue;
            };
            if call_has(vm, &rec, e.clone())?
                && let Some(d) = data_mut(vm, r, Coll::Set)
            {
                d.delete(&e);
            }
        }
    } else {
        let (it, next) = keys_iter(vm, &rec)?;
        while let Some(v) = vm.iterator_step_value(&it, &next)? {
            if let Some(d) = data_mut(vm, r, Coll::Set) {
                d.delete(&v);
            }
        }
    }
    // Compact the result so its iteration order has no holes.
    let compact = copy_set_data(vm, r);
    Ok(Value::Object(new_set_from(vm, compact)))
}

/// Set.prototype.symmetricDifference ([§24.2.4.16](https://tc39.es/ecma262/#sec-set.prototype.symmetricdifference)).
fn set_symmetric_difference(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::Set, "symmetricDifference")?;
    let rec = get_set_record(vm, &c.arg(0))?;
    let (it, next) = keys_iter(vm, &rec)?;
    let copy = copy_set_data(vm, o);
    let r = new_set_from(vm, copy);
    while let Some(v) = vm.iterator_step_value(&it, &next)? {
        let v = canon(v);
        let in_this = data(vm, o, Coll::Set).is_some_and(|d| d.has(&v));
        if let Some(d) = data_mut(vm, r, Coll::Set) {
            let already = d.has(&v);
            if in_this {
                if already {
                    d.delete(&v);
                }
            } else if !already {
                d.set(v, Value::Undefined);
            }
        }
    }
    let compact = copy_set_data(vm, r);
    Ok(Value::Object(new_set_from(vm, compact)))
}

/// Set.prototype.isSubsetOf ([§24.2.4.11](https://tc39.es/ecma262/#sec-set.prototype.issubsetof)).
fn set_is_subset_of(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::Set, "isSubsetOf")?;
    let rec = get_set_record(vm, &c.arg(0))?;
    if (set_live_size(vm, o) as f64) > rec.size {
        return Ok(Value::Bool(false));
    }
    let mut i = 0;
    while let Some(e) = entry_at(vm, o, Coll::Set, i) {
        i += 1;
        let Some((e, _)) = e else { continue };
        if !call_has(vm, &rec, e)? {
            return Ok(Value::Bool(false));
        }
    }
    Ok(Value::Bool(true))
}

/// Set.prototype.isSupersetOf ([§24.2.4.12](https://tc39.es/ecma262/#sec-set.prototype.issupersetof)).
fn set_is_superset_of(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::Set, "isSupersetOf")?;
    let rec = get_set_record(vm, &c.arg(0))?;
    if (set_live_size(vm, o) as f64) < rec.size {
        return Ok(Value::Bool(false));
    }
    let (it, next) = keys_iter(vm, &rec)?;
    while let Some(v) = vm.iterator_step_value(&it, &next)? {
        if !data(vm, o, Coll::Set).is_some_and(|d| d.has(&v)) {
            vm.iterator_close(&it)?;
            return Ok(Value::Bool(false));
        }
    }
    Ok(Value::Bool(true))
}

/// Set.prototype.isDisjointFrom ([§24.2.4.10](https://tc39.es/ecma262/#sec-set.prototype.isdisjointfrom)).
fn set_is_disjoint_from(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::Set, "isDisjointFrom")?;
    let rec = get_set_record(vm, &c.arg(0))?;
    if (set_live_size(vm, o) as f64) <= rec.size {
        let mut i = 0;
        while let Some(e) = entry_at(vm, o, Coll::Set, i) {
            i += 1;
            let Some((e, _)) = e else { continue };
            if call_has(vm, &rec, e)? {
                return Ok(Value::Bool(false));
            }
        }
    } else {
        let (it, next) = keys_iter(vm, &rec)?;
        while let Some(v) = vm.iterator_step_value(&it, &next)? {
            if data(vm, o, Coll::Set).is_some_and(|d| d.has(&v)) {
                vm.iterator_close(&it)?;
                return Ok(Value::Bool(false));
            }
        }
    }
    Ok(Value::Bool(true))
}

// -------------------------------------------------------------- WeakMap

fn init_weakmap(vm: &mut Vm) {
    let proto = vm.new_object();
    make_ctor(vm, "WeakMap", 0, weakmap_ctor, proto);
    vm.intrinsics_mut().weakmap_prototype = proto;
    vm.define_method(proto, "delete", 1, weakmap_delete);
    vm.define_method(proto, "get", 1, weakmap_get);
    vm.define_method(proto, "getOrInsert", 2, weakmap_get_or_insert);
    vm.define_method(
        proto,
        "getOrInsertComputed",
        2,
        weakmap_get_or_insert_computed,
    );
    vm.define_method(proto, "has", 1, weakmap_has);
    vm.define_method(proto, "set", 2, weakmap_set);
    to_string_tag(vm, proto, "WeakMap");
}

/// WeakMap ( [ iterable ] ) ([§24.3.1.1](https://tc39.es/ecma262/#sec-weakmap-iterable)).
fn weakmap_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    keyed_ctor(vm, c, Coll::WeakMap)
}

fn weakmap_delete(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::WeakMap, "delete")?;
    let k = c.arg(0);
    if !can_be_held_weakly(&k) {
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(
        data_mut(vm, o, Coll::WeakMap).is_some_and(|d| d.delete(&k)),
    ))
}

fn weakmap_get(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::WeakMap, "get")?;
    let k = c.arg(0);
    if !can_be_held_weakly(&k) {
        return Ok(Value::Undefined);
    }
    Ok(data(vm, o, Coll::WeakMap)
        .and_then(|d| d.get(&k).cloned())
        .unwrap_or_default())
}

fn weakmap_has(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::WeakMap, "has")?;
    let k = c.arg(0);
    if !can_be_held_weakly(&k) {
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(
        data(vm, o, Coll::WeakMap).is_some_and(|d| d.has(&k)),
    ))
}

fn weakmap_set(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::WeakMap, "set")?;
    let k = c.arg(0);
    if !can_be_held_weakly(&k) {
        return Err(vm.type_error("Invalid value used as weak map key"));
    }
    let v = c.arg(1);
    if let Some(d) = data_mut(vm, o, Coll::WeakMap) {
        d.set(k, v);
    }
    Ok(c.this.clone())
}

fn weakmap_get_or_insert(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::WeakMap, "getOrInsert")?;
    let k = c.arg(0);
    if !can_be_held_weakly(&k) {
        return Err(vm.type_error("Invalid value used as weak map key"));
    }
    get_or_insert(vm, o, Coll::WeakMap, k, c.arg(1))
}

fn weakmap_get_or_insert_computed(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::WeakMap, "getOrInsertComputed")?;
    let cb = c.arg(1);
    crate::util::require_callable(vm, &cb, "callbackfn")?;
    let k = c.arg(0);
    if !can_be_held_weakly(&k) {
        return Err(vm.type_error("Invalid value used as weak map key"));
    }
    get_or_insert_computed(vm, o, Coll::WeakMap, k, &cb)
}

// -------------------------------------------------------------- WeakSet

fn init_weakset(vm: &mut Vm) {
    let proto = vm.new_object();
    make_ctor(vm, "WeakSet", 0, weakset_ctor, proto);
    vm.intrinsics_mut().weakset_prototype = proto;
    vm.define_method(proto, "add", 1, weakset_add);
    vm.define_method(proto, "delete", 1, weakset_delete);
    vm.define_method(proto, "has", 1, weakset_has);
    to_string_tag(vm, proto, "WeakSet");
}

/// WeakSet ( [ iterable ] ) ([§24.4.1.1](https://tc39.es/ecma262/#sec-weakset-iterable)).
fn weakset_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    keyed_ctor(vm, c, Coll::WeakSet)
}

fn weakset_add(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::WeakSet, "add")?;
    let k = c.arg(0);
    if !can_be_held_weakly(&k) {
        return Err(vm.type_error("Invalid value used in weak set"));
    }
    if let Some(d) = data_mut(vm, o, Coll::WeakSet)
        && !d.has(&k)
    {
        d.set(k, Value::Undefined);
    }
    Ok(c.this.clone())
}

fn weakset_delete(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::WeakSet, "delete")?;
    let k = c.arg(0);
    if !can_be_held_weakly(&k) {
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(
        data_mut(vm, o, Coll::WeakSet).is_some_and(|d| d.delete(&k)),
    ))
}

fn weakset_has(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_coll(vm, &c.this, Coll::WeakSet, "has")?;
    let k = c.arg(0);
    if !can_be_held_weakly(&k) {
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(
        data(vm, o, Coll::WeakSet).is_some_and(|d| d.has(&k)),
    ))
}

// -------------------------------------------------------------- WeakRef

fn init_weakref(vm: &mut Vm) {
    let proto = vm.new_object();
    make_ctor(vm, "WeakRef", 1, weakref_ctor, proto);
    vm.intrinsics_mut().extra.insert("WeakRefPrototype", proto);
    vm.define_method(proto, "deref", 0, weakref_deref);
    to_string_tag(vm, proto, "WeakRef");
}

/// WeakRef ( target ) ([§26.1.1.1](https://tc39.es/ecma262/#sec-weak-ref-target)).
fn weakref_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("Constructor WeakRef requires 'new'"));
    };
    let target = c.arg(0);
    if !can_be_held_weakly(&target) {
        return Err(vm.type_error("WeakRef: invalid target"));
    }
    let proto = vm.get_prototype_from_constructor_named(nt, "WeakRefPrototype")?;
    vm.keep_during_job(&target);
    Ok(Value::Object(vm.alloc(JsObject::new(
        Some(proto),
        ObjectKind::WeakRef(Box::new(target)),
    ))))
}

/// WeakRef.prototype.deref ([§26.1.3.2](https://tc39.es/ecma262/#sec-weak-ref.prototype.deref)).
fn weakref_deref(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if let Value::Object(o) = &c.this
        && let ObjectKind::WeakRef(t) = &vm.obj_for_kind(*o).kind
    {
        let t = (**t).clone();
        vm.keep_during_job(&t);
        return Ok(t);
    }
    Err(vm.type_error("WeakRef.prototype.deref called on incompatible receiver"))
}

// ------------------------------------------------- FinalizationRegistry

fn init_finalization_registry(vm: &mut Vm) {
    let proto = vm.new_object();
    make_ctor(vm, "FinalizationRegistry", 1, fr_ctor, proto);
    vm.intrinsics_mut()
        .extra
        .insert("FinalizationRegistryPrototype", proto);
    vm.define_method(proto, "register", 2, fr_register);
    vm.define_method(proto, "unregister", 1, fr_unregister);
    to_string_tag(vm, proto, "FinalizationRegistry");
}

/// FinalizationRegistry ( cleanupCallback ) ([§26.2.1.1](https://tc39.es/ecma262/#sec-finalization-registry-cleanup-callback)).
fn fr_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("Constructor FinalizationRegistry requires 'new'"));
    };
    let cb = c.arg(0);
    crate::util::require_callable(vm, &cb, "cleanupCallback")?;
    let proto = vm.get_prototype_from_constructor_named(nt, "FinalizationRegistryPrototype")?;
    Ok(Value::Object(vm.alloc(JsObject::new(
        Some(proto),
        ObjectKind::FinalizationRegistry(Box::new(FinalizationCells {
            callback: cb,
            cells: Vec::new(),
            scheduled: false,
        })),
    ))))
}

fn this_fr(vm: &mut Vm, this: &Value, method: &str) -> JsResult<ObjRef> {
    if let Value::Object(o) = this
        && matches!(
            vm.obj_for_kind(*o).kind,
            ObjectKind::FinalizationRegistry(..)
        )
    {
        return Ok(*o);
    }
    Err(vm.type_error(&format!(
        "FinalizationRegistry.prototype.{method} called on incompatible receiver"
    )))
}

/// FinalizationRegistry.prototype.register ([§26.2.3.2](https://tc39.es/ecma262/#sec-finalization-registry.prototype.register)).
fn fr_register(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_fr(vm, &c.this, "register")?;
    let (target, held, token) = (c.arg(0), c.arg(1), c.arg(2));
    if !can_be_held_weakly(&target) {
        return Err(vm.type_error("FinalizationRegistry.prototype.register: invalid target"));
    }
    if oxide_js_vm::conv::same_value(&target, &held) {
        return Err(vm.type_error(
            "FinalizationRegistry.prototype.register: target and holdings must not be same",
        ));
    }
    if !can_be_held_weakly(&token) && !token.is_undefined() {
        return Err(
            vm.type_error("FinalizationRegistry.prototype.register: invalid unregister token")
        );
    }
    if let ObjectKind::FinalizationRegistry(r) = &mut vm.obj_mut(o).kind {
        r.cells.push(FinalizationCell {
            target,
            held,
            token,
        });
    }
    Ok(Value::Undefined)
}

/// FinalizationRegistry.prototype.unregister ([§26.2.3.3](https://tc39.es/ecma262/#sec-finalization-registry.prototype.unregister)).
fn fr_unregister(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_fr(vm, &c.this, "unregister")?;
    let token = c.arg(0);
    if !can_be_held_weakly(&token) {
        return Err(
            vm.type_error("FinalizationRegistry.prototype.unregister: invalid unregister token")
        );
    }
    let mut removed = false;
    if let ObjectKind::FinalizationRegistry(r) = &mut vm.obj_mut(o).kind {
        r.cells.retain(|c| {
            let m = oxide_js_vm::conv::same_value(&c.token, &token);
            removed |= m;
            !m
        });
    }
    Ok(Value::Bool(removed))
}
