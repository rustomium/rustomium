//! Gamepad (`navigator.getGamepads()`): the native half. The API is written
//! in JavaScript ([`GAMEPAD_PRELUDE`]); the browser reads the pads and,
//! while the page asked for them ([`crate::browser::BrowserRequest::Gamepads`]),
//! sends the focused page a snapshot of the pads that had a user gesture
//! whenever one changes ([`deliver`]). Haptic effects go back to the
//! browser ([`crate::browser::BrowserRequest::GamepadEffect`]).

use oxide_js::vm::{CallCtx, JsResult, RealmId, Value, Vm};

use crate::state::env;

/// The script-facing implementation, in JavaScript.
pub const GAMEPAD_PRELUDE: &str = include_str!("gamepad.js");

/// Most pads a snapshot holds.
pub const MAX_GAMEPADS: usize = 8;
/// Most axes of a pad.
pub const MAX_AXES: usize = 64;
/// Most buttons of a pad.
pub const MAX_BUTTONS: usize = 128;
/// Longest pad id (characters).
pub const MAX_ID: usize = 256;

/// One pad as the browser reads it.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct GamepadSnapshot {
    /// The index (stable while the pad stays connected).
    pub index: u32,
    /// The id (`"<name> (STANDARD GAMEPAD Vendor: 045e Product: 028e)"`).
    pub id: String,
    /// The standard mapping (else the device's own order).
    pub standard: bool,
    /// Axes in [-1, 1].
    pub axes: Vec<f64>,
    /// Buttons: (pressed, touched, value in [0, 1]).
    pub buttons: Vec<(bool, bool, f64)>,
    /// It has two rumble motors (`dual-rumble`).
    pub dual_rumble: bool,
    /// It has trigger motors (`trigger-rumble`).
    pub trigger_rumble: bool,
}

impl GamepadSnapshot {
    /// Whether the sizes are within bounds and the numbers are numbers.
    pub fn valid(&self) -> bool {
        self.index < MAX_GAMEPADS as u32
            && self.id.chars().count() <= MAX_ID
            && self.axes.len() <= MAX_AXES
            && self.buttons.len() <= MAX_BUTTONS
            && self.axes.iter().all(|a| a.is_finite())
            && self.buttons.iter().all(|b| b.2.is_finite())
    }
}

/// A haptic effect for a pad (`playEffect()`; zero magnitudes stop it).
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct GamepadEffect {
    /// The pad.
    pub index: u32,
    /// `dual-rumble` or `trigger-rumble`.
    pub kind: String,
    /// The strong (low-frequency) motor, [0, 1].
    pub strong: f64,
    /// The weak (high-frequency) motor, [0, 1].
    pub weak: f64,
    /// The left trigger motor, [0, 1].
    pub left_trigger: f64,
    /// The right trigger motor, [0, 1].
    pub right_trigger: f64,
    /// How long it plays (ms).
    pub duration_ms: u32,
    /// The delay before it starts (ms).
    pub start_delay_ms: u32,
}

impl GamepadEffect {
    /// Whether the effect is well formed (the browser checks again).
    pub fn valid(&self) -> bool {
        let unit = |v: f64| (0.0..=1.0).contains(&v);
        self.index < MAX_GAMEPADS as u32
            && matches!(self.kind.as_str(), "dual-rumble" | "trigger-rumble")
            && unit(self.strong)
            && unit(self.weak)
            && unit(self.left_trigger)
            && unit(self.right_trigger)
            && self.duration_ms.saturating_add(self.start_delay_ms) <= 5000
    }
}

/// `N.watch()`: the page wants the pads (once per page: the browser
/// starts reading them and sends snapshots while it is focused).
fn n_watch(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let first = {
        let env = env(vm);
        let mut st = env.state.borrow_mut();
        !std::mem::replace(&mut st.gamepads_watched, true)
    };
    if first {
        crate::browser::notify_browser(
            vm,
            crate::browser::BrowserRequest::Gamepads { watch: true },
        );
    }
    Ok(Value::Undefined)
}

/// `N.effect(index, type, strong, weak, left, right, duration, delay)`.
fn n_effect(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let num = |vm: &mut Vm, i: usize| -> JsResult<f64> { vm.to_number(&c.arg(i)) };
    let index = num(vm, 0)?;
    let kind = vm.to_string(&c.arg(1))?.to_rust_string();
    let e = GamepadEffect {
        index: index.clamp(0.0, MAX_GAMEPADS as f64) as u32,
        kind,
        strong: num(vm, 2)?,
        weak: num(vm, 3)?,
        left_trigger: num(vm, 4)?,
        right_trigger: num(vm, 5)?,
        duration_ms: num(vm, 6)?.clamp(0.0, 5000.0) as u32,
        start_delay_ms: num(vm, 7)?.clamp(0.0, 5000.0) as u32,
    };
    if e.valid() {
        crate::browser::notify_browser(vm, crate::browser::BrowserRequest::GamepadEffect(e));
    }
    Ok(Value::Undefined)
}

