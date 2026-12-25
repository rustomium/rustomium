//! Promises rejected without a handler: `unhandledrejection` and
//! `rejectionhandled` (HTML §8.1.4.7 "Unhandled promise rejections").
//!
//! The VM lists the promises rejected without a handler. After a microtask
//! checkpoint [`notify`] queues a task for those that still have none, which
//! fires `unhandledrejection` at the window or worker they belong to and
//! logs the ones no listener cancelled. A promise reported that way says so
//! itself ([`Vm::mark_rejection_reported`]), so nothing here keeps it alive;
//! its first handler brings `rejectionhandled`.
//!
//! <https://html.spec.whatwg.org/multipage/webappapis.html#unhandled-promise-rejections>

use oxide_js::vm::promise::RejectionOperation;

use crate::dom::events;
use crate::generated::{PROMISE_REJECTION_EVENT_CLASS, PROMISE_REJECTION_EVENT_SPEC};
use crate::rt::{self, CallCtx, JsResult, ObjRef, Throw, Value, Vm};
use crate::state::{Env, env};

/// Makes the VM tell of rejected promises.
pub(crate) fn install(vm: &mut Vm) {
    vm.track_rejections = true;
    vm.rejection_hook = Some(track);
}

/// Notes whether the classic script at `url`, about to run, is of another
/// origin and was loaded without CORS: its promises are not told about
/// (HTML "muted errors").
pub fn set_muted(env: &Env, url: &str, muted: bool) {
    let mut st = env.state.borrow_mut();
    if muted {
        st.muted_scripts.insert(url.to_owned());
    } else if !st.muted_scripts.is_empty() {
        st.muted_scripts.remove(url);
    }
}

/// HostPromiseRejectionTracker: whether to list the promise `p`, which was
/// rejected, or that one reported before got a handler.
fn track(vm: &mut Vm, p: ObjRef, operation: RejectionOperation) -> bool {
    if operation == RejectionOperation::Handle {
        let promise = Value::Object(p);
        let reason = vm.rejection_reason(p).unwrap_or(Value::Undefined);
        queue(vm, handled_task, vec![promise, reason]);
        return true;
    }
    // (A promise may be rejected while the state is in use.)
    let env = env(vm);
    let Ok(st) = env.state.try_borrow() else {
        return true;
    };
    if st.muted_scripts.is_empty() {
        return true;
    }
    // Without a script running (a reaction that threw), what threw counts.
    let path = match vm.running_script_path() {
        Some(p) => p.to_string(),
        None => {
            let reason = vm.rejection_reason(p).unwrap_or(Value::Undefined);
            events::top_frame_location(vm, &reason).0
        }
    };
    !st.muted_scripts.contains(&path)
}

/// Queues `task(args)` as a task of the current realm.
fn queue(vm: &mut Vm, task: oxide_js::vm::object::NativeFn, args: Vec<Value>) {
    for a in &args {
        vm.root(a);
    }
    let f = vm.new_native_closure(task, Vec::new(), 0);
    crate::storage::queue(vm, Value::Object(f), args);
}

/// "Notify about rejected promises", after a microtask checkpoint.
pub fn notify(vm: &mut Vm) {
    let mut realms: Vec<(oxide_js::vm::RealmId, Vec<Value>)> = Vec::new();
    for (p, _, realm) in vm.take_unhandled_rejections() {
        let p = Value::Object(p);
        match realms.iter_mut().find(|(r, _)| *r == realm) {
            Some((_, list)) => list.push(p),
            None => realms.push((realm, vec![p])),
        }
    }
    if realms.is_empty() {
        return;
    }
    // (Making the tasks may collect garbage.)
    for p in realms.iter().skip(1).flat_map(|(_, list)| list) {
        vm.root(p);
    }
    let saved = vm.realm;
    for (realm, list) in realms {
        vm.realm = realm;
        queue(vm, unhandled_task, list);
    }
    vm.realm = saved;
}

/// The task that reports the promises `c.args`, unless they got a handler
/// in the meantime.
fn unhandled_task(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    for i in 0..c.args.len() {
        let Value::Object(p) = c.arg(i) else { continue };
        let Some(reason) = vm.unhandled_rejection(p) else {
            continue;
        };
        if fire(vm, "unhandledrejection", p, &reason, true)? {
            log(vm, &reason);
        }
        vm.mark_rejection_reported(p);
        // (A listener has returned.)
        crate::storage::n_microtasks(vm, c)?;
    }
    Ok(Value::Undefined)
}

/// The task that tells of the reported promise `c.arg(0)`, rejected with
/// `c.arg(1)`, that it has a handler now.
fn handled_task(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if let Value::Object(p) = c.arg(0) {
        fire(vm, "rejectionhandled", p, &c.arg(1), false)?;
    }
    Ok(Value::Undefined)
}

/// Fires a `PromiseRejectionEvent` at the global object of the current
/// realm; whether it was not cancelled. The scripts of a frame that is gone
/// do not run any more: nothing is told, nor logged.
fn fire(
    vm: &mut Vm,
    ty: &str,
    promise: ObjRef,
    reason: &Value,
    cancelable: bool,
) -> JsResult<bool> {
    let env = env(vm);
    // (A worker has no windows.)
    let global = match crate::frames::current_window(vm) {
        Some(w) => Some(w.global),
        None if env.windows.borrow().is_empty() => env.global.get(),
        None => None,
    };
    let Some(global) = global else {
        return Ok(false);
    };
    let proto = rt::interface_proto(vm, &PROMISE_REJECTION_EVENT_SPEC);
    let class = &PROMISE_REJECTION_EVENT_CLASS;
    let e = events::new_event_object(vm, class, proto, ty, false, cancelable);
    if let Some(d) = events::event_data_mut(vm, e) {
        d.is_trusted = true;
        d.fields = vec![
            ("promise".into(), Value::Object(promise)),
            ("reason".into(), reason.clone()),
        ];
    }
    events::dispatch(vm, global, e)
}

/// Logs a rejection nobody handled (`Uncaught (in promise) …`).
fn log(vm: &mut Vm, reason: &Value) {
    let message = events::describe(vm, reason);
    let frames = vm.thrown_value_frames(reason);
    crate::inspector::exception_thrown(vm, reason, "Uncaught (in promise)");
    crate::inspector::in_console_call(vm, || {
        crate::dom::window::console_message(
            vm,
            "error",
            &format!("Uncaught (in promise) {message}{frames}"),
        );
    });
}

/// Reports the exception a module's evaluation ends with, whose `promise`
/// this is, when it is rejected (HTML "run a module script").
pub fn report_evaluation(vm: &mut Vm, promise: &Value) {
    fn failed(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
        events::report_exception(vm, Throw::Value(c.arg(0)))?;
        Ok(Value::Undefined)
    }
    if let Value::Object(p) = promise {
        vm.root(promise);
        let f = vm.new_native_closure(failed, Vec::new(), 1);
        vm.perform_promise_then(*p, Value::Undefined, Value::Object(f), None);
    }
}
