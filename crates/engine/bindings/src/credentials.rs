//! Credential Management (`navigator.credentials`, `PasswordCredential`,
//! `FederatedCredential`) and Web Authentication (`PublicKeyCredential`):
//! the native half of [`CREDENTIALS_PRELUDE`]. Ceremonies go to the
//! browser ([`crate::browser::BrowserRequest::WebAuthn`]), which checks the
//! caller and the relying party ID again and talks to the authenticators
//! (`rustomium_features::webauthn`).

use oxide_js::vm::{CallCtx, JsResult, Value, Vm};
use rustomium_url::{Host, Url};

use crate::state::env;

/// The script-facing implementation, in JavaScript.
pub const CREDENTIALS_PRELUDE: &str = include_str!("credentials.js");

/// The globals of [`CREDENTIALS_PRELUDE`] (window realms, secure contexts).
pub const GLOBALS: &[&str] = &[
    "Credential",
    "CredentialsContainer",
    "PasswordCredential",
    "FederatedCredential",
    "PublicKeyCredential",
    "AuthenticatorResponse",
    "AuthenticatorAttestationResponse",
    "AuthenticatorAssertionResponse",
];

fn string(vm: &mut Vm, v: &Value) -> JsResult<String> {
    Ok(vm.to_string(v)?.to_rust_string())
}

/// The running document's origin, as scripts see it.
fn origin(vm: &Vm) -> String {
    let (origin, _) = crate::browser::document_origins(vm);
    crate::frames::display_origin(&origin).to_owned()
}

/// The origin's host, when it is a domain.
fn effective_domain(vm: &Vm) -> Option<Host> {
    let url = Url::parse(&origin(vm)).ok()?;
    match url.host()? {
        h @ Host::Domain(_) => Some(h.clone()),
        _ => None,
    }
}

/// Whether the running document is same-origin with all its ancestors.
fn same_origin_with_ancestors(vm: &Vm) -> bool {
    let env = env(vm);
    if crate::oopif::context(&env).is_some() {
        return false;
    }
    let Some(mut w) = crate::frames::current_window(vm) else {
        return false;
    };
    let own = w.origin.borrow().clone();
    for _ in 0..=crate::frames::MAX_FRAME_DEPTH {
        let Some(parent) = w.parent else {
            return true;
        };
        let Some(pw) = crate::frames::window_for_global(&env, parent) else {
            return false;
        };
        if *pw.origin.borrow() != own {
            return false;
        }
        w = pw;
    }
    false
}

/// `N.secure()`: whether the realm is a secure context.
fn n_secure(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let realm = vm.realm;
    Ok(Value::Bool(crate::crypto::is_secure_context(vm, realm)))
}

/// `N.origin()`: the document's origin (`null` if opaque).
fn n_origin(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::str(&origin(vm)))
}

/// `N.effectiveDomain()`: the origin's domain (`''`: none, such as an IP
/// address or an opaque origin).
fn n_effective_domain(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::str(&match effective_domain(vm) {
        Some(Host::Domain(d)) => d,
        _ => String::new(),
    }))
}

/// `N.rpIdOk(rpId)`: whether `rpId` is the effective domain or a
/// registrable domain suffix of it.
fn n_rp_id_ok(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let rp_id = string(vm, &c.arg(0))?;
    let ok = !rp_id.contains([':', '/', ' '])
        && effective_domain(vm)
            .and_then(|h| h.registrable_domain_suffix(&rp_id))
            .is_some_and(|h| matches!(h, Host::Domain(d) if d == rp_id.to_ascii_lowercase()));
    Ok(Value::Bool(ok))
}

/// `N.sameOriginWithAncestors()`.
fn n_same_origin_with_ancestors(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Bool(same_origin_with_ancestors(vm)))
}

/// `N.policy(feature)`: whether permissions policy allows `feature` in the
/// running document.
fn n_policy(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let feature = string(vm, &c.arg(0))?;
    Ok(Value::Bool(crate::browser::current_policy_allows(
        vm, &feature,
    )))
}

/// `N.webauthn(op, json, callback)`: a ceremony (`create`, `get`), a
/// relying party's signal (`signal`) or a question (`uvpaa`) for the browser; `callback(json)` gets the result
/// or `{error: [name, message]}`. Returns whether it went.
fn n_webauthn(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let op = string(vm, &c.arg(0))?;
    let options = string(vm, &c.arg(1))?;
    if !matches!(op.as_str(), "create" | "get" | "uvpaa" | "signal") || options.len() > 256 * 1024 {
        return Ok(Value::Bool(false));
    }
    let (o, top) = crate::browser::document_origins(vm);
    let request = crate::browser::BrowserRequest::WebAuthn {
        op,
        origin: crate::frames::display_origin(&o).to_owned(),
        top_origin: crate::frames::display_origin(&top).to_owned(),
        cross_origin: !same_origin_with_ancestors(vm),
        options,
    };
    Ok(Value::Bool(crate::browser::request_with_callback(
        vm,
        request,
        c.arg(2),
    )))
}

/// `N.webauthnCancel()`: cancels the page's ceremony.
fn n_webauthn_cancel(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    crate::browser::notify_browser(vm, crate::browser::BrowserRequest::WebAuthnCancel);
    Ok(Value::Undefined)
}

/// `N.storePassword(id, password)`: offers to save a sign-in (the
/// password manager's checks apply: top-level documents only).
fn n_store_password(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let username = string(vm, &c.arg(0))?;
    let password = string(vm, &c.arg(1))?;
    if username.len() > 4096 || password.len() > 4096 || password.is_empty() {
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(crate::browser::notify_browser(
        vm,
        crate::browser::BrowserRequest::StorePassword { username, password },
    )))
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("secure", 0, n_secure),
    ("origin", 0, n_origin),
    ("effectiveDomain", 0, n_effective_domain),
    ("rpIdOk", 1, n_rp_id_ok),
    ("sameOriginWithAncestors", 0, n_same_origin_with_ancestors),
    ("policy", 1, n_policy),
    ("activation", 1, crate::browser::n_activation),
    ("fullyActive", 0, crate::locks::n_fully_active),
    ("webauthn", 3, n_webauthn),
    ("webauthnCancel", 0, n_webauthn_cancel),
    ("storePassword", 2, n_store_password),
];

/// Runs [`CREDENTIALS_PRELUDE`] in the current (window) realm.
pub(crate) fn install_credentials_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:credentials", CREDENTIALS_PRELUDE, NATIVES);
}
