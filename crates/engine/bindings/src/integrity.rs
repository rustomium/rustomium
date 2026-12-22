//! Subresource Integrity: the `integrity` metadata of `fetch()`, `<script>`,
//! `<link rel=stylesheet>` and import maps, checked against the bytes of a
//! response before anything uses them, and the `Integrity-Policy` of
//! documents and workers.
//!
//! - **Metadata.** A response is refused when it does not match, and when it
//!   is opaque: a page may not learn about a cross-origin resource by
//!   guessing its digest, so the check needs CORS. Digests are checked here
//!   ([`check`]); public keys by the network service, which sees the
//!   response's headers (`FetchRequest::signed_by`).
//! - **Policies.** The embedder gives each document's policies with its
//!   response ([`set_policies`]); documents without a response of their own
//!   (`about:blank`, `srcdoc`, `blob:`) have their parent's. Every request
//!   for a script or a style sheet asks [`blocks`].
//! - **Reports.** Violations wait for a task ([`deliver_reports`]) that hands
//!   them to the `ReportingObserver`s of the realm ([`REPORTING_PRELUDE`])
//!   and posts them to the policy's endpoints.
//!
//! <https://w3c.github.io/webappsec-subresource-integrity/>,
//! <https://w3c.github.io/reporting/>

use std::collections::VecDeque;
use std::rc::Rc;

use oxide_js::vm::{CallCtx, JsResult, RealmId, Value, Vm};
use rustomium_dom::NodeId;
use rustomium_integrity::Metadata;
pub use rustomium_integrity::policy::{Destination, Policies};
use rustomium_integrity::policy::{IntegrityPolicy, strip_for_reports};

use crate::state::{Env, env};
use crate::view::NetRequest;

/// `ReportingObserver`, in JavaScript.
pub const REPORTING_PRELUDE: &str = include_str!("reporting.js");

/// The realm hook that gets the reports.
const HOOK: &str = "report";

/// The type of the reports of violated policies.
const VIOLATION: &str = "integrity-violation";

/// Reports kept for observers with `buffered`, per type and realm.
const MAX_BUFFERED: usize = 100;

/// Whether `bytes`, which came with no signature, match `metadata`.
pub fn matches(metadata: &str, bytes: &[u8]) -> bool {
    Metadata::parse(metadata).matches(bytes, &[])
}

/// Checks the response of a request with integrity `metadata` (Fetch "main
/// fetch"): `Err` is why it must be treated as a network error, for the
/// console. Empty metadata accepts every response. The signatures the
/// metadata may ask for were checked by whoever fetched the response.
pub fn check(metadata: &str, url: &str, opaque: bool, body: &[u8]) -> Result<(), String> {
    if metadata.is_empty() {
        Ok(())
    } else if opaque {
        Err(format!(
            "Subresource Integrity: the resource '{url}' has an integrity attribute, but the \
             request was not made with CORS. The resource has been blocked because its integrity \
             cannot be checked."
        ))
    } else if Metadata::parse(metadata).digests_match(body) {
        Ok(())
    } else {
        Err(format!(
            "Subresource Integrity: none of the digests in the integrity metadata of '{url}' \
             match its content. The resource has been blocked."
        ))
    }
}

/// Checks integrity `metadata` for a response that cannot be signed (a
/// `data:` URL): `Err` if it lists keys.
pub fn check_unsigned(metadata: &str, url: &str) -> Result<(), String> {
    if metadata.is_empty() || Metadata::parse(metadata).keys().is_empty() {
        return Ok(());
    }
    let scheme = url.split(':').next().unwrap_or_default();
    Err(format!(
        "Subresource Integrity: a {scheme}: resource has no signature, which its integrity \
         metadata asks for. The resource has been blocked."
    ))
}

