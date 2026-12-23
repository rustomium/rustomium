//! WebIDL ↔ JS type conversions (<https://webidl.spec.whatwg.org/#es-type-mapping>).

use super::{HostClass, JsResult, NodeId, ObjRef, PropertyKey, Value, Vm, implements};

/// Integer conversion modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntMode {
    /// Modulo wrap-around.
    Normal,
    /// `[EnforceRange]`: TypeError when out of range or not finite.
    Enforce,
    /// `[Clamp]`: clamp to the range, round half to even.
    Clamp,
}

/// Record key types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    /// `DOMString`
    Dom,
    /// `USVString`
    Usv,
    /// `ByteString`
    Byte,
}

/// ConvertToInt (<https://webidl.spec.whatwg.org/#abstract-opdef-converttoint>).
/// Returns the integer as an `f64` (exact for all IDL integer types except
/// the extremes of the 64-bit ones).
pub fn integer(vm: &mut Vm, v: &Value, bits: u32, signed: bool, mode: IntMode) -> JsResult<f64> {
    let (lower, upper) = if bits == 64 {
        if signed {
            (-(2f64.powi(53)) + 1.0, 2f64.powi(53) - 1.0)
        } else {
            (0.0, 2f64.powi(53) - 1.0)
        }
    } else if signed {
        (
            -(2f64.powi(bits as i32 - 1)),
            2f64.powi(bits as i32 - 1) - 1.0,
        )
    } else {
        (0.0, 2f64.powi(bits as i32) - 1.0)
    };
    let mut x = vm.to_number(v)?;
    if x == 0.0 {
        x = 0.0;
    }
    match mode {
        IntMode::Enforce => {
            if !x.is_finite() {
                return Err(vm.type_error("Value is not a finite number"));
            }
            let x = x.trunc();
            if x < lower || x > upper {
                return Err(vm.type_error(&format!(
                    "Value is outside the '{}' value range",
                    if signed { "signed" } else { "unsigned" }
                )));
            }
            Ok(x + 0.0)
        }
        IntMode::Clamp => {
            if x.is_nan() {
                return Ok(0.0);
            }
            let x = x.clamp(lower, upper);
            // Round half to even.
            let r = x.round();
            let r = if (x - x.trunc()).abs() == 0.5 && r % 2.0 != 0.0 {
                r - x.signum()
            } else {
                r
            };
            Ok(r + 0.0)
        }
        IntMode::Normal => {
            if !x.is_finite() {
                return Ok(0.0);
            }
            let x = x.trunc();
            if bits == 64 {
                // Approximate the modulo for 64-bit types.
                let m = 2f64.powi(64);
                let mut r = x % m;
                if r < 0.0 {
                    r += m;
                }
                if signed && r >= 2f64.powi(63) {
                    r -= m;
                }
                return Ok(r + 0.0);
            }
            let m = 2f64.powi(bits as i32);
            let mut r = x % m;
            if r < 0.0 {
                r += m;
            }
            if signed && r >= 2f64.powi(bits as i32 - 1) {
                r -= m;
            }
            Ok(r + 0.0)
        }
    }
}

/// `float` / `double` (restricted ones reject NaN and infinities).
pub fn float(vm: &mut Vm, v: &Value, restricted: bool, double: bool) -> JsResult<f64> {
    let x = vm.to_number(v)?;
    if restricted && !x.is_finite() {
        return Err(vm.type_error("The provided value is non-finite."));
    }
    if double {
        Ok(x)
    } else {
        let f = x as f32;
        if restricted && f.is_infinite() {
            return Err(vm.type_error("The provided value is outside the range of float."));
        }
        Ok(f64::from(f))
    }
}

/// `DOMString` (with `[LegacyNullToEmptyString]`).
pub fn dom_string(vm: &mut Vm, v: &Value, legacy_null_to_empty: bool) -> JsResult<String> {
    match v {
        Value::Null if legacy_null_to_empty => Ok(String::new()),
        Value::String(s) => Ok(s.to_rust_string()),
        _ => Ok(vm.to_string(v)?.to_rust_string()),
    }
}

