//! The Cookie Store API (`cookieStore`) — the native half.
//!
//! The API is written in JavaScript ([`COOKIES_PRELUDE`]); it reads and
//! writes cookies through the same path as `document.cookie`
//! ([`crate::ViewHost::cookies`] / [`crate::ViewHost::set_cookie`]), so the
//! privileged side's checks (site lock, `HttpOnly`, `Secure`, prefixes)
//! apply to both. Cookie-averse documents (no browsing context, not
//! `http(s)`) see no cookies and cannot write any.

use oxide_js::vm::{CallCtx, JsResult, Value, Vm};

/// The script-facing implementation, in JavaScript.
pub const COOKIES_PRELUDE: &str = include_str!("cookies.js");

fn doc_url(vm: &Vm, v: &Value) -> Option<String> {
    let doc = crate::rt::wrap::node_of_value(vm, v)?;
    crate::dom::document::cookie_url(vm, doc)
}

/// `N.list(document)`: the document's cookies as
/// `[name, value, domain|null, path, expires|null, secure, sameSite,
/// partitioned]`.
fn n_list(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let (Some(url), Some(host)) = (doc_url(vm, &c.arg(0)), crate::view::host_of(vm)) else {
        return Ok(Value::Object(vm.new_array(Vec::new())));
    };
    let mut items = Vec::new();
    for ck in host.cookies(&url) {
        let name = Value::str(&ck.name);
        let value = Value::str(&ck.value);
        let domain = ck.domain.as_deref().map_or(Value::Null, Value::str);
        let path = Value::str(&ck.path);
        let expires = ck.expires_ms.map_or(Value::Null, Value::Number);
        let same_site = Value::str(&ck.same_site);
        let arr = vm.new_array(vec![
            name,
            value,
            domain,
            path,
            expires,
            Value::Bool(ck.secure),
            same_site,
            Value::Bool(ck.partitioned),
        ]);
        items.push(Value::Object(arr));
    }
    Ok(Value::Object(vm.new_array(items)))
}

/// `N.write(document, cookieString)`.
fn n_write(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let text = vm.to_string(&c.arg(1))?.to_rust_string();
    if let (Some(url), Some(host)) = (doc_url(vm, &c.arg(0)), crate::view::host_of(vm)) {
        host.set_cookie(&url, &text);
    }
    Ok(Value::Undefined)
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] =
    &[("list", 1, n_list), ("write", 2, n_write)];

/// Runs [`COOKIES_PRELUDE`] in the current realm.
pub(crate) fn install_cookies_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:cookies", COOKIES_PRELUDE, NATIVES);
}
