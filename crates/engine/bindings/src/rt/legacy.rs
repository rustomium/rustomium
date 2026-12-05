//! Legacy platform objects: interfaces with indexed and/or named property
//! getters (`NodeList`, `HTMLCollection`, `DOMStringMap`, …).
//!
//! <https://webidl.spec.whatwg.org/#es-legacy-platform-objects>

use super::{JsResult, ObjRef, PropertyDescriptor, PropertyKey, Value, Vm, attrs};

/// Number of supported indices.
pub type LenFn = fn(&mut Vm, ObjRef) -> JsResult<u32>;
/// Indexed getter.
pub type IndexedGetFn = fn(&mut Vm, ObjRef, u32) -> JsResult<Option<Value>>;
/// Indexed setter.
pub type IndexedSetFn = fn(&mut Vm, ObjRef, u32, &Value) -> JsResult<()>;
/// Supported property names.
pub type NamesFn = fn(&mut Vm, ObjRef) -> JsResult<Vec<String>>;
/// Named getter.
pub type NamedGetFn = fn(&mut Vm, ObjRef, &str) -> JsResult<Option<Value>>;
/// Named setter.
pub type NamedSetFn = fn(&mut Vm, ObjRef, &str, &Value) -> JsResult<()>;
/// Named deleter.
pub type NamedDeleteFn = fn(&mut Vm, ObjRef, &str) -> JsResult<bool>;

/// Hooks generated for one legacy platform object interface.
#[derive(Debug)]
pub struct LegacyOps {
    /// Number of supported indices.
    pub indexed_len: Option<LenFn>,
    /// Indexed getter.
    pub indexed_get: Option<IndexedGetFn>,
    /// Indexed setter.
    pub indexed_set: Option<IndexedSetFn>,
    /// Supported property names.
    pub supported_names: Option<NamesFn>,
    /// Named getter.
    pub named_get: Option<NamedGetFn>,
    /// Named setter.
    pub named_set: Option<NamedSetFn>,
    /// Named deleter.
    pub named_delete: Option<NamedDeleteFn>,
    /// `[LegacyUnenumerableNamedProperties]`.
    pub unenumerable_names: bool,
    /// `[LegacyOverrideBuiltIns]`.
    pub override_builtins: bool,
}

fn key_name(key: &PropertyKey) -> Option<String> {
    match key {
        PropertyKey::Symbol(_) => None,
        PropertyKey::Index(i) => Some(i.to_string()),
        PropertyKey::String(s) => Some(s.to_rust_string()),
    }
}

/// The named property visibility algorithm.
fn named_visible(vm: &mut Vm, o: ObjRef, key: &PropertyKey, ops: &LegacyOps) -> JsResult<bool> {
    if vm.ordinary_get_own(o, key).is_some() {
        return Ok(false);
    }
    if ops.override_builtins {
        return Ok(true);
    }
    if let Some(p) = vm.obj(o).proto()
        && vm.has_property(p, key)?
    {
        return Ok(false);
    }
    Ok(true)
}

/// LegacyPlatformObjectGetOwnProperty.
pub fn get_own(
    vm: &mut Vm,
    o: ObjRef,
    key: &PropertyKey,
    ignore_named: bool,
    ops: &LegacyOps,
) -> JsResult<Option<PropertyDescriptor>> {
    if let (PropertyKey::Index(i), Some(get)) = (key, ops.indexed_get)
        && let Some(v) = get(vm, o, *i)?
    {
        let w = if ops.indexed_set.is_some() {
            attrs::WRITABLE
        } else {
            0
        };
        return Ok(Some(PropertyDescriptor::data(
            v,
            w | attrs::ENUMERABLE | attrs::CONFIGURABLE,
        )));
    }
    if !ignore_named
        && let (Some(get), Some(name)) = (ops.named_get, key_name(key))
        && !(matches!(key, PropertyKey::Index(_)) && ops.indexed_get.is_some())
        && named_visible(vm, o, key, ops)?
        && let Some(v) = get(vm, o, &name)?
    {
        let mut a = attrs::CONFIGURABLE;
        if ops.named_set.is_some() {
            a |= attrs::WRITABLE;
        }
        if !ops.unenumerable_names {
            a |= attrs::ENUMERABLE;
        }
        return Ok(Some(PropertyDescriptor::data(v, a)));
    }
    Ok(None)
}

