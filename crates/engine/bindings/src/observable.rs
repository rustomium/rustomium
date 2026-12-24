//! Observables (<https://wicg.github.io/observable/>): the native half of
//! `observable.js`.

use oxide_js::vm::object::ObjectKind;
use oxide_js::vm::{CallCtx, JsResult, Value, Vm};

pub(crate) const OBSERVABLE_PRELUDE: &str = include_str!("observable.js");

/// `N.isPromise(v)`.
fn n_is_promise(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let is = c
        .arg(0)
        .as_object()
        .is_some_and(|o| matches!(vm.obj(o).kind, ObjectKind::Promise(_)));
    Ok(Value::Bool(is))
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("fullyActive", 0, crate::locks::n_fully_active),
    ("isPromise", 1, n_is_promise),
    ("onAbort", 2, crate::dom::events::n_on_abort),
    ("offAbort", 2, crate::dom::events::n_off_abort),
    ("report", 1, crate::mediasession::n_report),
];

/// Runs [`OBSERVABLE_PRELUDE`] in the current realm.
pub(crate) fn install_observable_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:observable", OBSERVABLE_PRELUDE, NATIVES);
}
