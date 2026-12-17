//! Object constructor and prototype ([§20.1](https://tc39.es/ecma262/#sec-object-objects)).

use oxide_js_vm::shape::attrs;
use oxide_js_vm::{
    CallCtx, JsResult, ObjRef, ObjectKind, PropertyDescriptor, PropertyKey, Throw, Value, Vm,
};

use crate::util::{define_global, list_from_array_like};

pub(crate) fn init(vm: &mut Vm) {
    let proto = vm.intrinsics().object_prototype;
    let ctor = vm.new_native("Object", 1, object_ctor, true);
    vm.define_value(ctor, "prototype", Value::Object(proto), 0);
    vm.define_value(proto, "constructor", Value::Object(ctor), attrs::WC);
    define_global(vm, "Object", Value::Object(ctor));
    vm.intrinsics_mut().object = ctor;

    vm.define_method(ctor, "assign", 2, assign);
    vm.define_method(ctor, "create", 2, create);
    vm.define_method(ctor, "defineProperty", 3, define_property);
    vm.define_method(ctor, "defineProperties", 2, define_properties);
    vm.define_method(ctor, "entries", 1, |vm, c| enum_own(vm, c, 2));
    vm.define_method(ctor, "freeze", 1, |vm, c| set_integrity(vm, c, true));
    vm.define_method(ctor, "fromEntries", 1, from_entries);
    vm.define_method(
        ctor,
        "getOwnPropertyDescriptor",
        2,
        get_own_property_descriptor,
    );
    vm.define_method(
        ctor,
        "getOwnPropertyDescriptors",
        1,
        get_own_property_descriptors,
    );
    vm.define_method(ctor, "getOwnPropertyNames", 1, |vm, c| {
        own_keys_of(vm, c, false)
    });
    vm.define_method(ctor, "getOwnPropertySymbols", 1, |vm, c| {
        own_keys_of(vm, c, true)
    });
    vm.define_method(ctor, "getPrototypeOf", 1, get_prototype_of);
    vm.define_method(ctor, "groupBy", 2, group_by);
    vm.define_method(ctor, "hasOwn", 2, has_own);
    let is = vm.define_method(ctor, "is", 2, |_, c| {
        Ok(Value::Bool(oxide_js_vm::conv::same_value(
            &c.arg(0),
            &c.arg(1),
        )))
    });
    vm.set_native_special(
        is,
        oxide_js_vm::object::NativeSpecial::Pure(oxide_js_vm::object::PureNative::ObjectIs),
    );
    vm.define_method(ctor, "isExtensible", 1, |vm, c| match c.arg(0) {
        Value::Object(o) => Ok(Value::Bool(vm.is_extensible(o)?)),
        _ => Ok(Value::Bool(false)),
    });
    vm.define_method(ctor, "isFrozen", 1, |vm, c| test_integrity(vm, c, true));
    vm.define_method(ctor, "isSealed", 1, |vm, c| test_integrity(vm, c, false));
    vm.define_method(ctor, "keys", 1, |vm, c| enum_own(vm, c, 0));
    vm.define_method(ctor, "preventExtensions", 1, |vm, c| {
        if let Value::Object(o) = c.arg(0)
            && !vm.prevent_extensions(o)?
        {
            return Err(vm.type_error("Cannot prevent extensions"));
        }
        Ok(c.arg(0))
    });
    vm.define_method(ctor, "seal", 1, |vm, c| set_integrity(vm, c, false));
    vm.define_method(ctor, "setPrototypeOf", 2, set_prototype_of);
    vm.define_method(ctor, "values", 1, |vm, c| enum_own(vm, c, 1));

    let has_own = vm.define_method(proto, "hasOwnProperty", 1, |vm, c| {
        let k = vm.to_property_key(&c.arg(0))?;
        let o = vm.to_object(&c.this)?;
        has_own_property(vm, o, &k)
    });
    vm.set_native_special(has_own, oxide_js_vm::object::NativeSpecial::HasOwnProperty);
    vm.define_method(proto, "isPrototypeOf", 1, |vm, c| {
        let Value::Object(mut v) = c.arg(0) else {
            return Ok(Value::Bool(false));
        };
        let o = vm.to_object(&c.this)?;
        loop {
            match vm.get_prototype_of(v)? {
                None => return Ok(Value::Bool(false)),
                Some(p) if p == o => return Ok(Value::Bool(true)),
                Some(p) => v = p,
            }
        }
    });
    vm.define_method(proto, "propertyIsEnumerable", 1, |vm, c| {
        let k = vm.to_property_key(&c.arg(0))?;
        let o = vm.to_object(&c.this)?;
        Ok(Value::Bool(own_enumerable(vm, o, &k)?))
    });
    vm.define_method(proto, "toLocaleString", 0, |vm, c| {
        crate::util::invoke(vm, &c.this, "toString", &[])
    });
    let ts = vm.define_method(proto, "toString", 0, object_to_string);
    vm.intrinsics_mut()
        .extra
        .insert("Object.prototype.toString", ts);
    vm.define_method(proto, "valueOf", 0, |vm, c| {
        Ok(Value::Object(vm.to_object(&c.this)?))
    });
    vm.define_getter(proto, "__proto__", proto_get, Some(proto_set));
    vm.define_method(proto, "__defineGetter__", 2, |vm, c| {
        define_legacy(vm, c, true)
    });
    vm.define_method(proto, "__defineSetter__", 2, |vm, c| {
        define_legacy(vm, c, false)
    });
    vm.define_method(proto, "__lookupGetter__", 1, |vm, c| {
        lookup_legacy(vm, c, true)
    });
    vm.define_method(proto, "__lookupSetter__", 1, |vm, c| {
        lookup_legacy(vm, c, false)
    });
}

