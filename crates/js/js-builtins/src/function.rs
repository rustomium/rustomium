//! Function constructor and prototype ([§20.2](https://tc39.es/ecma262/#sec-function-objects)).

use oxide_js_vm::eval::DynamicFunctionKind;
use oxide_js_vm::object::{BoundData, NativeSpecial};
use oxide_js_vm::shape::attrs;
use oxide_js_vm::{CallCtx, JsObject, JsResult, ObjectKind, PropertyKey, Value, Vm};

use crate::util::{define_global, list_from_array_like};

pub(crate) fn init(vm: &mut Vm) {
    let proto = vm.intrinsics().function_prototype;
    vm.define_value(proto, "length", Value::Number(0.0), attrs::CONFIGURABLE);
    vm.define_value(proto, "name", Value::str(""), attrs::CONFIGURABLE);
    let ctor = vm.new_native(
        "Function",
        1,
        |vm, c| vm.create_dynamic_function(DynamicFunctionKind::Normal, c.args, c.new_target),
        true,
    );
    vm.define_value(ctor, "prototype", Value::Object(proto), 0);
    vm.define_value(proto, "constructor", Value::Object(ctor), attrs::WC);
    define_global(vm, "Function", Value::Object(ctor));
    vm.intrinsics_mut().function = ctor;

    let apply = vm.define_method(proto, "apply", 2, |vm, c| {
        if !vm.is_callable(&c.this) {
            return Err(vm.type_error("Function.prototype.apply called on non-function"));
        }
        let a = c.arg(1);
        let args = if a.is_nullish() {
            Vec::new()
        } else {
            list_from_array_like(vm, &a)?
        };
        let r = vm.call(&c.this, c.arg(0), &args);
        vm.recycle_values(args);
        r
    });
    vm.set_native_special(apply, NativeSpecial::FunctionApply);
    vm.define_method(proto, "bind", 1, bind);
    let call = vm.define_method(proto, "call", 1, |vm, c| {
        if !vm.is_callable(&c.this) {
            return Err(vm.type_error("Function.prototype.call called on non-function"));
        }
        let rest = c.args.get(1..).unwrap_or_default();
        let mut args = vm.take_values(rest.len());
        args.extend_from_slice(rest);
        let r = vm.call(&c.this, c.arg(0), &args);
        vm.recycle_values(args);
        r
    });
    vm.set_native_special(call, NativeSpecial::FunctionCall);
    vm.define_method(proto, "toString", 0, to_string);
    let hi = PropertyKey::Symbol(vm.symbols.has_instance.clone());
    let f = vm.new_native(
        hi.clone(),
        1,
        |vm, c| Ok(Value::Bool(vm.ordinary_has_instance(&c.this, &c.arg(0))?)),
        false,
    );
    vm.define_value(proto, hi, Value::Object(f), 0);
    vm.intrinsics_mut()
        .extra
        .insert("FunctionPrototypeHasInstance", f);

    // %ThrowTypeError%.
    let tte = vm.new_native(
        "",
        0,
        |vm, _| {
            Err(vm.type_error("'caller', 'callee', and 'arguments' properties may not be accessed"))
        },
        false,
    );
    vm.define_value(tte, "length", Value::Number(0.0), 0);
    vm.define_value(tte, "name", Value::str(""), 0);
    vm.obj_mut(tte).extensible = false;
    vm.intrinsics_mut().throw_type_error = tte;
    vm.define_accessor(proto, "caller", Some(tte), Some(tte), attrs::CONFIGURABLE);
    vm.define_accessor(
        proto,
        "arguments",
        Some(tte),
        Some(tte),
        attrs::CONFIGURABLE,
    );
}

fn bind(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Value::Object(target) = c.this else {
        return Err(vm.type_error("Bind must be called on a function"));
    };
    if !vm.is_callable(&c.this) {
        return Err(vm.type_error("Bind must be called on a function"));
    }
    let args: Vec<Value> = c.args.get(1..).unwrap_or_default().to_vec();
    let proto = vm.get_prototype_of(target)?;
    let nargs = args.len() as f64;
    let f = vm.alloc(JsObject::new(
        proto,
        ObjectKind::Bound(Box::new(BoundData {
            target,
            this: c.arg(0),
            args,
        })),
    ));
    let mut len = 0.0;
    let lk = PropertyKey::from_static("length");
    if vm.get_own_property(target, &lk)?.is_some() {
        let l = vm.get(target, &lk, &c.this)?;
        if let Value::Number(n) = l {
            if n == f64::INFINITY {
                len = f64::INFINITY;
            } else if n.is_finite() {
                len = (n.trunc() - nargs).max(0.0);
            }
        }
    }
    vm.define_value(f, "length", Value::Number(len), attrs::CONFIGURABLE);
    let name = vm.get(target, &PropertyKey::from_static("name"), &c.this)?;
    let name = match name {
        Value::String(s) => s,
        _ => oxide_js_vm::JsStr::empty(),
    };
    let full = oxide_js_vm::JsStr::from("bound ").concat(&name);
    vm.define_value(f, "name", Value::String(full), attrs::CONFIGURABLE);
    Ok(Value::Object(f))
}

fn to_string(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Value::Object(o) = c.this else {
        return Err(vm.type_error("Function.prototype.toString requires that 'this' be a Function"));
    };
    let builtin = vm.is_builtin_function(o);
    let text = match &vm.obj_for_kind(o).kind {
        ObjectKind::Function(f) if !builtin => f.code.source_text().to_owned(),
        ObjectKind::Function(_) | ObjectKind::Native(_) | ObjectKind::Bound(_) => {
            let n = vm
                .obj(o)
                .props
                .get_data(&vm.shapes, &PropertyKey::from_static("name"))
                .and_then(|v| v.as_str().map(|s| s.to_rust_string()))
                .unwrap_or_default();
            // Accessors keep their `get `/`set ` prefix, as in V8.
            let ident = |s: &str| {
                s.chars()
                    .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
            };
            let n = if ident(&n)
                || n.strip_prefix("get ")
                    .or_else(|| n.strip_prefix("set "))
                    .is_some_and(ident)
            {
                n
            } else {
                String::new()
            };
            format!("function {n}() {{ [native code] }}")
        }
        ObjectKind::Proxy(p) if p.callable => "function () { [native code] }".to_owned(),
        _ => {
            return Err(
                vm.type_error("Function.prototype.toString requires that 'this' be a Function")
            );
        }
    };
    Ok(Value::str(&text))
}
