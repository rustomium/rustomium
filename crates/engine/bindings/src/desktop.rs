//! `EyeDropper` and `IdleDetector`: the native half of `desktop.js`. The
//! browser shows the picker ([`BrowserRequest::EyeDropper`]) and watches the
//! user ([`BrowserRequest::IdleWatch`]); only where it can ([`allow`]).

use oxide_js::vm::{CallCtx, JsResult, RealmId, Value, Vm};
use serde::{Deserialize, Serialize};

use crate::browser::BrowserRequest;
use crate::state::env;

pub(crate) const DESKTOP_PRELUDE: &str = include_str!("desktop.js");

/// The globals it defines (secure contexts only).
pub(crate) const GLOBALS: &[&str] = &["EyeDropper", "IdleDetector"];

/// Whether the user is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleState {
    /// The user did nothing for the time the page gave.
    pub idle: bool,
    /// The screen is locked.
    pub locked: bool,
}

/// The state of the page's documents.
#[derive(Debug, Default)]
pub struct DesktopState {
    /// The embedder can do it.
    allowed: bool,
    /// The idle detectors that run, by the browser's number.
    detectors: Vec<(u64, RealmId)>,
    last: u64,
}

impl DesktopState {
    /// Whether an idle detector runs.
    pub(crate) fn watching(&self) -> bool {
        !self.detectors.is_empty()
    }
}

/// `N.eyeDropper(callback)`: `callback(color)` (`null`: none picked).
fn n_eye_dropper(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let sent = crate::browser::request_with_callback(vm, BrowserRequest::EyeDropper, c.arg(0));
    Ok(Value::Bool(sent))
}

/// `N.eyeDropperStop()`: the page wants no colour any more.
fn n_eye_dropper_stop(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    crate::browser::notify_browser(vm, BrowserRequest::EyeDropperStop);
    Ok(Value::Undefined)
}

/// `N.idleWatch(seconds)`: the number of the new detector.
fn n_idle_watch(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let after = vm.to_number(&c.arg(0))?.clamp(60.0, f64::from(u32::MAX)) as u32;
    let id = {
        let env = env(vm);
        let mut st = env.state.borrow_mut();
        let d = &mut st.desktop;
        d.last += 1;
        d.detectors.push((d.last, vm.realm));
        d.last
    };
    crate::browser::notify_browser(vm, BrowserRequest::IdleWatch { id, after });
    Ok(Value::Number(id as f64))
}

/// `N.idleStop(id)`.
fn n_idle_stop(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = vm.to_number(&c.arg(0))? as u64;
    let env = env(vm);
    let detectors = &mut env.state.borrow_mut().desktop.detectors;
    detectors.retain(|(i, _)| *i != id);
    crate::browser::notify_browser(vm, BrowserRequest::IdleStop { id });
    Ok(Value::Undefined)
}

/// A document went away: its detectors stop.
pub(crate) fn discard_realm(vm: &Vm, realm: RealmId) {
    let gone: Vec<u64> = {
        let env = env(vm);
        let mut st = env.state.borrow_mut();
        let detectors = &mut st.desktop.detectors;
        let gone = detectors.iter().filter(|(_, r)| *r == realm);
        let gone = gone.map(|(id, _)| *id).collect();
        detectors.retain(|(_, r)| *r != realm);
        gone
    };
    for id in gone {
        crate::browser::notify_browser(vm, BrowserRequest::IdleStop { id });
    }
}

/// The browser says whether the user is there (`None`: it does not tell).
pub(crate) fn deliver(vm: &mut Vm, id: u64, state: Option<IdleState>) {
    let realm = {
        let env = env(vm);
        let st = env.state.borrow();
        st.desktop.detectors.iter().find(|(i, _)| *i == id).copied()
    };
    let Some((_, realm)) = realm else { return };
    let Some(f) = crate::frames::realm_hook(vm, realm, "idle") else {
        return;
    };
    let args = [
        Value::Number(id as f64),
        Value::Bool(state.is_some()),
        Value::Bool(state.is_some_and(|s| s.idle)),
        Value::Bool(state.is_some_and(|s| s.locked)),
    ];
    let saved = std::mem::replace(&mut vm.realm, realm);
    if let Err(t) = vm.call(&f, Value::Undefined, &args) {
        let _ = crate::dom::events::report_exception(vm, t);
    }
    vm.realm = saved;
}

/// Offers both in the current realm, and in those made from now on.
pub fn allow(vm: &mut Vm) {
    env(vm).state.borrow_mut().desktop.allowed = true;
    if crate::crypto::is_secure_context(vm, vm.realm) {
        offer(vm);
    }
}

/// Offers them in a new window realm, if the embedder can.
pub(crate) fn offer(vm: &mut Vm) {
    if env(vm).state.borrow().desktop.allowed {
        crate::workers::lazy::install(vm, crate::workers::lazy::Lazy::Desktop);
    }
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("eyeDropper", 1, n_eye_dropper),
    ("eyeDropperStop", 0, n_eye_dropper_stop),
    ("idleWatch", 1, n_idle_watch),
    ("idleStop", 1, n_idle_stop),
    ("activation", 1, crate::browser::n_activation),
    ("fullyActive", 0, crate::locks::n_fully_active),
    ("policyAllowed", 2, crate::browser::n_policy_allowed),
    ("permission", 1, crate::browser::n_permission),
    ("request", 3, crate::browser::n_request),
    ("registerHook", 2, crate::frames::n_register_realm_hook),
];

/// Runs [`DESKTOP_PRELUDE`] in the current realm.
pub(crate) fn install_desktop_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:desktop", DESKTOP_PRELUDE, NATIVES);
}