/// `N.integrityError(metadata, url, body)`: why the response of a `fetch()`
/// must be refused, or `undefined`. `body` is an `ArrayBuffer`, or `null` for
/// a response without a readable body.
pub(crate) fn n_integrity_error(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let metadata = vm.to_string(&c.arg(0))?.to_rust_string();
    let url = vm.to_string(&c.arg(1))?.to_rust_string();
    let body = c.arg(2);
    let opaque = matches!(body, Value::Null | Value::Undefined);
    let bytes = crate::view::bytes_of(vm, &body)?.unwrap_or_default();
    Ok(match check(&metadata, &url, opaque, &bytes) {
        Ok(()) => Value::Undefined,
        Err(why) => Value::str(&why),
    })
}

// ---------------------------------------------------------------- policies

/// Whose policy: a document's, or (`None`) the worker's.
pub type Owner = Option<NodeId>;

/// A violation on its way to observers and endpoints.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Report {
    owner: Owner,
    document_url: String,
    blocked_url: String,
    destination: &'static str,
    report_only: bool,
    endpoints: Vec<String>,
}

/// The integrity policies of the documents of a runtime, and the reports of
/// their violations.
#[derive(Debug, Default)]
pub struct PolicyState {
    /// Only those that ask for something.
    policies: Vec<(Owner, Rc<Policies>)>,
    queued: VecDeque<Report>,
    /// The delivered reports, for observers with `buffered`.
    buffered: Vec<(RealmId, Report)>,
}

impl PolicyState {
    /// Forgets the buffered reports of a realm that is gone.
    pub(crate) fn discard_realm(&mut self, realm: RealmId) {
        self.buffered.retain(|(r, _)| *r != realm);
    }
}

/// Sets the policies of `owner` (its response's headers).
pub fn set_policies(env: &Env, owner: Owner, policies: Policies) {
    if policies.is_empty() {
        return;
    }
    let mut st = env.state.borrow_mut();
    let list = &mut st.integrity.policies;
    let dom = env.dom.borrow();
    // (The documents that are gone go with the next one.)
    list.retain(|(o, _)| *o != owner && o.is_none_or(|d| dom.contains(d)));
    list.push((owner, Rc::new(policies)));
}

/// The URL of a document, or the worker's.
/// The URL of the document (or worker) `owner`.
pub fn url_of(env: &Env, owner: Owner) -> String {
    match owner {
        Some(doc) => env
            .dom
            .borrow()
            .document_data(doc)
            .and_then(|d| d.url.as_deref().map(str::to_owned))
            .unwrap_or_else(|| "about:blank".to_owned()),
        None => env.url.borrow().clone(),
    }
}

/// The policies in force for `owner`: its own, or those its parent's
/// document has if it came with no response (without the parent's reporting
/// endpoints, which are not inherited).
pub fn policies_of(env: &Env, owner: Owner) -> Option<Rc<Policies>> {
    // Almost every page: nothing to look for.
    if env.state.borrow().integrity.policies.is_empty() {
        return None;
    }
    let mut current = owner;
    loop {
        let found = env
            .state
            .borrow()
            .integrity
            .policies
            .iter()
            .find(|(o, _)| *o == current)
            .map(|(_, p)| p.clone());
        if let Some(p) = found {
            return Some(if current == owner {
                p
            } else {
                Rc::new(Policies {
                    endpoints: Vec::new(),
                    ..(*p).clone()
                })
            });
        }
        let document = current?;
        let url = url_of(env, current);
        if !["about:", "blob:", "data:"]
            .iter()
            .any(|s| url.starts_with(s))
        {
            return None;
        }
        let parent = crate::frames::window_for_document(env, document)?.parent?;
        current = Some(
            env.windows
                .borrow()
                .iter()
                .find(|w| w.global == parent)?
                .document
                .get()?,
        );
    }
}

fn is_worker(env: &Env) -> bool {
    crate::workers::agent_of_env(env).is_some_and(|a| a.kind() != crate::workers::AgentKind::Window)
}

/// Whose request the import of a module by the script at `referrer` is: the
/// frame document that script runs in, else the page's own document.
pub fn owner_of_script(env: &Env, referrer: &str) -> Owner {
    match crate::frames::script_realm(env, referrer) {
        Some(realm) => owner_of_realm(env, realm),
        None if is_worker(env) => None,
        None => env.document.get(),
    }
}