fn object_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(nt) = c.new_target
        && nt != c.callee
    {
        return Ok(Value::Object(
            vm.ordinary_create_from_constructor(nt, |i| i.object_prototype)?,
        ));
    }
    let v = c.arg(0);
    if v.is_nullish() {
        return Ok(Value::Object(vm.new_object()));
    }
    Ok(Value::Object(vm.to_object(&v)?))
}

fn assign(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let to = vm.to_object(&c.arg(0))?;
    for src in c.args.iter().skip(1) {
        if src.is_nullish() {
            continue;
        }
        let from = vm.to_object(src)?;
        // Into an empty object (`Object.assign({}, o)`, `_extends({}, o)`)
        // from a plain record: the target takes the source's shape and a
        // copy of its slots.
        if vm.clone_plain_into_empty(to, from, false, true) {
            continue;
        }
        if let Some((keys, shape)) = assign_fast_keys(vm, from) {
            // An ordinary object in shaped mode without elements whose own
            // keys are all enumerable strings: they are its shape's enum
            // cache, in the shape's order. While the source keeps that
            // shape (a setter on the target may change it), each key is
            // still there and enumerable, and a data property's value is in
            // the slot the shape gives its position.
            for (pos, k) in keys.iter().enumerate() {
                let Value::String(s) = k else { continue };
                let k = PropertyKey::String(s.clone());
                let v = if vm.obj(from).props.shape() == Some(shape) {
                    match shaped_data_at(vm, from, shape, pos) {
                        Some(v) => v,
                        None => vm.get(from, &k, &Value::Object(from))?,
                    }
                } else {
                    if !own_enumerable(vm, from, &k)? {
                        continue;
                    }
                    vm.get(from, &k, &Value::Object(from))?
                };
                vm.set_prop(to, k, v, true)?;
            }
            continue;
        }
        for k in vm.own_property_keys(from)? {
            if own_enumerable(vm, from, &k)? {
                let v = vm.get(from, &k, &Value::Object(from))?;
                vm.set_prop(to, k, v, true)?;
            }
        }
    }
    Ok(Value::Object(to))
}

fn create(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let proto = match c.arg(0) {
        Value::Object(o) => Some(o),
        Value::Null => None,
        _ => return Err(vm.type_error("Object prototype may only be an Object or null")),
    };
    let o = vm.new_object_with(proto, ObjectKind::Ordinary);
    let props = c.arg(1);
    if !props.is_undefined() {
        object_define_properties(vm, o, &props)?;
    }
    Ok(Value::Object(o))
}