/// `[[DefineOwnProperty]]` of legacy platform objects.
pub fn define_own(
    vm: &mut Vm,
    o: ObjRef,
    key: &PropertyKey,
    desc: &PropertyDescriptor,
    ops: &LegacyOps,
) -> JsResult<Option<bool>> {
    if let PropertyKey::Index(i) = key
        && ops.indexed_get.is_some()
    {
        let Some(set) = ops.indexed_set else {
            return Ok(Some(false));
        };
        if desc.is_accessor() {
            return Ok(Some(false));
        }
        set(vm, o, *i, &desc.value.clone().unwrap_or_default())?;
        return Ok(Some(true));
    }
    if let (Some(get), Some(name)) = (ops.named_get, key_name(key))
        && !matches!(key, PropertyKey::Index(_))
    {
        let creating = get(vm, o, &name)?.is_none();
        if (ops.override_builtins || vm.ordinary_get_own(o, key).is_none())
            && (!creating || ops.named_set.is_some())
        {
            let Some(set) = ops.named_set else {
                return Ok(Some(false));
            };
            if desc.is_accessor() {
                return Ok(Some(false));
            }
            set(vm, o, &name, &desc.value.clone().unwrap_or_default())?;
            return Ok(Some(true));
        }
    }
    Ok(None)
}

/// `[[Set]]` with the object as receiver.
pub fn set(
    vm: &mut Vm,
    o: ObjRef,
    key: &PropertyKey,
    v: &Value,
    ops: &LegacyOps,
) -> JsResult<Option<bool>> {
    if let (PropertyKey::Index(i), Some(set)) = (key, ops.indexed_set) {
        set(vm, o, *i, v)?;
        return Ok(Some(true));
    }
    if let (Some(set), Some(name)) = (ops.named_set, key_name(key))
        && !matches!(key, PropertyKey::Index(_))
    {
        set(vm, o, &name, v)?;
        return Ok(Some(true));
    }
    Ok(None)
}

/// `[[Delete]]`.
pub fn delete(
    vm: &mut Vm,
    o: ObjRef,
    key: &PropertyKey,
    ops: &LegacyOps,
) -> JsResult<Option<bool>> {
    if let (PropertyKey::Index(i), Some(get)) = (key, ops.indexed_get) {
        return Ok(Some(get(vm, o, *i)?.is_none()));
    }
    if let (Some(get), Some(name)) = (ops.named_get, key_name(key))
        && named_visible(vm, o, key, ops)?
        && get(vm, o, &name)?.is_some()
    {
        return Ok(Some(match ops.named_delete {
            None => false,
            Some(del) => del(vm, o, &name)?,
        }));
    }
    Ok(None)
}

/// The exotic own keys: supported indices, then visible supported names.
pub fn own_keys(vm: &mut Vm, o: ObjRef, ops: &LegacyOps) -> JsResult<Vec<PropertyKey>> {
    let mut keys = Vec::new();
    if let Some(len) = ops.indexed_len {
        let n = len(vm, o)?;
        keys.extend((0..n).map(PropertyKey::Index));
    }
    if let Some(names) = ops.supported_names {
        for n in names(vm, o)? {
            let k = PropertyKey::from_static(&n);
            if matches!(k, PropertyKey::Index(_)) && ops.indexed_get.is_some() {
                continue;
            }
            if named_visible(vm, o, &k, ops)? && !keys.contains(&k) {
                keys.push(k);
            }
        }
    }
    Ok(keys)
}
