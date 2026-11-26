//! Reflect ([§28.1](https://tc39.es/ecma262/#sec-reflect-object)) and the
//! Proxy constructor ([§28.2](https://tc39.es/ecma262/#sec-proxy-objects)).

use oxide_js_vm::object::ProxyData;
use oxide_js_vm::shape::attrs;
use oxide_js_vm::{CallCtx, JsObject, JsResult, ObjRef, ObjectKind, Value, Vm};

use crate::util::{define_global, list_from_array_like, to_string_tag};

fn target(vm: &mut Vm, v: &Value) -> JsResult<ObjRef> {
    match v {
        Value::Object(o) => Ok(*o),
        _ => Err(vm.type_error("Reflect method called on non-object")),
    }
}

pub(crate) fn init(vm: &mut Vm) {
    let r = vm.new_object();
    define_global(vm, "Reflect", Value::Object(r));
    to_string_tag(vm, r, "Reflect");
    vm.define_method(r, "apply", 3, |vm, c| {
        if !vm.is_callable(&c.arg(0)) {
            return Err(vm.type_error("Reflect.apply target is not callable"));
        }
        let args = list_from_array_like(vm, &c.arg(2))?;
        let r = vm.call(&c.arg(0), c.arg(1), &args);
        vm.recycle_values(args);
        r
    });
    vm.define_method(r, "construct", 2, |vm, c| {
        let t = c.arg(0);
        if !vm.is_constructor(&t) {
            return Err(vm.type_error("Reflect.construct target is not a constructor"));
        }
        let nt = if c.args.len() > 2 {
            c.arg(2)
        } else {
            t.clone()
        };
        if !vm.is_constructor(&nt) {
            return Err(vm.type_error("Reflect.construct newTarget is not a constructor"));
        }
        let args = list_from_array_like(vm, &c.arg(1))?;
        vm.construct(&t, &args, nt.as_object())
    });
    vm.define_method(r, "defineProperty", 3, |vm, c| {
        let o = target(vm, &c.arg(0))?;
        let k = vm.to_property_key(&c.arg(1))?;
        let d = vm.to_property_descriptor(&c.arg(2))?;
        Ok(Value::Bool(vm.define_own_property(o, k, d)?))
    });
    vm.define_method(r, "deleteProperty", 2, |vm, c| {
        let o = target(vm, &c.arg(0))?;
        let k = vm.to_property_key(&c.arg(1))?;
        Ok(Value::Bool(vm.delete(o, &k)?))
    });
    vm.define_method(r, "get", 2, |vm, c| {
        let o = target(vm, &c.arg(0))?;
        let k = vm.to_property_key(&c.arg(1))?;
        let recv = if c.args.len() > 2 { c.arg(2) } else { c.arg(0) };
        vm.get(o, &k, &recv)
    });
    vm.define_method(r, "getOwnPropertyDescriptor", 2, |vm, c| {
        let o = target(vm, &c.arg(0))?;
        let k = vm.to_property_key(&c.arg(1))?;
        match vm.get_own_property(o, &k)? {
            Some(d) => Ok(vm.from_property_descriptor(&d)),
            None => Ok(Value::Undefined),
        }
    });
    vm.define_method(r, "getPrototypeOf", 1, |vm, c| {
        let o = target(vm, &c.arg(0))?;
        Ok(vm.get_prototype_of(o)?.map_or(Value::Null, Value::Object))
    });
    vm.define_method(r, "has", 2, |vm, c| {
        let o = target(vm, &c.arg(0))?;
        let k = vm.to_property_key(&c.arg(1))?;
        Ok(Value::Bool(vm.has_property(o, &k)?))
    });
    vm.define_method(r, "isExtensible", 1, |vm, c| {
        let o = target(vm, &c.arg(0))?;
        Ok(Value::Bool(vm.is_extensible(o)?))
    });
    vm.define_method(r, "ownKeys", 1, |vm, c| {
        let o = target(vm, &c.arg(0))?;
        let keys: Vec<Value> = vm
            .own_property_keys(o)?
            .iter()
            .map(|k| k.to_value())
            .collect();
        Ok(Value::Object(vm.new_array(keys)))
    });
    vm.define_method(r, "preventExtensions", 1, |vm, c| {
        let o = target(vm, &c.arg(0))?;
        Ok(Value::Bool(vm.prevent_extensions(o)?))
    });
    vm.define_method(r, "set", 3, |vm, c| {
        let o = target(vm, &c.arg(0))?;
        let k = vm.to_property_key(&c.arg(1))?;
        let recv = if c.args.len() > 3 { c.arg(3) } else { c.arg(0) };
        Ok(Value::Bool(vm.set(o, k, c.arg(2), &recv)?))
    });
    vm.define_method(r, "setPrototypeOf", 2, |vm, c| {
        let o = target(vm, &c.arg(0))?;
        let p = match c.arg(1) {
            Value::Object(p) => Some(p),
            Value::Null => None,
            _ => return Err(vm.type_error("Object prototype may only be an Object or null")),
        };
        Ok(Value::Bool(vm.set_prototype_of(o, p)?))
    });

    let proxy = vm.new_native(
        "Proxy",
        2,
        |vm, c| {
            if c.new_target.is_none() {
                return Err(vm.type_error("Constructor Proxy requires 'new'"));
            }
            Ok(Value::Object(proxy_create(vm, &c.arg(0), &c.arg(1))?))
        },
        true,
    );
    define_global(vm, "Proxy", Value::Object(proxy));
    vm.intrinsics_mut().proxy = proxy;
    vm.define_method(proxy, "revocable", 2, |vm, c: &CallCtx<'_>| {
        let p = proxy_create(vm, &c.arg(0), &c.arg(1))?;
        let revoke = vm.new_native_closure(
            |vm, c| {
                if let Some(Value::Object(p)) = vm.native_slots(c.callee).first().cloned() {
                    if let ObjectKind::Proxy(d) = &mut vm.obj_mut(p).kind {
                        d.target = None;
                        d.handler = None;
                    }
                    if let ObjectKind::Native(n) = &mut vm.obj_mut(c.callee).kind {
                        n.slots.clear();
                    }
                }
                Ok(Value::Undefined)
            },
            vec![Value::Object(p)],
            0,
        );
        let o = vm.new_object();
        vm.define_value(o, "proxy", Value::Object(p), attrs::WEC);
        vm.define_value(o, "revoke", Value::Object(revoke), attrs::WEC);
        Ok(Value::Object(o))
    });
}

/// ProxyCreate.
pub(crate) fn proxy_create(vm: &mut Vm, t: &Value, h: &Value) -> JsResult<ObjRef> {
    let (Value::Object(t), Value::Object(h)) = (t, h) else {
        return Err(vm.type_error("Cannot create proxy with a non-object as target or handler"));
    };
    let callable = vm.obj(*t).is_callable();
    let constructor = vm.is_constructor(&Value::Object(*t));
    Ok(vm.alloc(JsObject::new(
        None,
        ObjectKind::Proxy(Box::new(ProxyData {
            target: Some(*t),
            handler: Some(*h),
            callable,
            constructor,
        })),
    )))
}