/// The document whose window `realm` is, or the worker.
pub fn owner_of_realm(env: &Env, realm: RealmId) -> Owner {
    if is_worker(env) {
        return None;
    }
    env.windows
        .borrow()
        .iter()
        .find(|w| w.realm == realm)
        .and_then(|w| w.document.get())
        .or(env.document.get())
}

/// Whether the integrity policy of `owner` blocks a request for `url` made
/// with CORS or not and with this `integrity` metadata; what violates it is
/// reported ([`deliver_reports`]).
pub fn blocks(
    env: &Env,
    owner: Owner,
    destination: Destination,
    url: &str,
    cors: bool,
    integrity: &str,
) -> bool {
    let Some(policies) = policies_of(env, owner) else {
        return false;
    };
    let (enforced, report_only) = policies.verdict(destination, url, cors, integrity);
    let document_url = strip_for_reports(&url_of(env, owner));
    let report = |policy: &IntegrityPolicy, report_only: bool| {
        env.state.borrow_mut().integrity.queued.push_back(Report {
            owner,
            document_url: document_url.clone(),
            blocked_url: strip_for_reports(url),
            destination: destination.as_str(),
            report_only,
            endpoints: policies.endpoints_of(policy),
        });
    };
    if enforced {
        report(&policies.enforced, false);
        console_error(env, blocked_message(destination, url));
    }
    if report_only {
        report(&policies.report_only, true);
    }
    enforced
}

/// Whether the request the preload scanner found would be blocked (it is
/// reported when the parser gets there).
pub fn would_block(
    env: &Env,
    owner: Owner,
    destination: Destination,
    url: &str,
    cors: bool,
    integrity: &str,
) -> bool {
    policies_of(env, owner).is_some_and(|p| p.verdict(destination, url, cors, integrity).0)
}

/// Logs an error about a resource or script that was refused.
pub fn console_error(env: &Env, text: String) {
    let mut st = env.state.borrow_mut();
    if st.console_to_stderr {
        eprintln!("[console.error] {text}");
    }
    st.console.push(crate::state::ConsoleMessage {
        level: "error",
        text,
        source: None,
    });
}

/// What the console says about a request that was blocked.
fn blocked_message(destination: Destination, url: &str) -> String {
    format!(
        "The page's Integrity-Policy blocked the {} '{url}': it needs integrity metadata and a \
         CORS request.",
        match destination {
            Destination::Script => "script",
            Destination::Style => "style sheet",
        }
    )
}

// ----------------------------------------------------------------- reports

/// Whether [`deliver_reports`] has something to do.
pub fn has_reports(env: &Env) -> bool {
    !env.state.borrow().integrity.queued.is_empty()
}

/// A report as the prelude takes it: `[type, url, blockedURL, destination,
/// reportOnly]` (the report's URL is the `documentURL` too).
fn report_value(vm: &mut Vm, r: &Report) -> Value {
    Value::Object(vm.new_array(vec![
        Value::str(VIOLATION),
        Value::str(&r.document_url),
        Value::str(&r.blocked_url),
        Value::str(r.destination),
        Value::Bool(r.report_only),
    ]))
}

/// The task that delivers the reports queued so far, to the observers of
/// their realm and to their endpoints. Returns whether there were any.
pub fn deliver_reports(vm: &mut Vm) -> JsResult<bool> {
    let env = env(vm);
    let reports = std::mem::take(&mut env.state.borrow_mut().integrity.queued);
    let any = !reports.is_empty();
    for report in reports {
        send(vm, &report);
        let realm = match report.owner {
            Some(doc) => crate::frames::window_realm_for_document(&env, doc),
            None => Some(vm.realm),
        };
        // (A document that is gone has no observers.)
        let Some(realm) = realm else {
            continue;
        };
        {
            let mut st = env.state.borrow_mut();
            let buffered = &mut st.integrity.buffered;
            if buffered.iter().filter(|(r, _)| *r == realm).count() >= MAX_BUFFERED
                && let Some(i) = buffered.iter().position(|(r, _)| *r == realm)
            {
                buffered.remove(i);
            }
            buffered.push((realm, report.clone()));
        }
        let Some(hook) = crate::frames::realm_hook(vm, realm, HOOK) else {
            continue;
        };
        let value = report_value(vm, &report);
        vm.root(&value);
        let saved = std::mem::replace(&mut vm.realm, realm);
        let result = vm.call(&hook, Value::Undefined, &[value]);
        vm.realm = saved;
        match result {
            Ok(_) => {}
            Err(oxide_js::vm::Throw::Halt(h)) => return Err(oxide_js::vm::Throw::Halt(h)),
            Err(t) => crate::dom::events::report_exception(vm, t)?,
        }
    }
    Ok(any)
}

