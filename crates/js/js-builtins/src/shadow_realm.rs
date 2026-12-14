//! ShadowRealm ([proposal](https://tc39.es/proposal-shadowrealm/)).
//!
//! A ShadowRealm object owns a realm of its own. Values cross the boundary
//! only as primitives or as wrapped functions (callable objects wrapped in
//! the receiving realm, [`wrap`]); errors from the other side become
//! TypeErrors of the caller's realm.

use oxide_js_vm::object::RealmId;
use oxide_js_vm::shape::attrs;
use oxide_js_vm::{
    CallCtx, ErrorType, JsObject, JsResult, ObjRef, ObjectKind, PropertyKey, Throw, Value, Vm,
};

use crate::util::{make_ctor, to_string_tag};

/// Slots tag of a ShadowRealm object: [realm id].
const SHADOW_REALM: u32 = 160;

pub(crate) fn init(vm: &mut Vm) {
    let proto = vm.new_object();
    make_ctor(vm, "ShadowRealm", 0, construct, proto);
    vm.intrinsics_mut()
        .extra
        .insert("ShadowRealmPrototype", proto);
    vm.define_method(proto, "evaluate", 1, evaluate);
    vm.define_method(proto, "importValue", 2, import_value);
    to_string_tag(vm, proto, "ShadowRealm");
}

/// ShadowRealm ( ) ([§3.2.1](https://tc39.es/proposal-shadowrealm/#sec-shadowrealm)).
fn construct(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(nt) = c.new_target else {
        return Err(vm.type_error("Constructor ShadowRealm requires 'new'"));
    };
    let proto = vm.get_prototype_from_constructor_named(nt, "ShadowRealmPrototype")?;
    let realm = vm.create_realm();
    let slots = vm.slot_values([Value::Number(f64::from(realm))]);
    let o = vm.alloc(JsObject::new(
        Some(proto),
        ObjectKind::Slots(SHADOW_REALM, slots),
    ));
    Ok(Value::Object(o))
}

/// ValidateShadowRealmObject: the realm of `this`.
fn this_realm(vm: &mut Vm, this: &Value, method: &str) -> JsResult<RealmId> {
    if let Value::Object(o) = this
        && let ObjectKind::Slots(SHADOW_REALM, s) = &vm.obj_for_kind(*o).kind
        && let Some(Value::Number(r)) = s.first()
    {
        return Ok(*r as RealmId);
    }
    Err(vm.type_error(&format!(
        "ShadowRealm.prototype.{method} called on an incompatible receiver"
    )))
}

/// ShadowRealm.prototype.evaluate ( sourceText ).
fn evaluate(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let realm = this_realm(vm, &c.this, "evaluate")?;
    let Value::String(src) = c.arg(0) else {
        return Err(vm.type_error("ShadowRealm.prototype.evaluate: source must be a string"));
    };
    let caller = vm.realm;
    match vm.shadow_realm_eval(&src, realm)? {
        Ok(v) => wrap(vm, caller, v),
        Err(Throw::Value(_)) => Err(vm.type_error("ShadowRealm evaluation threw an exception")),
        Err(h) => Err(h),
    }
}

/// GetWrappedValue ( callerRealm, value ): a primitive as is, a callable
/// object as a wrapped function of `realm`, else a TypeError.
fn wrap(vm: &mut Vm, realm: RealmId, v: Value) -> JsResult<Value> {
    let Value::Object(target) = v else {
        return Ok(v);
    };
    if !vm.is_callable(&v) {
        return Err(vm.type_error("ShadowRealm: a non-callable object cannot cross realms"));
    }
    let saved = std::mem::replace(&mut vm.realm, realm);
    let r = wrap_function(vm, target);
    vm.realm = saved;
    r
}

