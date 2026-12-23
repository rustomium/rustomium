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
    let all = windows(vm);
    fire_at(vm, all)
}

/// Fires `beforeunload` at the frame window `global`, about to navigate,
/// and at those inside it. (Only leaving the whole page asks the user.)
pub(crate) fn before_unload_frame(vm: &mut Vm, global: ObjRef) {
    let mut inside = windows(vm);
    let parents: Vec<(ObjRef, Option<ObjRef>)> =
        inside.iter().map(|w| (w.global, w.parent)).collect();
    inside.retain(|w| {
        let mut at = Some(w.global);
        // (No deeper than there are windows.)
        for _ in 0..=parents.len() {
            match at {
                Some(g) if g == global => return true,
                Some(g) => at = parents.iter().find(|(o, _)| *o == g).and_then(|(_, p)| *p),
                None => return false,
            }
        }
        false
    });
    fire_at(vm, inside);
}

thread_local! {
    /// `beforeunload` is being fired (a handler may navigate a frame).
    static FIRING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn fire_at(vm: &mut Vm, windows: Vec<WindowInfo>) -> bool {
    if FIRING.replace(true) {
        return false;
    }
    let mut ask = false;
    for w in windows {
        if events::window_listens(vm, w.global, &["beforeunload"]) {
            ask |= leaving(vm, &w, |vm| fire_before_unload(vm, w.global));
        }
    }
    FIRING.set(false);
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
    leave(vm, false);
}

/// The page's documents are left but kept, to come back with [`show`]: they
/// get no `unload`.
pub fn hide(vm: &mut Vm) {
    leave(vm, true);
}

/// The page's documents are back after `away` ms: its timers go on where
/// they were.
pub fn show(vm: &mut Vm, away: f64, hidden: bool) {
    {
        let env = env(vm);
        let mut st = env.state.borrow_mut();
        for t in &mut st.timers {
            t.due += away;
        }
        st.hidden = hidden;
    }
    let mut all = windows(vm);
    all.reverse();
    for w in all {
        let saved = std::mem::replace(&mut vm.realm, w.realm);
        if !hidden && let Some(d) = w.document.get() {
            let target = crate::rt::wrap_node(vm, d);
            let _ = events::fire_event(vm, target, "visibilitychange", true, false);
        }
        let _ = events::fire_page_transition(vm, w.global, "pageshow", true);
        vm.realm = saved;
    }
}

fn leave(vm: &mut Vm, kept: bool) {
    let was_hidden = std::mem::replace(&mut env(vm).state.borrow_mut().hidden, false);
    for w in windows(vm) {
        leaving(vm, &w, |vm| {
            let _ = events::fire_page_transition(vm, w.global, "pagehide", kept);
            if !was_hidden && let Some(d) = w.document.get() {
                env(vm).state.borrow_mut().hidden = true;
                let target = crate::rt::wrap_node(vm, d);
                let _ = events::fire_event(vm, target, "visibilitychange", true, false);
            }
            if !kept {
                let _ = events::fire_event(vm, w.global, "unload", false, false);
            }
            env(vm).state.borrow_mut().hidden = was_hidden;
        });
    }
    env(vm).state.borrow_mut().hidden = true;
}