fn define_property(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Value::Object(o) = c.arg(0) else {
        return Err(vm.type_error("Object.defineProperty called on non-object"));
    };
    let k = vm.to_property_key(&c.arg(1))?;
    let d = vm.to_property_descriptor(&c.arg(2))?;
    vm.define_property_or_throw(o, k, d)?;
    Ok(c.arg(0))
}

pub(crate) fn object_define_properties(vm: &mut Vm, o: ObjRef, props: &Value) -> JsResult<()> {
    let p = vm.to_object(props)?;
    let mut descs = Vec::new();
    for k in vm.own_property_keys(p)? {
        if let Some(d) = vm.get_own_property(p, &k)?
            && d.enumerable == Some(true)
        {
            let dv = vm.get(p, &k, &Value::Object(p))?;
            let desc = vm.to_property_descriptor(&dv)?;
            descs.push((k, desc));
        }
    }
    for (k, d) in descs {
        vm.define_property_or_throw(o, k, d)?;
    }
    Ok(())
}

fn define_properties(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Value::Object(o) = c.arg(0) else {
        return Err(vm.type_error("Object.defineProperties called on non-object"));
    };
    object_define_properties(vm, o, &c.arg(1))?;
    Ok(c.arg(0))
}

/// kind: 0 keys, 1 values, 2 entries.
fn enum_own(vm: &mut Vm, c: &CallCtx<'_>, kind: u8) -> JsResult<Value> {
    let o = vm.to_object(&c.arg(0))?;
    if kind == 0
        && let Some(shape) = plain_shape(vm, o)
    {
        // `Object.keys` of a plain object: an Array of its shape's enum
        // cache.
        let keys = vm.shapes.enum_keys(shape);
        return Ok(Value::Object(vm.new_array_from_slice(&keys)));
    }
    let list = enumerable_own_properties(vm, o, kind)?;
    Ok(Value::Object(vm.new_array(list)))
}

/// EnumerableOwnProperties.
pub(crate) fn enumerable_own_properties(vm: &mut Vm, o: ObjRef, kind: u8) -> JsResult<Vec<Value>> {
    if kind == 0
        && let Some(shape) = plain_shape(vm, o)
    {
        // `Object.keys` of a plain object: its shape's enum cache.
        return Ok(vm.shapes.enum_keys(shape).to_vec());
    }
    let mut out = Vec::new();
    for k in vm.own_property_keys(o)? {
        if k.is_symbol() {
            continue;
        }
        if own_enumerable(vm, o, &k)? {
            match kind {
                0 => out.push(k.to_value()),
                _ => {
                    let v = vm.get(o, &k, &Value::Object(o))?;
                    if kind == 1 {
                        out.push(v);
                    } else {
                        let e = vm.new_array(vec![k.to_value(), v]);
                        out.push(Value::Object(e));
                    }
                }
            }
        }
    }
    Ok(out)
}

fn set_integrity(vm: &mut Vm, c: &CallCtx<'_>, frozen: bool) -> JsResult<Value> {
    let Value::Object(o) = c.arg(0) else {
        return Ok(c.arg(0));
    };
    if !set_integrity_level(vm, o, frozen)? {
        return Err(vm.type_error("Cannot freeze or seal object"));
    }
    Ok(c.arg(0))
}

/// SetIntegrityLevel.
pub(crate) fn set_integrity_level(vm: &mut Vm, o: ObjRef, frozen: bool) -> JsResult<bool> {
    if !vm.prevent_extensions(o)? {
        return Ok(false);
    }
    if vm.restrict_plain(o, frozen) {
        return Ok(true);
    }
    let keys = vm.own_property_keys(o)?;
    for k in keys {
        let desc = if frozen {
            match vm.get_own_property(o, &k)? {
                Some(d) if d.is_accessor() => PropertyDescriptor {
                    configurable: Some(false),
                    ..Default::default()
                },
                Some(_) => PropertyDescriptor {
                    configurable: Some(false),
                    writable: Some(false),
                    ..Default::default()
                },
                None => continue,
            }
        } else {
            PropertyDescriptor {
                configurable: Some(false),
                ..Default::default()
            }
        };
        vm.define_property_or_throw(o, k, desc)?;
    }
    Ok(true)
}

