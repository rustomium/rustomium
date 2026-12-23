//! The Reporting API: reports about violated policies, on their way to the
//! `ReportingObserver`s of a realm ([`REPORTING_PRELUDE`]) and to the
//! endpoints the site names, and the `securitypolicyviolation` events.
//!
//! What finds a violation [queues](queue) it; a task ([`deliver`]) does the
//! rest.
//!
//! <https://w3c.github.io/reporting/>

use std::collections::{HashSet, VecDeque};
use std::hash::{Hash, Hasher};

use oxide_js::vm::{CallCtx, JsResult, RealmId, Throw, Value, Vm};
use rustomium_dom::NodeId;
use serde_json::{Value as Json, json};

use crate::integrity::{Owner, url_of};
use crate::state::{Env, env};
use crate::view::NetRequest;

/// `ReportingObserver`, in JavaScript.
pub const REPORTING_PRELUDE: &str = include_str!("reporting.js");

/// The realm hook that gets the reports.
const HOOK: &str = "report";

/// The realm hook that fires `securitypolicyviolation`.
const VIOLATION_HOOK: &str = "violation";

/// Reports kept for observers with `buffered`, per type and realm.
const MAX_BUFFERED: usize = 100;

/// Reports waiting for their task: more are dropped (a page can make
/// violations faster than anyone reads them).
const MAX_QUEUED: usize = 2000;

/// A report as observers and endpoints get it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Report {
    /// Its type.
    pub(crate) kind: &'static str,
    /// The URL of the document or worker, stripped.
    pub(crate) url: String,
    /// The body: an object.
    pub(crate) body: Json,
}

/// What a violated Content Security Policy asks for besides the report.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Violation {
    /// The element at fault.
    pub(crate) element: Option<NodeId>,
    /// The URLs of `report-uri`.
    pub(crate) report_uri: Vec<String>,
    /// It is that of a document which is not shown: only the endpoints hear
    /// of it.
    pub(crate) elsewhere: bool,
}

/// A report that waits for its task.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Queued {
    pub(crate) owner: Owner,
    pub(crate) report: Report,
    /// Where the report is posted.
    pub(crate) endpoints: Vec<String>,
    /// For a violated Content Security Policy.
    pub(crate) violation: Option<Violation>,
}

/// The reports of a runtime.
#[derive(Debug, Default)]
pub(crate) struct ReportingState {
    queued: VecDeque<Queued>,
    /// The delivered reports, for observers with `buffered`.
    buffered: Vec<(RealmId, Report)>,
    /// Hashes of the violations that were posted.
    posted: HashSet<u64>,
}

impl ReportingState {
    /// Forgets the buffered reports of a realm that is gone.
    pub(crate) fn discard_realm(&mut self, realm: RealmId) {
        self.buffered.retain(|(r, _)| *r != realm);
    }

    /// How many reports wait.
    pub(crate) fn queued(&self) -> usize {
        self.queued.len()
    }

    /// The reports that wait, from the `from`th on.
    pub(crate) fn queued_since(&mut self, from: usize) -> impl Iterator<Item = &mut Queued> {
        self.queued.iter_mut().skip(from)
    }
}

/// Queues a report.
pub(crate) fn queue(env: &Env, item: Queued) {
    let mut st = env.state.borrow_mut();
    if st.reporting.queued.len() < MAX_QUEUED {
        st.reporting.queued.push_back(item);
    }
}

/// Whether [`deliver`] has something to do.
pub fn has_reports(env: &Env) -> bool {
    let st = env.state.borrow();
    !st.reporting.queued.is_empty() || st.csp.has_redirected() || st.csp.has_refused()
}