/// A string of the sink `sink` (`Element innerHTML`), which a policy may ask
/// to come as a trusted value of type `kind`.
pub fn trusted_string(
    vm: &mut Vm,
    v: &Value,
    kind: &str,
    sink: &str,
    legacy_null_to_empty: bool,
    usv: bool,
) -> JsResult<String> {
    use crate::trusted_types as tt;
    if legacy_null_to_empty && matches!(v, Value::Null) {
        return trusted_string(vm, &Value::str(""), kind, sink, false, usv);
    }
    match tt::sink_text(vm, v, tt::kind_of(kind), sink)? {
        Some(text) => Ok(text),
        None if usv => usv_string(vm, v),
        None => dom_string(vm, v, false),
    }
}

/// [`trusted_string`] or null.
pub fn trusted_nullable_string(
    vm: &mut Vm,
    v: &Value,
    kind: &str,
    sink: &str,
) -> JsResult<Option<String>> {
    if v.is_nullish() {
        use crate::trusted_types as tt;
        return tt::sink_text(vm, &Value::str(""), tt::kind_of(kind), sink);
    }
    trusted_string(vm, v, kind, sink, false, false).map(Some)
}

/// The strings `document.write()` puts together, checked together.
pub fn trusted_strings(
    vm: &mut Vm,
    values: &[Value],
    kind: &str,
    sink: &str,
) -> JsResult<Vec<String>> {
    use crate::trusted_types as tt;
    if !tt::required(vm, vm.realm) {
        return values.iter().map(|v| dom_string(vm, v, false)).collect();
    }
    let kind = tt::kind_of(kind);
    let mut text = String::new();
    let mut all_trusted = true;
    for v in values {
        match tt::trusted_value(vm, v) {
            Some((k, t)) if k == kind => text.push_str(&t),
            _ => {
                all_trusted = false;
                text.push_str(&dom_string(vm, v, false)?);
            }
        }
    }
    if !all_trusted && let Some(t) = tt::sink_text(vm, &Value::str(&text), kind, sink)? {
        text = t;
    }
    Ok(vec![text])
}

/// A string whose sink depends on more than the member it is given to: that
/// it came as a trusted value is noted for it.
pub fn maybe_trusted_string(
    vm: &mut Vm,
    v: &Value,
    legacy_null_to_empty: bool,
    usv: bool,
) -> JsResult<String> {
    if matches!(v, Value::Object(_)) {
        let env = crate::state::env(vm);
        if crate::csp::settle(&env)
            && let Some((kind, text)) = crate::trusted_types::trusted_value(vm, v)
        {
            crate::trusted_types::note_trusted(&env, kind, &text);
            return Ok(text);
        }
    }
    if usv {
        usv_string(vm, v)
    } else {
        dom_string(vm, v, legacy_null_to_empty)
    }
}

/// `USVString` (lone surrogates become U+FFFD).
pub fn usv_string(vm: &mut Vm, v: &Value) -> JsResult<String> {
    let s = vm.to_string(v)?;
    Ok(String::from_utf16_lossy(s.units()))
}

/// `ByteString`.
pub fn byte_string(vm: &mut Vm, v: &Value) -> JsResult<String> {
    let s = vm.to_string(v)?;
    let mut out = String::with_capacity(s.len());
    for &u in s.units() {
        if u > 0xFF {
            return Err(vm.type_error("Value is not a valid ByteString."));
        }
        out.push(char::from(u as u8));
    }
    Ok(out)
}

/// `object`.
pub fn object(vm: &mut Vm, v: &Value) -> JsResult<ObjRef> {
    match v {
        Value::Object(o) => Ok(*o),
        _ => Err(vm.type_error("The provided value is not an object.")),
    }
}

/// An interface type backed by a DOM node.
pub fn node(vm: &mut Vm, v: &Value, class: &'static HostClass, name: &str) -> JsResult<NodeId> {
    if let Value::Object(o) = v
        && let Some(h) = vm.host_data(*o)
        && h.class.is_a(class)
        && let Some(e) = super::wrap::external_of(h)
    {
        let id = NodeId::from_bits(e);
        if super::env(vm).dom.borrow().contains(id) {
            return Ok(id);
        }
    }
    Err(vm.type_error(&format!("parameter is not of type '{name}'.")))
}

