//! Error objects ([§20.5](https://tc39.es/ecma262/#sec-error-objects)).

use oxide_js_vm::realm::Intrinsics;
use oxide_js_vm::shape::attrs;
use oxide_js_vm::{CallCtx, JsResult, ObjRef, ObjectKind, PropertyKey, Value, Vm};

use crate::util::{define_global, list_from_array_like};

fn make_error(
    vm: &mut Vm,
    c: &CallCtx<'_>,
    default: fn(&Intrinsics) -> ObjRef,
    msg_idx: usize,
) -> JsResult<ObjRef> {
    let nt = c.new_target.unwrap_or(c.callee);
    let proto = vm.get_prototype_from_constructor(nt, default)?;
    let o = vm.new_error_object(proto);
    let msg = c.arg(msg_idx);
    if !msg.is_undefined() {
        let s = vm.to_string(&msg)?;
        vm.define_value(o, "message", Value::String(s), attrs::WC);
    }
    let opts = c.arg(msg_idx + 1);
    if let Value::Object(oo) = opts {
        let k = PropertyKey::from_static("cause");
        if vm.has_property(oo, &k)? {
            let cause = vm.get(oo, &k, &opts)?;
            vm.define_value(o, "cause", cause, attrs::WC);
        }
    }
    Ok(o)
}

macro_rules! native_error {
    ($fname:ident, $field:ident) => {
        fn $fname(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
            Ok(Value::Object(make_error(vm, c, |i| i.$field, 0)?))
        }
    };
}

native_error!(error_ctor, error_prototype);
native_error!(type_error_ctor, type_error_prototype);
native_error!(range_error_ctor, range_error_prototype);
native_error!(reference_error_ctor, reference_error_prototype);
native_error!(syntax_error_ctor, syntax_error_prototype);
native_error!(eval_error_ctor, eval_error_prototype);
native_error!(uri_error_ctor, uri_error_prototype);

fn aggregate_error_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = make_error(vm, c, |i| i.aggregate_error_prototype, 1)?;
    let errors = vm.iterate_to_list(&c.arg(0))?;
    let arr = vm.new_array(errors);
    vm.define_value(o, "errors", Value::Object(arr), attrs::WC);
    Ok(Value::Object(o))
}

pub(crate) fn init(vm: &mut Vm) {
    let op = vm.intrinsics().object_prototype;
    let proto = vm.new_object_with(Some(op), ObjectKind::Ordinary);
    let error = vm.new_native("Error", 1, error_ctor, true);
    vm.define_value(error, "prototype", Value::Object(proto), 0);
    vm.define_value(proto, "constructor", Value::Object(error), attrs::WC);
    vm.define_value(proto, "name", Value::str("Error"), attrs::WC);
    vm.define_value(proto, "message", Value::str(""), attrs::WC);
    vm.define_method(proto, "toString", 0, |vm, c| {
        let Value::Object(o) = c.this else {
            return Err(vm.type_error("Error.prototype.toString called on non-object"));
        };
        let name = vm.get(o, &PropertyKey::from_static("name"), &c.this)?;
        let name = if name.is_undefined() {
            oxide_js_vm::JsStr::from("Error")
        } else {
            vm.to_string(&name)?
        };
        let msg = vm.get(o, &PropertyKey::from_static("message"), &c.this)?;
        let msg = if msg.is_undefined() {
            oxide_js_vm::JsStr::empty()
        } else {
            vm.to_string(&msg)?
        };
        if name.is_empty() {
            return Ok(Value::String(msg));
        }
        if msg.is_empty() {
            return Ok(Value::String(name));
        }
        Ok(Value::String(
            name.concat(&oxide_js_vm::JsStr::from(": ")).concat(&msg),
        ))
    });
    // V8 has no `Error.prototype.stack`: each error gets an own `stack`
    // accessor with these two functions (see `Vm::define_stack_accessor`).
    let getter = vm.new_native("", 0, stack_get, false);
    let setter = vm.new_native("", 1, stack_set, false);
    {
        let i = vm.intrinsics_mut();
        i.error_stack_getter = getter;
        i.error_stack_setter = setter;
    }
    vm.define_method(error, "captureStackTrace", 2, capture_stack_trace);
    vm.define_value(
        error,
        "stackTraceLimit",
        Value::Number(oxide_js_vm::stack::DEFAULT_STACK_TRACE_LIMIT as f64),
        attrs::WEC,
    );
    vm.define_method(error, "isError", 1, |vm, c| {
        Ok(Value::Bool(crate::util::is_error(vm, &c.arg(0))))
    });
    define_global(vm, "Error", Value::Object(error));
    {
        let i = vm.intrinsics_mut();
        i.error = error;
        i.error_prototype = proto;
    }
    type Setter = fn(&mut Intrinsics, ObjRef);
    let natives: [(&str, oxide_js_vm::NativeFn, Setter); 6] = [
        ("TypeError", type_error_ctor, |i, p| {
            i.type_error_prototype = p
        }),
        ("RangeError", range_error_ctor, |i, p| {
            i.range_error_prototype = p
        }),
        ("ReferenceError", reference_error_ctor, |i, p| {
            i.reference_error_prototype = p
        }),
        ("SyntaxError", syntax_error_ctor, |i, p| {
            i.syntax_error_prototype = p
        }),
        ("EvalError", eval_error_ctor, |i, p| {
            i.eval_error_prototype = p
        }),
        ("URIError", uri_error_ctor, |i, p| i.uri_error_prototype = p),
    ];
    for (name, f, set) in natives {
        let p = sub_error(vm, name, 1, f, error, proto);
        set(vm.intrinsics_mut(), p);
    }
    let p = sub_error(vm, "AggregateError", 2, aggregate_error_ctor, error, proto);
    vm.intrinsics_mut().aggregate_error_prototype = p;
    let _ = list_from_array_like;
}