/// The task that delivers queued reports: those before the next violated
/// Content Security Policy, or that one (each has a task of its own).
/// Returns whether there were any.
pub fn deliver(vm: &mut Vm) -> JsResult<bool> {
    let env = env(vm);
    crate::csp::take_redirected(&env);
    let mut any = false;
    loop {
        let item = {
            let mut st = env.state.borrow_mut();
            match st.reporting.queued.front() {
                Some(i) if any && i.violation.is_some() => break,
                Some(_) => st.reporting.queued.pop_front(),
                None => None,
            }
        };
        let Some(item) = item else {
            // (Behind the violations.)
            any |= crate::csp::fire_refused(vm, &env)?;
            break;
        };
        any = true;
        deliver_one(vm, &env, &item)?;
        if item.violation.is_some() {
            break;
        }
    }
    Ok(any)
}

fn deliver_one(vm: &mut Vm, env: &Env, item: &Queued) -> JsResult<()> {
    post(vm, item);
    if item.violation.as_ref().is_some_and(|v| v.elsewhere) {
        return Ok(());
    }
    let realm = match item.owner {
        Some(doc) => crate::frames::window_realm_for_document(env, doc),
        None => Some(vm.realm),
    };
    // (A document that is gone has no observers.)
    let Some(realm) = realm else {
        return Ok(());
    };
    if let Some(v) = &item.violation {
        fire_violation(vm, env, realm, item, v)?;
    }
    {
        let mut st = env.state.borrow_mut();
        let buffered = &mut st.reporting.buffered;
        let same = |(r, b): &(RealmId, Report)| *r == realm && b.kind == item.report.kind;
        if buffered.iter().filter(|b| same(b)).count() >= MAX_BUFFERED
            && let Some(i) = buffered.iter().position(same)
        {
            buffered.remove(i);
        }
        buffered.push((realm, item.report.clone()));
    }
    if let Some(hook) = crate::frames::realm_hook(vm, realm, HOOK) {
        let value = report_value(vm, &item.report);
        call_hook(vm, realm, &hook, &[value])?;
    }
    Ok(())
}

/// Fires `securitypolicyviolation` at the element at fault if it is in the
/// document, else at the document or the worker's global object.
fn fire_violation(
    vm: &mut Vm,
    env: &Env,
    realm: RealmId,
    item: &Queued,
    violation: &Violation,
) -> JsResult<()> {
    let mut hook = crate::frames::realm_hook(vm, realm, VIOLATION_HOOK);
    if hook.is_none() && item.owner.is_none() {
        // A worker loads the event's interface when it needs it.
        crate::workers::lazy::load(vm, crate::workers::lazy::Lazy::Compat);
        hook = crate::frames::realm_hook(vm, realm, VIOLATION_HOOK);
    }
    let Some(hook) = hook else {
        return Ok(());
    };
    let target = match item.owner {
        Some(doc) => {
            let element = violation.element.filter(|&e| {
                let dom = env.dom.borrow();
                dom.contains(e) && dom.shadow_including_root(e) == doc
            });
            crate::rt::wrap_node(vm, element.unwrap_or(doc))
        }
        None => vm.realms[realm as usize].global,
    };
    vm.root(&Value::Object(target));
    let body = crate::inspector::json_to_js(vm, &item.report.body, 0);
    let Value::Object(event) = call_hook(vm, realm, &hook, &[body])? else {
        return Ok(());
    };
    vm.root(&Value::Object(event));
    // (No script runs now: promise jobs run after each listener.)
    let saved = std::mem::replace(&mut vm.realm, realm);
    let result = crate::dom::events::dispatch(vm, target, event);
    vm.realm = saved;
    result.map(drop)
}

/// Calls a function of a prelude in its realm; exceptions are reported.
fn call_hook(vm: &mut Vm, realm: RealmId, hook: &Value, args: &[Value]) -> JsResult<Value> {
    for a in args {
        vm.root(a);
    }
    let saved = std::mem::replace(&mut vm.realm, realm);
    let result = vm.call(hook, Value::Undefined, args);
    vm.realm = saved;
    match result {
        Ok(v) => Ok(v),
        Err(Throw::Halt(h)) => Err(Throw::Halt(h)),
        Err(t) => crate::dom::events::report_exception(vm, t).map(|()| Value::Undefined),
    }
}

