//! Boolean objects ([§20.3](https://tc39.es/ecma262/#sec-boolean-objects)).

use oxide_js_vm::{JsResult, ObjectKind, Value, Vm};

use crate::util::make_ctor;

fn this_bool(vm: &mut Vm, v: &Value) -> JsResult<bool> {
    match v {
        Value::Bool(b) => Ok(*b),
        Value::Object(o) => match vm.obj_for_kind(*o).kind {
            ObjectKind::Boolean(b) => Ok(b),
            _ => Err(vm.type_error("not a Boolean")),
        },
        _ => Err(vm.type_error("not a Boolean")),
    }
}

pub(crate) fn init(vm: &mut Vm) {
    let op = vm.intrinsics().object_prototype;
    let proto = vm.new_object_with(Some(op), ObjectKind::Boolean(false));
    vm.intrinsics_mut().boolean_prototype = proto;
    make_ctor(
        vm,
        "Boolean",
        1,
        |vm, c| {
            let b = vm.truthy(&c.arg(0));
            match c.new_target {
                None => Ok(Value::Bool(b)),
                Some(nt) => {
                    let p = vm.get_prototype_from_constructor(nt, |i| i.boolean_prototype)?;
                    Ok(Value::Object(
                        vm.new_object_with(Some(p), ObjectKind::Boolean(b)),
                    ))
                }
            }
        },
        proto,
    );
    vm.define_method(proto, "toString", 0, |vm, c| {
        let b = this_bool(vm, &c.this)?;
        Ok(Value::str(if b { "true" } else { "false" }))
    });
    vm.define_method(proto, "valueOf", 0, |vm, c| {
        Ok(Value::Bool(this_bool(vm, &c.this)?))
    });
}
