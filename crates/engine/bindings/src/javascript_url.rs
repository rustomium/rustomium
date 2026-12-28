//! `javascript:` URLs: navigating to one runs its script in the document
//! that is there, and shows the string it results in, if it does.
//!
//! Spec: <https://html.spec.whatwg.org/multipage/browsing-the-web.html#navigate-to-a-javascript:-url>

use oxide_js::vm::eval::ScriptError;
use oxide_js::vm::{CallCtx, JsResult, RealmId, Value, Vm};
use rustomium_dom::NodeId;

use crate::frames::{window_for_document, window_for_frame, window_for_global, window_for_realm};
use crate::generated::DocumentMethods;
use crate::navigation::NavParams;
use crate::state::env;

/// Whether `url`, absolute and as the URL parser writes it, is one.
pub(crate) fn is_one(url: &str) -> bool {
    url.starts_with("javascript:")
}

/// Navigates the frame `frame`, or without one the top-level window, to the
/// `javascript:` URL `url`: a task runs it, if who navigates may.
/// The frame element gets its `load` event if this is its first URL
/// (`initial`), whatever comes of it, else if it has a new document.
pub(crate) fn navigate(
    vm: &mut Vm,
    frame: Option<NodeId>,
    url: &str,
    params: &NavParams,
    initial: bool,
) {
    let env = env(vm);
    // Who navigates: the document of the element, or the script.
    let source = params
        .source_element
        .and_then(|e| {
            let document = env.dom.borrow().node_document(e);
            window_for_document(&env, document)
        })
        .or_else(|| params.initiator.and_then(|r| window_for_realm(&env, r)))
        .or_else(|| crate::frames::incumbent(vm))
        .or_else(|| window_for_realm(&env, vm.realm));
    let target = match frame {
        Some(f) => window_for_frame(&env, f),
        None => env.windows.borrow().first().cloned(),
    };
    let (Some(source), Some(target)) = (source, target) else {
        return;
    };
    let f = vm.new_native_with_slots(
        "javascript URL",
        0,
        run,
        false,
        vec![
            Value::Object(source.global),
            Value::Object(target.global),
            Value::str(url),
            Value::Bool(initial),
        ],
    );
    if frame.is_some() {
        let windows = env.windows.borrow();
        if let Some(w) = windows.iter().find(|w| w.global == target.global) {
            w.script_url.set(Some(f));
        }
    }
    crate::workers::queue_task(vm, Value::Object(f), Vec::new());
}

/// The task of [`navigate`].
fn run(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let slots = vm.native_slots(c.callee).to_vec();
    let shown = run_url(vm, &slots)?;
    let env = env(vm);
    if (shown || matches!(slots.get(3), Some(Value::Bool(true))))
        && let Some(Value::Object(target)) = slots.get(1)
        && let Some(frame) = window_for_global(&env, *target).and_then(|w| w.frame)
        // (The `load` event comes with what a form submitted since shows.)
        && !crate::submission::is_planned(&env, Some(frame))
        && let Some(h) = env.hooks()
    {
        h.frame_loaded(vm, frame);
    }
    Ok(Value::Undefined)
}

/// Whether there is a new document.
fn run_url(vm: &mut Vm, slots: &[Value]) -> JsResult<bool> {
    let (Some(Value::Object(source)), Some(Value::Object(target)), Some(Value::String(url))) =
        (slots.first(), slots.get(1), slots.get(2))
    else {
        return Ok(false);
    };
    let env = env(vm);
    let (Some(source), Some(target)) = (
        window_for_global(&env, *source),
        window_for_global(&env, *target),
    ) else {
        return Ok(false);
    };
    // A document of another process has another origin.
    if target.remote.get() != 0 || *source.origin.borrow() != *target.origin.borrow() {
        return Ok(false);
    }
    let mut url = url.to_rust_string();
    if !crate::trusted_types::allow_javascript_url(vm, source.realm, &mut url)? {
        return Ok(false);
    }
    // The policies of who navigates, then those of the document that is there.
    let element = target
        .frame
        .filter(|_| matches!(slots.get(3), Some(Value::Bool(true))));
    if crate::csp::javascript_url(vm, source.realm, element, &url)
        || (source.global != target.global
            && crate::csp::javascript_url(vm, target.realm, None, &url))
    {
        return Ok(false);
    }
    // (A default policy that was asked may have removed the frame.)
    if target
        .frame
        .is_some_and(|f| window_for_frame(&env, f).is_none_or(|w| w.global != target.global))
    {
        return Ok(false);
    }
    let Some(document) = target.document.get() else {
        return Ok(false);
    };
    if !target.sandbox.get().allows_scripts() {
        return Ok(false);
    }
    let source = rustomium_url::percent::percent_decode_str(&url["javascript:".len()..]);
    match evaluate(vm, &source, target.realm)? {
        // (A form was submitted since, often by the script: that is shown.)
        Some(_) if crate::submission::is_planned(&env, target.frame) => Ok(false),
        Some(html) => show(vm, document, html).map(|()| true),
        None => Ok(false),
    }
}

/// Runs `source` as a classic script in `realm`; the string it results in.
fn evaluate(vm: &mut Vm, source: &str, realm: RealmId) -> JsResult<Option<String>> {
    let saved = std::mem::replace(&mut vm.realm, realm);
    let result = match vm.eval_script_in(source, realm) {
        Ok(Value::String(s)) => Ok(Some(s.to_rust_string())),
        Ok(_) => Ok(None),
        Err(ScriptError::Syntax(message)) => {
            crate::dom::events::report_error_message(vm, &message).map(|()| None)
        }
        Err(ScriptError::Throw(t)) => crate::dom::events::report_exception(vm, t).map(|()| None),
    };
    vm.realm = saved;
    result
}

/// The document is replaced by one with this content, at the same URL and
/// with the same policies.
fn show(vm: &mut Vm, document: NodeId, html: String) -> JsResult<()> {
    if !env(vm).dom.borrow().contains(document) {
        return Ok(());
    }
    <crate::Imp as DocumentMethods>::open(vm, document, None, None)?;
    crate::dom::document::document_write(vm, document, html)?;
    <crate::Imp as DocumentMethods>::close(vm, document)
}
