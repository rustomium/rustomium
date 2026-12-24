//! Geolocation (`navigator.geolocation`,
//! <https://w3c.github.io/geolocation/>): the native half. The API is
//! written in JavaScript ([`GEOLOCATION_PRELUDE`]). While a document waits
//! for positions the browser reads them from the operating system
//! ([`crate::browser::BrowserRequest::Geolocation`]) and sends each to the
//! page ([`deliver`]). The browser asks the user, and checks the permission
//! again before it sends one.

use oxide_js::vm::{CallCtx, JsResult, RealmId, Value, Vm};
use serde::{Deserialize, Serialize};

use crate::browser::{BrowserRequest, PermissionState};
use crate::state::env;

/// The script-facing implementation, in JavaScript.
pub const GEOLOCATION_PRELUDE: &str = include_str!("geolocation.js");

/// A position (<https://w3c.github.io/geolocation/#coordinates_interface>).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GeoPosition {
    /// Degrees.
    pub latitude: f64,
    /// Degrees.
    pub longitude: f64,
    /// Meters (95 % confidence).
    pub accuracy: f64,
    /// Meters above the WGS 84 ellipsoid.
    pub altitude: Option<f64>,
    /// Meters.
    pub altitude_accuracy: Option<f64>,
    /// Degrees clockwise from north; `None` at rest.
    pub heading: Option<f64>,
    /// Meters per second.
    pub speed: Option<f64>,
    /// When it was acquired (Unix time in ms).
    pub timestamp: f64,
}

impl GeoPosition {
    /// Whether the values are ones a page may get.
    pub fn valid(&self) -> bool {
        let optional = [
            self.altitude,
            self.altitude_accuracy,
            self.heading,
            self.speed,
        ];
        self.latitude.abs() <= 90.0
            && self.longitude.abs() <= 180.0
            && self.accuracy >= 0.0
            && self.accuracy.is_finite()
            && self.timestamp.is_finite()
            && optional.iter().flatten().all(|v| v.is_finite())
    }
}

/// Why there is no position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GeoError {
    /// The user or the operating system does not allow it.
    Denied,
    /// The operating system has none.
    Unavailable,
}

/// `N.watch(high)`: the document waits for positions (`null`: it no longer
/// does). Each call asks for a new one.
fn n_watch(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let realm = vm.realm;
    let high = match c.arg(0) {
        Value::Null | Value::Undefined => None,
        v => Some(v.to_boolean()),
    };
    set(vm, realm, high);
    Ok(Value::Undefined)
}

fn set(vm: &Vm, realm: RealmId, high: Option<bool>) {
    let env = env(vm);
    let request = {
        let mut st = env.state.borrow_mut();
        let was = match high {
            Some(h) => st.geolocation.insert(realm, h),
            None => st.geolocation.remove(&realm),
        };
        if high.is_none() && was.is_none() {
            return;
        }
        BrowserRequest::Geolocation {
            active: !st.geolocation.is_empty(),
            high_accuracy: st.geolocation.values().any(|h| *h),
        }
    };
    crate::browser::notify_browser(vm, request);
}

/// A document went away: it waits for nothing.
pub(crate) fn discard_realm(vm: &Vm, realm: RealmId) {
    set(vm, realm, None);
}

/// The state of the permission for the running script's document: that of
/// the top-level one, if the permissions policy delegates it.
pub(crate) fn state(vm: &Vm) -> PermissionState {
    if !crate::browser::current_policy_allows(vm, "geolocation") {
        return PermissionState::Denied;
    }
    if crate::oopif::context(&env(vm)).is_some() {
        // (The browser knows.)
        return PermissionState::Prompt;
    }
    let (_, top) = crate::browser::document_origins(vm);
    crate::view::host_of(vm).map_or(PermissionState::Denied, |h| {
        h.permission_state(&top, "geolocation")
    })
}

/// `N.state()`: [`state`].
fn n_state(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::str(state(vm).as_str()))
}

/// `N.ask(callback)`: asks the user; `callback(state)`. Returns whether
/// the request went.
fn n_ask(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let (own, top) = crate::browser::document_origins(vm);
    let frame = crate::oopif::context(&env(vm)).is_some();
    let request = BrowserRequest::Permission {
        name: "geolocation".into(),
        origin: if frame { own } else { top },
    };
    let sent = crate::browser::request_with_callback(vm, request, c.arg(0));
    Ok(Value::Bool(sent))
}

/// The browser sends a position, or why there is none.
pub(crate) fn deliver(vm: &mut Vm, result: &Result<GeoPosition, GeoError>) {
    let realms: Vec<RealmId> = {
        let env = env(vm);
        let st = env.state.borrow();
        st.geolocation.keys().copied().collect()
    };
    let arg = match result {
        Ok(p) if p.valid() => Value::str(&serde_json::to_string(p).unwrap_or_default()),
        Ok(_) | Err(GeoError::Unavailable) => Value::Number(2.0),
        Err(GeoError::Denied) => Value::Number(1.0),
    };
    for realm in realms {
        let Some(f) = crate::frames::realm_hook(vm, realm, "position") else {
            continue;
        };
        let saved = std::mem::replace(&mut vm.realm, realm);
        if let Err(t) = vm.call(&f, Value::Undefined, std::slice::from_ref(&arg)) {
            let _ = crate::dom::events::report_exception(vm, t);
        }
        vm.realm = saved;
    }
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("watch", 1, n_watch),
    ("state", 0, n_state),
    ("ask", 1, n_ask),
    ("registerHook", 2, crate::frames::n_register_realm_hook),
    ("fullyActive", 0, crate::locks::n_fully_active),
];

/// Runs [`GEOLOCATION_PRELUDE`] in the current (window) realm.
pub(crate) fn install_geolocation_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:geolocation", GEOLOCATION_PRELUDE, NATIVES);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_are_checked() {
        let p = GeoPosition {
            latitude: 45.0,
            longitude: 9.0,
            accuracy: 10.0,
            ..GeoPosition::default()
        };
        assert!(p.valid());
        let wrong = [
            GeoPosition {
                latitude: 91.0,
                ..p.clone()
            },
            GeoPosition {
                accuracy: f64::NAN,
                ..p.clone()
            },
            GeoPosition {
                speed: Some(f64::INFINITY),
                ..p
            },
        ];
        assert!(wrong.iter().all(|p| !p.valid()));
    }
}