fn sub_error(
    vm: &mut Vm,
    name: &str,
    len: u32,
    f: oxide_js_vm::NativeFn,
    error: ObjRef,
    error_proto: ObjRef,
) -> ObjRef {
    let p = vm.new_object_with(Some(error_proto), ObjectKind::Ordinary);
    let c = vm.new_native(name, len, f, true);
    vm.obj_mut(c).proto = Some(error);
    vm.define_value(c, "prototype", Value::Object(p), 0);
    vm.define_value(p, "constructor", Value::Object(c), attrs::WC);
    vm.define_value(p, "name", Value::str(name), attrs::WC);
    vm.define_value(p, "message", Value::str(""), attrs::WC);
    define_global(vm, name, Value::Object(c));
    p
}

/// The getter of the own `stack` accessor of error objects (V8).
fn stack_get(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(vm.stack_getter(&c.this))
}

/// `Error.captureStackTrace(targetObject[, constructorOpt])` (V8 API used by
/// many libraries): gives `targetObject` the current stack, leaving out the
/// frames above and including `constructorOpt`. Like V8 it defines the own
/// `stack` accessor that errors have (so it throws for non-extensible
/// targets and a non-configurable `stack`).
fn capture_stack_trace(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Value::Object(o) = c.arg(0) else {
        return Err(vm.type_error("Invalid argument"));
    };
    let skip = match c.arg(1) {
        Value::Object(f) if vm.obj(f).is_callable() => Some(f),
        _ => None,
    };
    let st = vm.capture_stack(skip);
    let desc = vm.stack_accessor_descriptor();
    vm.define_property_or_throw(o, PropertyKey::from_static("stack"), desc)?;
    // The header is that of the target at capture time (V8 behaviour); the
    // text is formatted when the string is first used.
    let text = st.as_ref().map(|st| {
        let header = vm.error_header_str(o);
        oxide_js_vm::stack::lazy_stack_string(header, st.frames.clone())
    });
    if let ObjectKind::Error(slot) = &mut vm.obj_mut(o).kind {
        *slot = st.map(|mut st| {
            st.formatted = text;
            st
        });
        vm.set_stack_value(o, None);
    } else {
        let v = text.map_or(Value::Undefined, Value::String);
        vm.set_stack_value(o, Some(v));
    }
    Ok(Value::Undefined)
}

/// The setter of the own `stack` accessor: stores any value (V8).
fn stack_set(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    vm.stack_setter(&c.this, c.arg(0));
    Ok(Value::Undefined)
}
