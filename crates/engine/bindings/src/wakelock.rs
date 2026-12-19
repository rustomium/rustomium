//! Screen Wake Lock (`navigator.wakeLock`): the native half. The API is
//! written in JavaScript ([`WAKELOCK_PRELUDE`]); while any document of the
//! page holds a screen lock, the browser keeps the display on
//! ([`crate::browser::BrowserRequest::WakeLock`], an OS power request).

use oxide_js::vm::{CallCtx, JsResult, RealmId, Value, Vm};

use crate::state::env;

/// The script-facing implementation, in JavaScript.
pub const WAKELOCK_PRELUDE: &str = include_str!("wakelock.js");

/// Tells the browser whether the page now holds a screen lock, if that
/// changed.
fn sync(vm: &Vm, before: bool) {
    let now = !env(vm).state.borrow().wake_locks.is_empty();
    if now != before {
        crate::browser::notify_browser(vm, crate::browser::BrowserRequest::WakeLock { hold: now });
    }
}

/// `N.hold(bool)`: the current document took its first screen lock or
/// released its last one.
fn n_hold(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let realm = vm.realm;
    let before = {
        let env = env(vm);
        let mut st = env.state.borrow_mut();
        let before = !st.wake_locks.is_empty();
        if c.arg(0).to_boolean() {
            st.wake_locks.insert(realm);
        } else {
            st.wake_locks.remove(&realm);
        }
        before
    };
    sync(vm, before);
    Ok(Value::Undefined)
}

/// A document went away: its screen locks go with it.
pub(crate) fn discard_realm(vm: &Vm, realm: RealmId) {
    let before = {
        let env = env(vm);
        let mut st = env.state.borrow_mut();
        let before = !st.wake_locks.is_empty();
        st.wake_locks.remove(&realm);
        before
    };
    sync(vm, before);
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("hold", 1, n_hold),
    ("permission", 1, crate::browser::n_permission),
    ("policyAllowed", 2, crate::browser::n_policy_allowed),
    ("fullyActive", 0, crate::locks::n_fully_active),
    ("trusted", 1, crate::view::n_trusted),
    ("dispatch", 2, crate::view::n_dispatch),
];

/// Runs [`WAKELOCK_PRELUDE`] in the current (window) realm.
pub(crate) fn install_wakelock_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:wakelock", WAKELOCK_PRELUDE, NATIVES);
}