/// An interface type (any platform object implementing `class`).
pub fn platform_object(
    vm: &mut Vm,
    v: &Value,
    class: &'static HostClass,
    name: &str,
) -> JsResult<ObjRef> {
    if let Value::Object(o) = v
        && implements(vm, *o, class)
    {
        return Ok(*o);
    }
    Err(vm.type_error(&format!("parameter is not of type '{name}'.")))
}

/// A callback function type. With `[LegacyTreatNonObjectAsNull]`,
/// non-objects become null.
pub fn callback_function(vm: &mut Vm, v: &Value, legacy: bool) -> JsResult<Value> {
    if vm.is_callable(v) {
        return Ok(v.clone());
    }
    if legacy {
        return Ok(if v.is_object() {
            v.clone()
        } else {
            Value::Null
        });
    }
    Err(vm.type_error("The provided callback is not a function."))
}

/// A callback interface type (any object).
pub fn callback_interface(vm: &mut Vm, v: &Value) -> JsResult<Value> {
    if v.is_object() {
        Ok(v.clone())
    } else {
        Err(vm.type_error("The provided value is not an object."))
    }
}

/// Whether `v` has a callable (or non-undefined) `@@iterator`.
pub fn has_iterator(vm: &mut Vm, v: &Value) -> JsResult<bool> {
    let key = PropertyKey::Symbol(vm.symbols.iterator.clone());
    let m = vm.get_v(v, &key)?;
    Ok(!m.is_nullish())
}

/// `sequence<T>`.
pub fn sequence<T>(
    vm: &mut Vm,
    v: &Value,
    mut f: impl FnMut(&mut Vm, &Value) -> JsResult<T>,
) -> JsResult<Vec<T>> {
    if !v.is_object() {
        return Err(vm.type_error("The provided value cannot be converted to a sequence."));
    }
    let key = PropertyKey::Symbol(vm.symbols.iterator.clone());
    let method = vm.get_v(v, &key)?;
    if !vm.is_callable(&method) {
        return Err(vm.type_error("The object must have a callable @@iterator property."));
    }
    let (it, next) = vm.get_iterator_from_method(v, &method)?;
    vm.root(&it);
    vm.root(&next);
    let mut out = Vec::new();
    while let Some(item) = vm.iterator_step_value(&it, &next)? {
        vm.root(&item);
        out.push(f(vm, &item)?);
        vm.tick(1)?;
    }
    Ok(out)
}

/// `record<K, V>`.
pub fn record<T>(
    vm: &mut Vm,
    v: &Value,
    kind: KeyKind,
    mut f: impl FnMut(&mut Vm, &Value) -> JsResult<T>,
) -> JsResult<Vec<(String, T)>> {
    let Value::Object(o) = v else {
        return Err(vm.type_error("The provided value is not an object."));
    };
    let o = *o;
    let keys = vm.own_property_keys(o)?;
    let mut out: Vec<(String, T)> = Vec::new();
    for k in keys {
        if k.is_symbol() {
            continue;
        }
        let Some(desc) = vm.get_own_property(o, &k)? else {
            continue;
        };
        if desc.enumerable != Some(true) {
            continue;
        }
        let ks = k.to_js_string();
        let key = match kind {
            KeyKind::Dom => ks.to_rust_string(),
            KeyKind::Usv => String::from_utf16_lossy(ks.units()),
            KeyKind::Byte => byte_string(vm, &Value::String(ks))?,
        };
        let value = vm.get(o, &k, &Value::Object(o))?;
        vm.root(&value);
        let value = f(vm, &value)?;
        if let Some(existing) = out.iter_mut().find(|(ek, _)| *ek == key) {
            existing.1 = value;
        } else {
            out.push((key, value));
        }
    }
    Ok(out)
}

/// `Promise<T>`: `Promise.resolve(v)`.
pub fn promise(vm: &mut Vm, v: &Value) -> JsResult<Value> {
    let ctor = Value::Object(vm.intrinsics().promise);
    vm.promise_resolve(&ctor, v.clone())
}
