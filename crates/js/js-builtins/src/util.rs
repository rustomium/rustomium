//! Helpers shared by the built-in modules.

use oxide_js_vm::shape::attrs;
use oxide_js_vm::{JsResult, NativeFn, ObjRef, ObjectKind, PropertyKey, Value, Vm};

/// Defines a global binding (writable, configurable, non-enumerable).
pub fn define_global(vm: &mut Vm, name: &str, v: Value) {
    let g = vm.current_realm().global;
    vm.define_value(g, name, v, attrs::WC);
}

/// Creates a constructor function `name` with `prototype` = `proto`
/// (non-writable, non-enumerable, non-configurable) and
/// `proto.constructor` = the constructor; defines it globally.
pub fn make_ctor(vm: &mut Vm, name: &str, length: u32, f: NativeFn, proto: ObjRef) -> ObjRef {
    let c = vm.new_native(name, length, f, true);
    vm.define_value(c, "prototype", Value::Object(proto), 0);
    vm.define_value(proto, "constructor", Value::Object(c), attrs::WC);
    define_global(vm, name, Value::Object(c));
    c
}

/// A new ordinary object inheriting from %Object.prototype%.
pub fn new_proto(vm: &mut Vm) -> ObjRef {
    vm.new_object()
}

/// Defines `@@toStringTag` = `tag` (configurable only).
pub fn to_string_tag(vm: &mut Vm, o: ObjRef, tag: &str) {
    let k = PropertyKey::Symbol(vm.symbols.to_string_tag.clone());
    vm.define_value(o, k, Value::str(tag), attrs::CONFIGURABLE);
}

/// Defines a `get [Symbol.species]` accessor returning `this`.
pub fn species_getter(vm: &mut Vm, ctor: ObjRef) {
    let k = PropertyKey::Symbol(vm.symbols.species.clone());
    vm.define_getter(ctor, k, |_, ctx| Ok(ctx.this.clone()), None);
}

/// Argument helper.
pub fn arg(args: &[Value], i: usize) -> Value {
    args.get(i).cloned().unwrap_or_default()
}

/// The object `this`, or a TypeError naming `method`.
pub fn this_object(vm: &mut Vm, this: &Value, method: &str) -> JsResult<ObjRef> {
    match this {
        Value::Object(o) => Ok(*o),
        _ => Err(vm.type_error(&format!("{method} called on non-object"))),
    }
}

/// Requires a callable argument.
pub fn require_callable(vm: &mut Vm, v: &Value, what: &str) -> JsResult<()> {
    if vm.is_callable(v) {
        Ok(())
    } else {
        Err(vm.type_error(&format!("{what} is not a function")))
    }
}

/// RequireObjectCoercible for a `this` value.
pub fn require_coercible(vm: &mut Vm, v: &Value, method: &str) -> JsResult<()> {
    if v.is_nullish() {
        return Err(vm.type_error(&format!("{method} called on null or undefined")));
    }
    Ok(())
}

/// Relative index helper: clamps `ToIntegerOrInfinity(v)` relative to
/// `len` (negative counts from the end), used by slice/splice/at/…
pub fn relative_index(vm: &mut Vm, v: &Value, len: f64, default: f64) -> JsResult<f64> {
    if v.is_undefined() {
        return Ok(default);
    }
    let r = vm.to_integer_or_infinity(v)?;
    Ok(if r < 0.0 {
        (len + r).max(0.0)
    } else {
        r.min(len)
    })
}

/// Kind check helper for `this` objects with internal slots.
pub fn kind_of(_vm: &Vm, v: &Value) -> Option<ObjRef> {
    match v {
        Value::Object(o) => Some(*o),
        _ => None,
    }
}

/// Whether `v` is an object with an Error kind.
pub fn is_error(vm: &Vm, v: &Value) -> bool {
    matches!(v, Value::Object(o) if matches!(vm.obj(*o).kind, ObjectKind::Error(_)))
}

/// CreateListFromArrayLike.
pub fn list_from_array_like(vm: &mut Vm, v: &Value) -> JsResult<Vec<Value>> {
    let Value::Object(o) = v else {
        return Err(vm.type_error("CreateListFromArrayLike called on non-object"));
    };
    let o = *o;
    let len = vm.length_of_array_like(o)?;
    if len > 10_000_000 {
        return Err(vm.range_error("Too many arguments"));
    }
    // Arrays and unmapped arguments objects with dense, hole-free
    // elements: no getters can run.
    let ob = vm.obj(o);
    if matches!(
        ob.kind,
        oxide_js_vm::ObjectKind::Array { .. } | oxide_js_vm::ObjectKind::Arguments(None)
    ) && let Some(d) = ob.props.dense()
        && d.len() >= len
        && d[..len].iter().all(|x| !matches!(x, Value::Empty))
    {
        return Ok(d[..len].to_vec());
    }
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        out.push(vm.get(o, &PropertyKey::from_u64(i as u64), v)?);
    }
    Ok(out)
}

/// Invoke(V, P, args).
pub fn invoke(vm: &mut Vm, v: &Value, name: &str, args: &[Value]) -> JsResult<Value> {
    let f = vm.get_v(v, &PropertyKey::from_static(name))?;
    vm.call(&f, v.clone(), args)
}

/// SpeciesConstructor(O, defaultConstructor).
pub fn species_constructor(vm: &mut Vm, o: ObjRef, default: ObjRef) -> JsResult<Value> {
    let c = vm.get(
        o,
        &PropertyKey::from_static("constructor"),
        &Value::Object(o),
    )?;
    if c.is_undefined() {
        return Ok(Value::Object(default));
    }
    let Value::Object(co) = c else {
        return Err(vm.type_error("object.constructor is not an object"));
    };
    let k = PropertyKey::Symbol(vm.symbols.species.clone());
    let s = vm.get(co, &k, &c)?;
    if s.is_nullish() {
        return Ok(Value::Object(default));
    }
    if vm.is_constructor(&s) {
        return Ok(s);
    }
    Err(vm.type_error("object.constructor[Symbol.species] is not a constructor"))
}

/// Without the `intl` feature: defines `proto[name]` (length 0) as a method
/// that calls `proto[target]` with the same `this` and no arguments, e.g.
/// `toLocaleString` → `toString` (ECMA-262 lets hosts without ECMA-402
/// produce an implementation-defined string; this keeps brand checks).
#[cfg(not(feature = "intl"))]
pub(crate) fn define_locale_fallback(vm: &mut Vm, proto: ObjRef, name: &str, target: &'static str) {
    fn call_target(vm: &mut Vm, c: &oxide_js_vm::CallCtx<'_>) -> JsResult<Value> {
        let slots = vm.native_slots(c.callee).to_vec();
        let (Some(Value::Object(proto)), Some(Value::String(key))) = (slots.first(), slots.get(1))
        else {
            return Ok(Value::Undefined);
        };
        let f = vm.get_prop(*proto, PropertyKey::from(key.clone()))?;
        vm.call(&f, c.this.clone(), &[])
    }
    let f = vm.new_native_with_slots(
        name,
        0,
        call_target,
        false,
        vec![Value::Object(proto), Value::String(target.into())],
    );
    vm.define_value(proto, name, Value::Object(f), attrs::WC);
}
