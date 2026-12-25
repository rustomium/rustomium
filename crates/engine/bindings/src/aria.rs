//! The attributes of `ARIAMixin` that reflect elements (`aria.js`). The
//! string ones are generated from `aria.webidl`.

use std::cell::RefCell;
use std::collections::HashSet;

use oxide_js::vm::{CallCtx, JsResult, Value, Vm};
use rustomium_dom::NodeId;

pub(crate) const ARIA_PRELUDE: &str = include_str!("aria.js");

thread_local! {
    /// The attributes whose elements were set explicitly and that did not
    /// change since.
    static EXPLICIT: RefCell<HashSet<(NodeId, String)>> = RefCell::new(HashSet::new());
}

/// The attribute change steps: elements set explicitly are forgotten.
pub(crate) fn attribute_changed(el: NodeId, local: &str) {
    if local.starts_with("aria-") {
        EXPLICIT.with_borrow_mut(|e| {
            if !e.is_empty() {
                e.remove(&(el, local.to_owned()));
            }
        });
    }
}

fn arguments(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Option<(NodeId, String)>> {
    let name = vm.to_string(&c.arg(1))?.to_rust_string();
    Ok(crate::rt::wrap::node_of_value(vm, &c.arg(0)).map(|n| (n, name)))
}

/// `N.setExplicit(element, attribute)`.
fn n_set_explicit(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(key) = arguments(vm, c)? {
        EXPLICIT.with_borrow_mut(|e| e.insert(key));
    }
    Ok(Value::Undefined)
}

/// `N.isExplicit(element, attribute)`: whether the elements set explicitly
/// still stand.
fn n_is_explicit(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let key = arguments(vm, c)?;
    Ok(Value::Bool(
        key.is_some_and(|k| EXPLICIT.with_borrow(|e| e.contains(&k))),
    ))
}

/// `N.isAnyElement(value)`.
fn n_is_any_element(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let node = crate::rt::wrap::node_of_value(vm, &c.arg(0));
    let env = crate::state::env(vm);
    Ok(Value::Bool(
        node.is_some_and(|n| env.dom.borrow().element(n).is_some()),
    ))
}

/// Runs the prelude in the current realm.
pub(crate) fn install_aria_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(
        vm,
        "rustomium:aria",
        ARIA_PRELUDE,
        &[
            ("setExplicit", 2, n_set_explicit),
            ("isExplicit", 2, n_is_explicit),
            ("isAnyElement", 1, n_is_any_element),
        ],
    );
}