/// Posts a report to its endpoints ("attempt to deliver reports to
/// endpoint"); nobody waits for the answers.
fn send(vm: &mut Vm, report: &Report) {
    let Some(host) = crate::view::host_of(vm) else {
        return;
    };
    for endpoint in &report.endpoints {
        let body = serde_json::json!([{
            "age": 0,
            "type": VIOLATION,
            "url": report.document_url,
            "user_agent": rustomium_base::user_agent(),
            "body": {
                "documentURL": report.document_url,
                "blockedURL": report.blocked_url,
                "destination": report.destination,
                "reportOnly": report.report_only,
            },
        }]);
        let id = {
            let env = env(vm);
            let mut st = env.state.borrow_mut();
            st.next_net_id += 1;
            st.next_net_id
        };
        // (An answer without a callback is dropped.)
        host.net_request(
            id,
            NetRequest {
                method: "POST".into(),
                url: endpoint.clone(),
                headers: vec![("content-type".into(), "application/reports+json".into())],
                body: Some(body.to_string().into_bytes()),
                mode: "cors".into(),
                credentials: "same-origin".into(),
                client: url_of(&env(vm), report.owner),
                skip_service_worker: true,
                ..NetRequest::default()
            },
        );
    }
}

/// `N.buffered()`: the reports the realm got so far.
fn n_buffered(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let realm = vm.realm;
    let reports: Vec<Report> = env(vm)
        .state
        .borrow()
        .integrity
        .buffered
        .iter()
        .filter(|(r, _)| *r == realm)
        .map(|(_, r)| r.clone())
        .collect();
    let mut values = Vec::with_capacity(reports.len());
    for r in &reports {
        let value = report_value(vm, r);
        vm.root(&value);
        values.push(value);
    }
    Ok(Value::Object(vm.new_array(values)))
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("queueTask", 1, crate::storage::n_queue_task),
    ("registerHook", 2, crate::frames::n_register_realm_hook),
    ("buffered", 0, n_buffered),
];

/// Runs [`REPORTING_PRELUDE`] in the current realm.
pub(crate) fn install_reporting_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:reporting", REPORTING_PRELUDE, NATIVES);
}

#[cfg(test)]
mod tests {
    use super::*;

    // Digests of "alert('Hello, world.');" (the specification's example).
    const BODY: &[u8] = b"alert('Hello, world.');";
    const SHA384: &str = "sha384-H8BRh8j48O9oYatfu5AZzq6A9RINhZO5H16dQZngK7T62em8MUt1FLm52t+eX6xO";
    const KEY: &str = "ed25519-JrQLj5P/89iXES9+vFgrIy29clF9CC/oPPsw3c5D0bs=";

    #[test]
    fn opaque_responses_are_refused() {
        assert!(check("", "u", true, b"").is_ok());
        assert!(check(SHA384, "u", false, BODY).is_ok());
        assert!(check(SHA384, "u", true, BODY).is_err());
        assert!(check(SHA384, "u", false, b"x").is_err());
    }

    #[test]
    fn keys_are_the_fetchers_business() {
        assert!(check(KEY, "u", false, BODY).is_ok());
        assert!(!matches(KEY, BODY), "nobody checked a signature");
        assert!(check(&format!("{KEY} {SHA384}"), "u", false, b"x").is_err());
    }
}
