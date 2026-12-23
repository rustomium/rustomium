//! The host bridge: lets page JavaScript call functions of the embedding
//! application, receive messages from it, and lets the embedder evaluate
//! scripts and get their results (used by `rustomium-webview`).
//!
//! [`install_host_bridge`] defines a global object (by default
//! `window.rustomium`) in the main window realm, before page scripts run:
//!
//! - `invoke(name, args)` → `Promise`: `args` is serialized as JSON and
//!   handed to the embedder ([`HostCall::Invoke`]); the embedder answers
//!   through the `hostReply` prelude hook (`(id, ok, json_or_error)`),
//!   which resolves the promise with the parsed JSON or rejects it with an
//!   `Error`.
//! - `postMessage(data)`: a JSON message to the embedder
//!   ([`HostCall::Message`]).
//! - `addEventListener("message", f)` / `onmessage`: messages from the
//!   embedder, delivered through the `hostMessage` hook (`(json)`) as
//!   `MessageEvent`s whose `data` is the parsed value.
//!
//! The `hostEval` hook (`(id, source)`) evaluates a classic script in the
//! global scope (indirect `eval`), awaits the value if it is a promise and
//! reports the JSON result or the error ([`HostCall::EvalResult`]).
//!
//! Everything a page can reach is what the embedder chose to expose: the
//! natives are not visible to page scripts, and every call is checked by
//! the embedder ([`crate::ViewHost::host_call`]), which knows the
//! document's URL and decides by origin.

use oxide_js::vm::shape::attrs;
use oxide_js::vm::{CallCtx, JsResult, PropertyKey, Value, Vm};

/// The default name of the bridge's global object.
pub const DEFAULT_GLOBAL: &str = "rustomium";

/// Longest handler name accepted from a page.
pub const MAX_NAME_LEN: usize = 256;
/// Largest JSON payload accepted from a page (arguments, messages, results).
pub const MAX_PAYLOAD_LEN: usize = 16 * 1024 * 1024;
/// Longest error description reported for a failed evaluation.
const MAX_ERROR_LEN: usize = 4096;

/// A call from page JavaScript to the embedder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostCall {
    /// `invoke(name, args)`: answer with the `hostReply` hook.
    Invoke {
        /// Request id (per document).
        id: u64,
        /// The handler name.
        name: String,
        /// The arguments, as JSON.
        args: String,
    },
    /// `postMessage(data)`.
    Message {
        /// The message, as JSON.
        data: String,
    },
    /// The outcome of a `hostEval` request: the value as JSON, or the
    /// error's description.
    EvalResult {
        /// The id given to `hostEval`.
        id: u64,
        /// Result.
        result: Result<String, String>,
    },
}

/// The script-facing part.
pub const HOST_BRIDGE_JS: &str = include_str!("host_bridge.js");

/// Whether `name` can be used as the bridge's global (an ASCII identifier).
pub fn valid_global_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 64
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

fn string(vm: &mut Vm, v: &Value) -> JsResult<String> {
    Ok(vm.to_string(v)?.to_rust_string())
}

fn truncate(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

/// `N.call(kind, id, a, b)`: forwards a [`HostCall`] to the embedder;
/// returns whether it accepted it.
fn n_call(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let kind = string(vm, &c.arg(0))?;
    let id = vm.to_number(&c.arg(1))?;
    let id = if id.is_finite() && id >= 0.0 {
        id as u64
    } else {
        0
    };
    let call = match kind.as_str() {
        "invoke" => {
            let name = string(vm, &c.arg(2))?;
            let args = string(vm, &c.arg(3))?;
            if name.len() > MAX_NAME_LEN || args.len() > MAX_PAYLOAD_LEN {
                return Ok(Value::Bool(false));
            }
            HostCall::Invoke { id, name, args }
        }
        "message" => {
            let data = string(vm, &c.arg(2))?;
            if data.len() > MAX_PAYLOAD_LEN {
                return Ok(Value::Bool(false));
            }
            HostCall::Message { data }
        }
        "eval" => {
            let ok = c.arg(2).to_boolean();
            let text = string(vm, &c.arg(3))?;
            let result = if !ok {
                Err(truncate(text, MAX_ERROR_LEN))
            } else if text.len() > MAX_PAYLOAD_LEN {
                Err("the result is too large".to_owned())
            } else {
                Ok(text)
            };
            HostCall::EvalResult { id, result }
        }
        _ => return Ok(Value::Bool(false)),
    };
    let accepted = crate::view::host_of(vm).is_some_and(|h| h.host_call(call));
    Ok(Value::Bool(accepted))
}

/// `N.eval(source)`: evaluates a script of the embedder, which the page's
/// Content Security Policy does not apply to.
fn n_eval(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let source = vm.to_string(&c.arg(0))?;
    vm.indirect_eval_unchecked(&source)
}

/// Installs the bridge under `global` (see the module documentation) in
/// the current realm, which must be the main window's. Invalid names are
/// replaced by [`DEFAULT_GLOBAL`]. Failures are reported to the console.
pub fn install_host_bridge(vm: &mut Vm, global: &str) {
    let global = if valid_global_name(global) {
        global
    } else {
        DEFAULT_GLOBAL
    };
    let natives = vm.new_object();
    vm.root(&Value::Object(natives));
    let list: [(&'static str, u32, oxide_js::vm::NativeFn); 3] = [
        ("call", 4, n_call),
        ("eval", 1, n_eval),
        ("setHook", 2, crate::view::n_set_hook),
    ];
    for (name, len, f) in list {
        let func = vm.new_native(PropertyKey::from_static(name), len, f, false);
        vm.define_value(
            natives,
            PropertyKey::from_static(name),
            Value::Object(func),
            attrs::WEC,
        );
    }
    let saved_path = std::mem::replace(&mut vm.script_path, "rustomium:host-bridge".into());
    let realm = vm.realm;
    let f = vm.eval_script_in(HOST_BRIDGE_JS, realm);
    vm.script_path = saved_path;
    let failure = match f {
        Ok(f) => match vm.call(
            &f,
            Value::Undefined,
            &[Value::Object(natives), Value::str(global)],
        ) {
            Ok(_) => None,
            Err(oxide_js::vm::Throw::Value(v)) => Some(crate::dom::events::describe(vm, &v)),
            Err(oxide_js::vm::Throw::Halt(h)) => Some(format!("{h:?}")),
        },
        Err(oxide_js::vm::eval::ScriptError::Syntax(m)) => Some(m),
        Err(oxide_js::vm::eval::ScriptError::Throw(_)) => Some("exception".into()),
    };
    if let Some(msg) = failure {
        crate::dom::window::console_message(vm, "error", &format!("host bridge failed: {msg}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_names() {
        assert!(valid_global_name("rustomium"));
        assert!(valid_global_name("_app$1"));
        assert!(!valid_global_name("1x"));
        assert!(!valid_global_name("a.b"));
        assert!(!valid_global_name(""));
    }

    #[test]
    fn truncation_keeps_char_boundaries() {
        assert_eq!(truncate("ééé".into(), 3), "é");
        assert_eq!(truncate("abc".into(), 10), "abc");
    }
}