/// WrappedFunctionCreate in the current realm, with CopyNameAndLength.
fn wrap_function(vm: &mut Vm, target: ObjRef) -> JsResult<Value> {
    let f = vm.new_native_closure(call_wrapped, vec![Value::Object(target)], 0);
    vm.root(&Value::Object(f));
    let copied = (|| {
        let mut len = 0.0;
        if vm
            .get_own_property(target, &PropertyKey::from("length"))?
            .is_some()
            && let Value::Number(n) = vm.get_prop(target, "length")?
        {
            len = if n == f64::INFINITY {
                n
            } else if n == f64::NEG_INFINITY {
                0.0
            } else {
                vm.to_integer_or_infinity(&Value::Number(n))?.max(0.0)
            };
        }
        let name = match vm.get_prop(target, "name")? {
            s @ Value::String(_) => s,
            _ => Value::str(""),
        };
        Ok::<_, Throw>((len, name))
    })();
    match copied {
        Ok((len, name)) => {
            vm.define_value(f, "length", Value::Number(len), attrs::CONFIGURABLE);
            vm.define_value(f, "name", name, attrs::CONFIGURABLE);
            Ok(Value::Object(f))
        }
        Err(Throw::Value(_)) => Err(vm.type_error("ShadowRealm: cannot wrap the function")),
        Err(h) => Err(h),
    }
}

/// [[Call]] of a wrapped function exotic object
/// ([§2.1](https://tc39.es/proposal-shadowrealm/#sec-wrapped-function-exotic-objects-call-thisargument-argumentslist)).
fn call_wrapped(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(Value::Object(target)) = vm.native_slots(c.callee).first().cloned() else {
        return Ok(Value::Undefined);
    };
    let caller = vm.realm;
    let target_realm = vm.get_function_realm(target)?;
    let mut args = Vec::with_capacity(c.args.len());
    for a in c.args {
        let w = wrap(vm, target_realm, a.clone())?;
        vm.root(&w);
        args.push(w);
    }
    let this = wrap(vm, target_realm, c.this.clone())?;
    match vm.call(&Value::Object(target), this, &args) {
        Ok(v) => wrap(vm, caller, v),
        Err(Throw::Value(_)) => {
            vm.realm = caller;
            Err(vm.type_error("ShadowRealm: the wrapped function threw an exception"))
        }
        Err(h) => Err(h),
    }
}

/// ShadowRealm.prototype.importValue ( specifier, exportName ).
fn import_value(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let realm = this_realm(vm, &c.this, "importValue")?;
    let spec = vm.to_string(&c.arg(0))?;
    let Value::String(name) = c.arg(1) else {
        return Err(
            vm.type_error("ShadowRealm.prototype.importValue: export name must be a string")
        );
    };
    let cap = vm.new_intrinsic_capability();
    let p = vm.import_in_realm(Value::String(spec), realm)?;
    let Value::Object(p) = p else {
        return Ok(cap.0);
    };
    let on_ok = vm.new_native_closure(
        import_fulfilled,
        vec![Value::String(name), cap.1.clone(), cap.2.clone()],
        1,
    );
    let on_err = vm.new_native_closure(import_rejected, vec![cap.2.clone()], 1);
    vm.perform_promise_then(p, Value::Object(on_ok), Value::Object(on_err), None);
    Ok(cap.0)
}

/// ExportGetter: the export of the namespace, wrapped for the caller.
fn import_fulfilled(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = vm.native_slots(c.callee).to_vec();
    let (Some(Value::String(name)), Some(resolve), Some(reject)) = (s.first(), s.get(1), s.get(2))
    else {
        return Ok(Value::Undefined);
    };
    let caller = vm.realm;
    let r = (|| {
        let Value::Object(ns) = c.arg(0) else {
            return Err(vm.type_error("ShadowRealm.prototype.importValue: no module namespace"));
        };
        let key = name.to_rust_string();
        if !vm.has_property(ns, &PropertyKey::from(key.as_str()))? {
            return Err(vm.type_error(&format!(
                "ShadowRealm.prototype.importValue: the module has no export '{key}'"
            )));
        }
        let v = vm.get_prop(ns, key.as_str())?;
        wrap(vm, caller, v)
    })();
    match r {
        Ok(v) => vm.call(resolve, Value::Undefined, &[v]),
        Err(Throw::Value(e)) => vm.call(reject, Value::Undefined, &[e]),
        Err(h) => Err(h),
    }
}

/// A failed import rejects with a TypeError of the caller's realm.
fn import_rejected(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(reject) = vm.native_slots(c.callee).first().cloned() else {
        return Ok(Value::Undefined);
    };
    let e = vm.make_error(
        ErrorType::Type,
        "ShadowRealm.prototype.importValue: import failed",
    );
    vm.call(&reject, Value::Undefined, &[e])
}
