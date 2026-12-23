//! Leaving a document: `beforeunload`, and unloading the page's documents
//! (`pagehide`, `visibilitychange`, `unload`).
//!
//! <https://html.spec.whatwg.org/multipage/document-lifecycle.html#unloading-documents>
//! (Frames that go away on their own are unloaded by `frames.rs`.)

use oxide_js::vm::{ObjRef, Throw, Value, Vm};

use crate::dom::events;
use crate::frames::realm_hook;
use crate::state::{WindowInfo, env};

/// The page's windows, the innermost first.
fn windows(vm: &Vm) -> Vec<WindowInfo> {
    env(vm).windows.borrow().iter().rev().cloned().collect()
}

/// Runs `f` in the realm of `w`, whose Navigation API refuses navigations
/// meanwhile.
fn leaving<R>(vm: &mut Vm, w: &WindowInfo, f: impl FnOnce(&mut Vm) -> R) -> R {
    let saved = std::mem::replace(&mut vm.realm, w.realm);
    let hook = realm_hook(vm, w.realm, "unloading");
    if let Some(h) = &hook {
        let _ = vm.call(h, Value::Undefined, &[Value::Bool(true)]);
    }
    let r = f(vm);
    if let Some(h) = &hook {
        let _ = vm.call(h, Value::Undefined, &[Value::Bool(false)]);
    }
    vm.realm = saved;
    r
}

/// Whether a window of the page listens to `beforeunload`.
pub fn listens_before_unload(vm: &Vm) -> bool {
    env(vm)
        .windows
        .borrow()
        .iter()
        .any(|w| events::window_listens(vm, w.global, &["beforeunload"]))
}

/// Fires `beforeunload` at every window: whether one asks that the user
/// confirms leaving.
pub fn before_unload(vm: &mut Vm) -> bool {
    let mut ask = false;
    for w in windows(vm) {
        if events::window_listens(vm, w.global, &["beforeunload"]) {
            ask |= leaving(vm, &w, |vm| fire_before_unload(vm, w.global));
        }
    }
    ask
}

fn fire_before_unload(vm: &mut Vm, global: ObjRef) -> bool {
    let proto = crate::rt::interface_proto(vm, &crate::generated::BEFORE_UNLOAD_EVENT_SPEC);
    let e = events::new_event_object(
        vm,
        &crate::generated::BEFORE_UNLOAD_EVENT_CLASS,
        proto,
        "beforeunload",
        false,
        true,
    );
    events::set_field(vm, e, "returnValue", Value::str(""));
    if let Some(d) = events::event_data_mut(vm, e) {
        d.is_trusted = true;
    }
    vm.root(&Value::Object(e));
    match events::dispatch(vm, global, e) {
        Ok(not_canceled) => !not_canceled || events::before_unload_value(vm, e),
        // (Stopped: nothing to ask.)
        Err(Throw::Halt(_)) => false,
        Err(t) => {
            let _ = events::report_exception(vm, t);
            false
        }
    }
}

/// Unloads the page's documents: the last its scripts run.
pub fn unload(vm: &mut Vm) {
    let was_hidden = std::mem::replace(&mut env(vm).state.borrow_mut().hidden, false);
    for w in windows(vm) {
        leaving(vm, &w, |vm| {
            let _ = events::fire_page_transition(vm, w.global, "pagehide");
            if !was_hidden && let Some(d) = w.document.get() {
                env(vm).state.borrow_mut().hidden = true;
                let target = crate::rt::wrap_node(vm, d);
                let _ = events::fire_event(vm, target, "visibilitychange", true, false);
            }
            let _ = events::fire_event(vm, w.global, "unload", false, false);
            env(vm).state.borrow_mut().hidden = was_hidden;
        });
    }
    env(vm).state.borrow_mut().hidden = true;
}