fn test_integrity(vm: &mut Vm, c: &CallCtx<'_>, frozen: bool) -> JsResult<Value> {
    let Value::Object(o) = c.arg(0) else {
        return Ok(Value::Bool(true));
    };
    if vm.is_extensible(o)? {
        return Ok(Value::Bool(false));
    }
    for k in vm.own_property_keys(o)? {
        if let Some(d) = vm.get_own_property(o, &k)? {
            if d.configurable == Some(true) {
                return Ok(Value::Bool(false));
            }
            if frozen && d.is_data() && d.writable == Some(true) {
                return Ok(Value::Bool(false));
            }
        }
    }
    Ok(Value::Bool(true))
}

fn from_entries(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let it = c.arg(0);
    crate::util::require_coercible(vm, &it, "Object.fromEntries")?;
    let o = vm.new_object();
    let (iter, next) = vm.get_iterator(&it)?;
    while let Some(entry) = vm.iterator_step_value(&iter, &next)? {
        let r = (|| -> JsResult<()> {
            let Value::Object(_) = entry else {
                return Err(vm.type_error("Iterator value is not an entry object"));
            };
            let k = vm.get_v(&entry, &PropertyKey::Index(0))?;
            let v = vm.get_v(&entry, &PropertyKey::Index(1))?;
            let pk = vm.to_property_key(&k)?;
            vm.create_data_property_or_throw(o, pk, v)
        })();
        if let Err(e) = r {
            if let Throw::Value(v) = &e {
                vm.root(v);
            }
            let _ = vm.iterator_close_quiet(&iter);
            return Err(e);
        }
    }
    Ok(Value::Object(o))
}

fn get_own_property_descriptor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = vm.to_object(&c.arg(0))?;
    let k = vm.to_property_key(&c.arg(1))?;
    match vm.get_own_property(o, &k)? {
        Some(d) => Ok(vm.from_property_descriptor(&d)),
        None => Ok(Value::Undefined),
    }
}

fn get_own_property_descriptors(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = vm.to_object(&c.arg(0))?;
    let r = vm.new_object();
    for k in vm.own_property_keys(o)? {
        if let Some(d) = vm.get_own_property(o, &k)? {
            let dv = vm.from_property_descriptor(&d);
            vm.create_data_property_or_throw(r, k, dv)?;
        }
    }
    Ok(Value::Object(r))
}

fn own_keys_of(vm: &mut Vm, c: &CallCtx<'_>, symbols: bool) -> JsResult<Value> {
    let o = vm.to_object(&c.arg(0))?;
    let keys: Vec<Value> = vm
        .own_property_keys(o)?
        .into_iter()
        .filter(|k| k.is_symbol() == symbols)
        .map(|k| k.to_value())
        .collect();
    Ok(Value::Object(vm.new_array(keys)))
}

fn get_prototype_of(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = vm.to_object(&c.arg(0))?;
    Ok(vm.get_prototype_of(o)?.map_or(Value::Null, Value::Object))
}

fn set_prototype_of(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = c.arg(0);
    crate::util::require_coercible(vm, &o, "Object.setPrototypeOf")?;
    let proto = match c.arg(1) {
        Value::Object(p) => Some(p),
        Value::Null => None,
        _ => return Err(vm.type_error("Object prototype may only be an Object or null")),
    };
    let Value::Object(oo) = o else {
        return Ok(o);
    };
    if !vm.set_prototype_of(oo, proto)? {
        return Err(vm.type_error("Cannot set prototype"));
    }
    Ok(o)
}

fn has_own(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = vm.to_object(&c.arg(0))?;
    let k = vm.to_property_key(&c.arg(1))?;
    has_own_property(vm, o, &k)
}

/// HasOwnProperty, without building a descriptor (or reading the value)
/// for ordinary objects and Arrays.
fn has_own_property(vm: &mut Vm, o: ObjRef, k: &PropertyKey) -> JsResult<Value> {
    if let Some(b) = vm.ordinary_has_own(o, k) {
        return Ok(Value::Bool(b));
    }
    Ok(Value::Bool(vm.get_own_property(o, k)?.is_some()))
}

/// An ordinary object in shaped mode without elements: its shape (whose
/// enum cache then lists its enumerable own keys, in order).
pub(crate) fn plain_shape(vm: &Vm, o: ObjRef) -> Option<oxide_js_vm::shape::ShapeId> {
    if let Some(s) = vm.compact_shape(o) {
        return Some(s);
    }
    let ob = vm.obj(o);
    if !matches!(ob.kind, ObjectKind::Ordinary) || !ob.props.dense().is_some_and(Vec::is_empty) {
        return None;
    }
    ob.props.shape()
}

