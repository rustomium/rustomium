//! Vibration and Web Share (`navigator.vibrate()`, `navigator.share()`,
//! `navigator.canShare()`): the native half of [`SHARE_PRELUDE`]. Shares
//! go to the browser ([`crate::browser::BrowserRequest::Share`]).

use oxide_js::vm::{CallCtx, JsResult, Value, Vm};

/// The script-facing implementation, in JavaScript.
pub const SHARE_PRELUDE: &str = include_str!("share.js");

/// `N.sticky()`: whether the page has sticky user activation.
pub(crate) fn n_sticky(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Bool(
        crate::view::host_of(vm).is_some_and(|h| h.has_sticky_activation()),
    ))
}

/// `N.share(title, text, url, callback)`: asks the browser to share;
/// `callback(shared)` gets the outcome. Returns whether it went.
fn n_share(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let cap = |s: String, n: usize| s.chars().take(n).collect::<String>();
    let title = cap(vm.to_string(&c.arg(0))?.to_rust_string(), 1024);
    let text = cap(vm.to_string(&c.arg(1))?.to_rust_string(), 64 * 1024);
    let url = vm.to_string(&c.arg(2))?.to_rust_string();
    if url.len() > 8192 {
        return Ok(Value::Bool(false));
    }
    let request = crate::browser::BrowserRequest::Share { title, text, url };
    Ok(Value::Bool(crate::browser::request_with_callback(
        vm,
        request,
        c.arg(3),
    )))
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("sticky", 0, n_sticky),
    ("share", 4, n_share),
    ("activation", 1, crate::browser::n_activation),
    ("fullyActive", 0, crate::locks::n_fully_active),
    ("policyAllowed", 2, crate::browser::n_policy_allowed),
    ("baseUrl", 0, crate::mediasession::n_base_url),
];

/// Runs [`SHARE_PRELUDE`] in the current (window) realm.
pub(crate) fn install_share_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:share", SHARE_PRELUDE, NATIVES);
}
