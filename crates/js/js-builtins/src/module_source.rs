//! `%AbstractModuleSource%` (source phase imports proposal,
//! [§28.1](https://tc39.es/proposal-source-phase-imports/#sec-%abstractmodulesource%25-intrinsic-object)).
//!
//! The intrinsic is not a global; hosts expose it (test262's
//! `$262.AbstractModuleSource`). No module kind of oxide-js has a source
//! phase representation yet, so there are no instances.

use oxide_js_vm::shape::attrs;
use oxide_js_vm::{CallCtx, JsResult, PropertyKey, Value, Vm};

pub(crate) fn init(vm: &mut Vm) {
    let proto = vm.new_object();
    let c = vm.new_native("AbstractModuleSource", 0, construct, true);
    vm.define_value(c, "prototype", Value::Object(proto), 0);
    vm.define_value(proto, "constructor", Value::Object(c), attrs::WC);
    let k = PropertyKey::Symbol(vm.symbols.to_string_tag.clone());
    vm.define_getter(proto, k, to_string_tag, None);
    vm.intrinsics_mut().extra.insert("AbstractModuleSource", c);
}

/// %AbstractModuleSource% ( ): always throws.
fn construct(vm: &mut Vm, _: &CallCtx<'_>) -> JsResult<Value> {
    Err(vm.type_error("AbstractModuleSource is an abstract class"))
}

/// get %AbstractModuleSource%.prototype [ @@toStringTag ]: the
/// [[ModuleSourceClassName]] of a module source object (none exist).
fn to_string_tag(_: &mut Vm, _: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Undefined)
}