/// The keys `Object.assign` copies from `o`, from its shape's enum cache,
/// when they are all of its own keys: `o` has a plain shape (see
/// [`plain_shape`]) without symbol and without non-enumerable keys. (The
/// own keys are taken before the first store and each one's enumerability
/// is checked when it is reached: a setter on the target may make a
/// non-enumerable key of the source enumerable, so such a key must be in
/// the list.)
fn assign_fast_keys(
    vm: &Vm,
    o: ObjRef,
) -> Option<(std::rc::Rc<[Value]>, oxide_js_vm::shape::ShapeId)> {
    let shape = plain_shape(vm, o)?;
    let (keys, partial) = vm.shapes.enum_cache(shape);
    (!partial).then(|| (keys.clone(), shape))
}

/// The value of the data property at position `pos` of `shape`, which
/// `o` has (`None` for an accessor).
fn shaped_data_at(
    vm: &Vm,
    o: ObjRef,
    shape: oxide_js_vm::shape::ShapeId,
    pos: usize,
) -> Option<Value> {
    let (_, a) = vm.shapes.shape_props(shape).get(pos)?;
    if a & oxide_js_vm::shape::attrs::ACCESSOR != 0 {
        return None;
    }
    let slot = vm.shapes.shape_slot(shape, pos as u32);
    vm.named_slot_value(o, slot)
}

/// Whether own property `k` exists and is enumerable, without building a
/// descriptor (or reading the value) for ordinary objects and Arrays.
fn own_enumerable(vm: &mut Vm, o: ObjRef, k: &PropertyKey) -> JsResult<bool> {
    if let Some(e) = vm.ordinary_own_enumerable(o, k) {
        return Ok(e);
    }
    Ok(vm
        .get_own_property(o, k)?
        .is_some_and(|d| d.enumerable == Some(true)))
}

/// GroupBy helper: returns (key, values) groups in insertion order.
pub(crate) fn group_by_impl(
    vm: &mut Vm,
    items: &Value,
    cb: &Value,
    property_keys: bool,
) -> JsResult<Vec<(Value, Vec<Value>)>> {
    crate::util::require_coercible(vm, items, "groupBy")?;
    crate::util::require_callable(vm, cb, "callback")?;
    let (it, next) = vm.get_iterator(items)?;
    let mut groups: Vec<(Value, Vec<Value>)> = Vec::new();
    let mut k = 0u64;
    while let Some(v) = vm.iterator_step_value(&it, &next)? {
        vm.root(&v);
        let key = vm.call(cb, Value::Undefined, &[v.clone(), Value::Number(k as f64)]);
        let key = match key.and_then(|key| {
            if property_keys {
                vm.to_property_key(&key).map(|k| k.to_value())
            } else {
                Ok(match key {
                    Value::Number(n) if n == 0.0 && n.is_sign_negative() => Value::Number(0.0),
                    k => k,
                })
            }
        }) {
            Ok(k) => k,
            Err(e) => {
                if let Throw::Value(v) = &e {
                    vm.root(v);
                }
                let _ = vm.iterator_close_quiet(&it);
                return Err(e);
            }
        };
        vm.root(&key);
        match groups
            .iter_mut()
            .find(|(g, _)| oxide_js_vm::conv::same_value(g, &key))
        {
            Some((_, list)) => list.push(v),
            None => groups.push((key, vec![v])),
        }
        k += 1;
    }
    Ok(groups)
}

fn group_by(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let groups = group_by_impl(vm, &c.arg(0), &c.arg(1), true)?;
    let o = vm.new_object_with(None, ObjectKind::Ordinary);
    for (k, list) in groups {
        let arr = vm.new_array(list);
        let pk = vm.to_property_key(&k)?;
        vm.create_data_property_or_throw(o, pk, Value::Object(arr))?;
    }
    Ok(Value::Object(o))
}

