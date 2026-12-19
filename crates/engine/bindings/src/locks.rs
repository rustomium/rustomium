//! Web Locks (`navigator.locks`): the native half. The API is written in
//! JavaScript ([`LOCKS_PRELUDE`], run in window and worker realms of secure
//! contexts); requests go to the storage service's lock manager (shared by
//! every renderer of the profile) as [`Post::LockRequest`] and friends, and
//! its answers come back through [`crate::storage::pump`], which hands them
//! to [`deliver`]. Locks a realm still holds or waits for are released when
//! it goes away ([`release_realm`]); those of a renderer that goes away are
//! released by the service.

use oxide_js::vm::{CallCtx, JsResult, RealmId, Value, Vm};
use rustomium_storage::protocol::{Event, LockInfo, Post};

use crate::state::env;

/// The script-facing implementation, in JavaScript.
pub const LOCKS_PRELUDE: &str = include_str!("locks.js");

fn uint(v: &Value) -> u64 {
    match v {
        Value::Number(n) if *n >= 0.0 => *n as u64,
        _ => 0,
    }
}

/// `N.request(id, origin, name, exclusive, ifAvailable, steal, clientId)`.
fn n_request(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let request = uint(&c.arg(0));
    let origin = vm.to_string(&c.arg(1))?.to_string();
    let name = vm.to_string(&c.arg(2))?.to_string();
    let client_id = vm.to_string(&c.arg(6))?.to_string();
    let Some(b) = crate::storage::backend(vm) else {
        // No storage service (storage disabled): nothing is ever granted
        // across environments, but `ifAvailable` requests still answer.
        if c.arg(4).to_boolean() {
            answer(
                vm,
                vm.realm,
                "notAvailable",
                request,
                Value::Null,
                Value::Null,
            );
        }
        return Ok(Value::Undefined);
    };
    env(vm)
        .state
        .borrow_mut()
        .lock_requests
        .insert(request, vm.realm);
    b.post(Post::LockRequest {
        request,
        origin,
        name,
        exclusive: c.arg(3).to_boolean(),
        if_available: c.arg(4).to_boolean(),
        steal: c.arg(5).to_boolean(),
        client_id,
    });
    crate::storage::pump(vm);
    Ok(Value::Undefined)
}

/// `N.release(id)`: releases a held lock or drops a queued request.
fn n_release(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let request = uint(&c.arg(0));
    env(vm).state.borrow_mut().lock_requests.remove(&request);
    if let Some(b) = crate::storage::backend(vm) {
        b.post(Post::LockRelease { request });
        crate::storage::pump(vm);
    }
    Ok(Value::Undefined)
}

/// `N.query(id, origin)`: asks for a snapshot (answered by `deliver`).
fn n_query(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let request = uint(&c.arg(0));
    let origin = vm.to_string(&c.arg(1))?.to_string();
    let Some(b) = crate::storage::backend(vm) else {
        let empty = Value::Object(vm.new_array(Vec::new()));
        let empty2 = Value::Object(vm.new_array(Vec::new()));
        answer(vm, vm.realm, "snapshot", request, empty, empty2);
        return Ok(Value::Undefined);
    };
    env(vm)
        .state
        .borrow_mut()
        .lock_requests
        .insert(request, vm.realm);
    b.post(Post::LockQuery { request, origin });
    crate::storage::pump(vm);
    Ok(Value::Undefined)
}

/// `N.fullyActive()`: whether the current realm's document is fully
/// active.
pub(crate) fn n_fully_active(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let state = crate::navigation::n_state(vm, c)?;
    let Value::Object(a) = state else {
        return Ok(Value::Bool(true));
    };
    let first = vm.get_v(&Value::Object(a), &oxide_js::vm::PropertyKey::Index(0))?;
    Ok(Value::Bool(first.to_boolean()))
}

/// `N.registerHook(fn)`: the realm's handler of lock events.
fn n_register_hook(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let realm = vm.realm;
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    st.realm_hooks
        .retain(|(r, n, _)| !(*r == realm && n == "locks"));
    st.realm_hooks.push((realm, "locks".into(), c.arg(0)));
    Ok(Value::Undefined)
}

/// Queues the `locks` hook of `realm` with an answer.
fn answer(vm: &mut Vm, realm: RealmId, kind: &str, request: u64, a: Value, b: Value) {
    let Some(hook) = crate::frames::realm_hook(vm, realm, "locks") else {
        return;
    };
    let saved = vm.realm;
    vm.realm = realm;
    crate::storage::queue(
        vm,
        hook,
        vec![Value::str(kind), Value::Number(request as f64), a, b],
    );
    vm.realm = saved;
}

fn infos(vm: &mut Vm, list: Vec<LockInfo>) -> Value {
    let items: Vec<Value> = list
        .into_iter()
        .map(|l| {
            let a = vec![
                Value::str(&l.name),
                Value::Bool(l.exclusive),
                Value::str(&l.client_id),
            ];
            Value::Object(vm.new_array(a))
        })
        .collect();
    Value::Object(vm.new_array(items))
}

/// Hands a lock event from the storage service to the realm that made the
/// request. Returns `false` for events that are not about locks.
pub(crate) fn deliver(vm: &mut Vm, event: &Event) -> bool {
    let (kind, request, done) = match event {
        Event::LockGranted { request } => ("granted", *request, false),
        Event::LockNotAvailable { request } => ("notAvailable", *request, true),
        Event::LockStolen { request } => ("stolen", *request, true),
        Event::LockSnapshot { request, .. } => ("snapshot", *request, true),
        _ => return false,
    };
    let realm = {
        let env = env(vm);
        let mut st = env.state.borrow_mut();
        if done {
            st.lock_requests.remove(&request)
        } else {
            st.lock_requests.get(&request).copied()
        }
    };
    let Some(realm) = realm else {
        // The realm went away (its locks were released then) or this is
        // another runtime's request.
        return true;
    };
    let (a, b) = match event.clone() {
        Event::LockSnapshot { held, pending, .. } => match (held, pending) {
            (Some(h), Some(p)) => (infos(vm, h), infos(vm, p)),
            _ => (Value::Null, Value::Null),
        },
        _ => (Value::Null, Value::Null),
    };
    answer(vm, realm, kind, request, a, b);
    true
}

/// Releases the locks and requests of a realm that goes away (a document
/// that is unloaded or discarded, a worker that is terminated).
pub fn release_realm(vm: &mut Vm, realm: RealmId) {
    let requests: Vec<u64> = {
        let env = env(vm);
        let mut st = env.state.borrow_mut();
        let ids: Vec<u64> = st
            .lock_requests
            .iter()
            .filter(|(_, r)| **r == realm)
            .map(|(id, _)| *id)
            .collect();
        for id in &ids {
            st.lock_requests.remove(id);
        }
        ids
    };
    if requests.is_empty() {
        return;
    }
    if let Some(b) = crate::storage::backend(vm) {
        for request in requests {
            b.post(Post::LockRelease { request });
        }
        crate::storage::pump(vm);
    }
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("origin", 0, crate::storage::n_origin),
    ("nextId", 0, crate::storage::n_next_id),
    ("request", 7, n_request),
    ("release", 1, n_release),
    ("query", 2, n_query),
    ("fullyActive", 0, n_fully_active),
    ("registerHook", 1, n_register_hook),
];

/// Runs [`LOCKS_PRELUDE`] in the current realm if it is a secure context
/// (`[SecureContext]` interfaces).
pub(crate) fn install_locks_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:locks", LOCKS_PRELUDE, NATIVES);
}
