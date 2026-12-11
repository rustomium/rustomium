//! Host globals: `print` and the test262 `$262` object.

use oxide_js_vm::eval::ScriptError;
use oxide_js_vm::object::ObjectKind;
use oxide_js_vm::shape::attrs;
use oxide_js_vm::{CallCtx, JsResult, RealmId, Value, Vm};

/// Defines `print(...args)` on the current realm's global object.
pub(crate) fn install_print(vm: &mut Vm) {
    let g = vm.current_realm().global;
    vm.define_method(g, "print", 1, print);
}

fn print(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let mut parts = Vec::new();
    for a in c.args {
        parts.push(vm.to_string(a)?.to_rust_string());
    }
    let line = parts.join(" ");
    vm.host_print(&line);
    Ok(Value::Undefined)
}

fn native_realm(vm: &Vm, f: oxide_js_vm::ObjRef) -> Option<RealmId> {
    match &vm.obj_for_kind(f).kind {
        ObjectKind::Native(n) => Some(n.realm),
        _ => None,
    }
}

/// Defines the test262 host object `$262` on realm `realm`'s global.
pub(crate) fn install_262(vm: &mut Vm, realm: RealmId) {
    let o = vm.new_object();
    vm.define_method(o, "createRealm", 0, |vm, _| {
        let r = vm.create_realm();
        Ok(vm.realms[r as usize]
            .host
            .first()
            .cloned()
            .unwrap_or_default())
    });
    let eval_script: oxide_js_vm::NativeFn = |vm, c| {
        let realm = native_realm(vm, c.callee).unwrap_or(vm.realm);
        let src = vm.to_string(&c.arg(0))?.to_rust_string();
        match vm.eval_script_in(&src, realm) {
            Ok(v) => Ok(v),
            Err(ScriptError::Syntax(msg)) => {
                let saved = vm.realm;
                vm.realm = realm;
                let e = vm.throw_error(oxide_js_vm::ErrorType::Syntax, &msg);
                vm.realm = saved;
                Err(e)
            }
            Err(ScriptError::Throw(t)) => Err(t),
        }
    };
    vm.define_method(o, "evalScript", 1, eval_script);
    vm.define_method(o, "detachArrayBuffer", 1, |vm, c| {
        let Value::Object(b) = c.arg(0) else {
            return Err(vm.type_error("not an ArrayBuffer"));
        };
        match &mut vm.obj_mut(b).kind {
            ObjectKind::ArrayBuffer(d) if !d.shared => {
                d.bytes = oxide_js_vm::object::Bytes::none();
                Ok(Value::Null)
            }
            _ => Err(vm.type_error("not an ArrayBuffer")),
        }
    });
    vm.define_method(o, "gc", 0, |vm, _| {
        vm.collect_garbage();
        Ok(Value::Undefined)
    });
    let g = vm.current_realm().global;
    vm.define_value(o, "global", Value::Object(g), attrs::WC);
    let dda = vm.new_native("IsHTMLDDA", 0, |_, _| Ok(Value::Null), false);
    vm.set_html_dda(dda);
    vm.define_value(o, "IsHTMLDDA", Value::Object(dda), attrs::WC);
    if let Some(ams) = vm.intrinsic("AbstractModuleSource") {
        vm.define_value(o, "AbstractModuleSource", Value::Object(ams), attrs::WC);
    }
    let agent = vm.new_object();
    vm.define_value(o, "agent", Value::Object(agent), attrs::WC);
    vm.define_value(g, "$262", Value::Object(o), attrs::WC);
    vm.realms[realm as usize].host = vec![Value::Object(o)];
}