/// Object.prototype.toString ([§20.1.3.6](https://tc39.es/ecma262/#sec-object.prototype.tostring)).
pub(crate) fn object_to_string(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    match &c.this {
        Value::Undefined | Value::Null => {
            let tag = if c.this.is_undefined() {
                "Undefined"
            } else {
                "Null"
            };
            return Ok(vm.object_tag_string(tag).unwrap_or(Value::Undefined));
        }
        _ => {}
    }
    let o = vm.to_object(&c.this)?;
    let is_array = is_array(vm, &Value::Object(o))?;
    let builtin = if is_array {
        "Array"
    } else {
        match &vm.obj_for_kind(o).kind {
            ObjectKind::Arguments(_) => "Arguments",
            ObjectKind::Error(_) => "Error",
            ObjectKind::Boolean(_) => "Boolean",
            ObjectKind::Number(_) => "Number",
            ObjectKind::String(_) => "String",
            ObjectKind::Date(_) => "Date",
            ObjectKind::RegExp(_) => "RegExp",
            k if vm.obj(o).is_callable() || matches!(k, ObjectKind::Function(_)) => "Function",
            _ => "Object",
        }
    };
    let k = PropertyKey::Symbol(vm.symbols.to_string_tag.clone());
    let tag = vm.get(o, &k, &Value::Object(o))?;
    let t = match tag {
        Value::String(s) => s.to_rust_string(),
        _ => match vm.object_tag_string(builtin) {
            Some(v) => return Ok(v),
            None => builtin.to_owned(),
        },
    };
    Ok(Value::str(&format!("[object {t}]")))
}

/// IsArray (sees through proxies).
pub(crate) fn is_array(vm: &mut Vm, v: &Value) -> JsResult<bool> {
    let Value::Object(mut o) = v.clone() else {
        return Ok(false);
    };
    loop {
        match &vm.obj_for_kind(o).kind {
            ObjectKind::Array { .. } => return Ok(true),
            ObjectKind::Proxy(p) => match p.target {
                Some(t) => o = t,
                None => {
                    return Err(
                        vm.type_error("Cannot perform 'IsArray' on a proxy that has been revoked")
                    );
                }
            },
            _ => return Ok(false),
        }
    }
}

fn proto_get(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = vm.to_object(&c.this)?;
    Ok(vm.get_prototype_of(o)?.map_or(Value::Null, Value::Object))
}

fn proto_set(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    crate::util::require_coercible(vm, &c.this, "Object.prototype.__proto__")?;
    let proto = match c.arg(0) {
        Value::Object(p) => Some(p),
        Value::Null => None,
        _ => return Ok(Value::Undefined),
    };
    let Value::Object(o) = c.this else {
        return Ok(Value::Undefined);
    };
    if !vm.set_prototype_of(o, proto)? {
        return Err(vm.type_error("Object.prototype.__proto__ setter failed"));
    }
    Ok(Value::Undefined)
}

fn define_legacy(vm: &mut Vm, c: &CallCtx<'_>, getter: bool) -> JsResult<Value> {
    let o = vm.to_object(&c.this)?;
    let f = c.arg(1);
    if !vm.is_callable(&f) {
        return Err(vm.type_error("accessor is not a function"));
    }
    let k = vm.to_property_key(&c.arg(0))?;
    let mut d = PropertyDescriptor {
        enumerable: Some(true),
        configurable: Some(true),
        ..Default::default()
    };
    if getter {
        d.get = Some(f);
    } else {
        d.set = Some(f);
    }
    vm.define_property_or_throw(o, k, d)?;
    Ok(Value::Undefined)
}

fn lookup_legacy(vm: &mut Vm, c: &CallCtx<'_>, getter: bool) -> JsResult<Value> {
    let mut o = vm.to_object(&c.this)?;
    let k = vm.to_property_key(&c.arg(0))?;
    loop {
        if let Some(d) = vm.get_own_property(o, &k)? {
            if d.is_accessor() {
                return Ok(if getter { d.get } else { d.set }.unwrap_or_default());
            }
            return Ok(Value::Undefined);
        }
        match vm.get_prototype_of(o)? {
            Some(p) => o = p,
            None => return Ok(Value::Undefined),
        }
    }
}

#[allow(dead_code)]
fn unused(vm: &mut Vm, v: &Value) -> JsResult<Vec<Value>> {
    list_from_array_like(vm, v)
}