/// A report as the prelude takes it: `[type, url, body]`.
fn report_value(vm: &mut Vm, r: &Report) -> Value {
    let body = crate::inspector::json_to_js(vm, &r.body, 0);
    vm.root(&body);
    Value::Object(vm.new_array(vec![Value::str(r.kind), Value::str(&r.url), body]))
}

/// Posts a report to its endpoints ("attempt to deliver reports to
/// endpoint") and to the URLs of `report-uri`; nobody waits for the
/// answers.
fn post(vm: &mut Vm, item: &Queued) {
    let Some(violation) = &item.violation else {
        return post_all(vm, item);
    };
    // The same violation of the same document is posted once, as in other
    // browsers: a loop would flood the site.
    if !(item.endpoints.is_empty() && violation.report_uri.is_empty()) {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (
            item.owner,
            item.report.body.to_string(),
            &violation.report_uri,
        )
            .hash(&mut h);
        item.endpoints.hash(&mut h);
        if env(vm)
            .state
            .borrow_mut()
            .reporting
            .posted
            .insert(h.finish())
        {
            post_all(vm, item);
        }
    }
}

fn post_all(vm: &mut Vm, item: &Queued) {
    if !item.endpoints.is_empty() {
        let body = json!([{
            "age": 0,
            "type": item.report.kind,
            "url": item.report.url,
            "user_agent": rustomium_base::user_agent(),
            "body": item.report.body,
        }]);
        for url in &item.endpoints {
            send(
                vm,
                item.owner,
                url,
                "application/reports+json",
                "cors",
                &body,
            );
        }
    }
    if let Some(v) = &item.violation
        && !v.report_uri.is_empty()
    {
        let body = csp_report(&item.report.body);
        for url in &v.report_uri {
            send(
                vm,
                item.owner,
                url,
                "application/csp-report",
                "no-cors",
                &body,
            );
        }
    }
}

/// The body `report-uri` gets ("obtain the deprecated serialization of
/// violation").
fn csp_report(body: &Json) -> Json {
    let text = |k: &str| body[k].as_str().unwrap_or_default().to_owned();
    let mut r = json!({
        "document-uri": text("documentURL"),
        "referrer": text("referrer"),
        "blocked-uri": text("blockedURL"),
        "effective-directive": text("effectiveDirective"),
        "violated-directive": text("effectiveDirective"),
        "original-policy": text("originalPolicy"),
        "disposition": text("disposition"),
        "status-code": body["statusCode"],
        "script-sample": text("sample"),
    });
    if !body["sourceFile"].is_null() {
        r["source-file"] = body["sourceFile"].clone();
        r["line-number"] = body["lineNumber"].clone();
        r["column-number"] = body["columnNumber"].clone();
    }
    json!({ "csp-report": r })
}

fn send(vm: &mut Vm, owner: Owner, url: &str, content_type: &str, mode: &str, body: &Json) {
    let Some(host) = crate::view::host_of(vm) else {
        return;
    };
    let env = env(vm);
    let id = {
        let mut st = env.state.borrow_mut();
        st.next_net_id += 1;
        st.next_net_id
    };
    // (An answer without a callback is dropped.)
    host.net_request(
        id,
        NetRequest {
            method: "POST".into(),
            url: url.to_owned(),
            headers: vec![("content-type".into(), content_type.into())],
            body: Some(body.to_string().into_bytes()),
            mode: mode.into(),
            credentials: "same-origin".into(),
            client: url_of(&env, owner),
            skip_service_worker: true,
            ..NetRequest::default()
        },
    );
}

/// `N.buffered()`: the reports the realm got so far.
fn n_buffered(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let realm = vm.realm;
    let reports: Vec<Report> = env(vm)
        .state
        .borrow()
        .reporting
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