/// `N.hook(name, fn)`: the realm's handler of snapshots (`gamepads`) and
/// of new event listeners (`gamepadListener`).
fn n_hook(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let name = format!("gamepad:{}", vm.to_string(&c.arg(0))?.to_rust_string());
    let realm = vm.realm;
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    st.realm_hooks
        .retain(|(r, n, _)| !(*r == realm && *n == name));
    st.realm_hooks.push((realm, name, c.arg(1)));
    Ok(Value::Undefined)
}

fn call_hook(vm: &mut Vm, realm: RealmId, name: &str, args: &[Value]) {
    let Some(hook) = crate::frames::realm_hook(vm, realm, name) else {
        return;
    };
    let saved = vm.realm;
    vm.realm = realm;
    if let Err(t) = vm.call(&hook, Value::Undefined, args) {
        let _ = crate::dom::events::report_exception(vm, t);
    }
    let _ = vm.run_jobs();
    vm.realm = saved;
}

/// The JSON the prelude's `gamepads` hook takes.
fn snapshot_json(list: &[GamepadSnapshot]) -> String {
    let pads: Vec<serde_json::Value> = list
        .iter()
        .filter(|p| p.valid())
        .map(|p| {
            let mut effects = Vec::new();
            if p.dual_rumble {
                effects.push("dual-rumble");
            }
            if p.trigger_rumble {
                effects.push("trigger-rumble");
            }
            serde_json::json!({
                "index": p.index,
                "id": p.id,
                "mapping": if p.standard { "standard" } else { "" },
                "axes": p.axes,
                "buttons": p.buttons.iter().map(|b| serde_json::json!([b.0, b.1, b.2])).collect::<Vec<_>>(),
                "effects": effects,
            })
        })
        .collect();
    serde_json::Value::Array(pads).to_string()
}

/// A snapshot from the browser: every window of the page updates its pads
/// (and fires `gamepadconnected` / `gamepaddisconnected`).
pub(crate) fn deliver(vm: &mut Vm, list: &[GamepadSnapshot]) {
    let json = snapshot_json(list);
    let realms: Vec<RealmId> = env(vm).windows.borrow().iter().map(|w| w.realm).collect();
    for realm in realms {
        let arg = Value::str(&json);
        call_hook(vm, realm, "gamepad:gamepads", &[arg]);
    }
}

/// An event listener for `gamepadconnected` / `gamepaddisconnected` was
/// added to a window: the page wants the pads.
pub(crate) fn listener_added(vm: &mut Vm, type_: &str) {
    if !matches!(type_, "gamepadconnected" | "gamepaddisconnected") {
        return;
    }
    if env(vm).state.borrow().gamepads_watched {
        return;
    }
    let realm = vm.realm;
    call_hook(vm, realm, "gamepad:gamepadListener", &[]);
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("watch", 0, n_watch),
    ("effect", 8, n_effect),
    ("hook", 2, n_hook),
    ("policyAllowed", 2, crate::browser::n_policy_allowed),
    ("fullyActive", 0, crate::locks::n_fully_active),
    ("trusted", 1, crate::view::n_trusted),
    ("dispatch", 2, crate::view::n_dispatch),
];

/// Runs [`GAMEPAD_PRELUDE`] in the current (window) realm.
pub(crate) fn install_gamepad_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:gamepad", GAMEPAD_PRELUDE, NATIVES);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_and_effects_are_checked() {
        let mut p = GamepadSnapshot {
            index: 0,
            id: "Pad".into(),
            standard: true,
            axes: vec![0.0, 0.5],
            buttons: vec![(true, true, 1.0)],
            dual_rumble: true,
            trigger_rumble: false,
        };
        assert!(p.valid());
        let json = snapshot_json(std::slice::from_ref(&p));
        assert!(json.contains("\"mapping\":\"standard\""), "{json}");
        assert!(json.contains("dual-rumble"), "{json}");
        p.axes.push(f64::NAN);
        assert!(!p.valid());
        assert_eq!(snapshot_json(&[p]), "[]");
        let e = GamepadEffect {
            index: 1,
            kind: "dual-rumble".into(),
            strong: 1.0,
            duration_ms: 4000,
            start_delay_ms: 1000,
            ..GamepadEffect::default()
        };
        assert!(e.valid());
        assert!(
            !GamepadEffect {
                duration_ms: 4001,
                ..e.clone()
            }
            .valid()
        );
        assert!(
            !GamepadEffect {
                kind: "x".into(),
                ..e
            }
            .valid()
        );
    }
}
