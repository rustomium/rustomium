//! Prioritized task scheduling (<https://wicg.github.io/scheduling-apis/>):
//! `scheduler.postTask()`, `scheduler.yield()`, `TaskController`,
//! `TaskSignal` and `TaskPriorityChangeEvent`, in windows and workers. The
//! API is written in JavaScript ([`SCHEDULER_PRELUDE`]); its tasks are
//! event-loop tasks with a priority (see [`crate::state::Timer::priority`]):
//! the loop runs the due task of the highest priority first, so
//! `user-blocking` tasks go before the page's other tasks (timers,
//! messages), `user-visible` ones are ordered with them and `background`
//! ones run when nothing else is due. `scheduler.yield()` continuations
//! run just before the tasks of their priority, as in Chromium.

use oxide_js::vm::{CallCtx, JsResult, Value, Vm};

use crate::state::{Timer, env};

/// The script-facing implementation, in JavaScript.
pub const SCHEDULER_PRELUDE: &str = include_str!("scheduler.js");

/// Task priorities of the event loop, highest first: `scheduler.yield()`
/// continuations and tasks of each scheduler priority, with the page's
/// other tasks at [`PRIORITY_NORMAL`] (the `user-visible` task priority).
pub const PRIORITY_USER_BLOCKING_CONTINUATION: u8 = 0;
/// See [`PRIORITY_USER_BLOCKING_CONTINUATION`].
pub const PRIORITY_NORMAL: u8 = 3;
/// `background` tasks.
pub const PRIORITY_BACKGROUND: u8 = 5;
/// The lowest priority: idle callbacks (`requestIdleCallback`), which run
/// when no other task is due.
pub const PRIORITY_LOWEST: u8 = 6;

fn priority_arg(vm: &mut Vm, v: &Value) -> JsResult<u8> {
    let n = vm.to_number(v)?;
    Ok(if n.is_finite() {
        n.clamp(
            f64::from(PRIORITY_USER_BLOCKING_CONTINUATION),
            f64::from(PRIORITY_LOWEST),
        ) as u8
    } else {
        PRIORITY_NORMAL
    })
}

/// `N.post(callback, priority, delay)`: queues `callback` as a task of
/// `priority` (0–5, see the constants) once `delay` ms have passed;
/// returns its id (for [`n_set_priority`] and [`n_cancel`]). The task
/// belongs to the current realm's window: it is dropped with it.
fn n_post(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let callback = c.arg(0);
    let priority = priority_arg(vm, &c.arg(1))?;
    let delay = vm.to_number(&c.arg(2))?;
    let delay = if delay.is_finite() {
        delay.max(0.0)
    } else {
        0.0
    };
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    st.next_timer_id = st.next_timer_id.wrapping_add(1).max(1);
    st.timer_seq += 1;
    let (id, seq, due) = (st.next_timer_id, st.timer_seq, st.timer_due(delay));
    st.timers.push(Timer {
        id,
        due,
        seq,
        callback,
        args: Vec::new(),
        repeat: None,
        nesting: 0,
        // Delayed tasks are timers (aligned while the page is hidden).
        throttle: delay > 0.0,
        realm: Some(vm.realm),
        priority,
    });
    Ok(Value::Number(f64::from(id)))
}

/// `N.setPriority(id, priority)`: moves a queued task to another priority
/// (its signal's priority changed). Its place among the tasks of the new
/// priority stays its posting order.
fn n_set_priority(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = vm.to_number(&c.arg(0))?;
    let priority = priority_arg(vm, &c.arg(1))?;
    let env = env(vm);
    let mut st = env.state.borrow_mut();
    if let Some(t) = st.timers.iter_mut().find(|t| f64::from(t.id) == id) {
        t.priority = priority;
    }
    Ok(Value::Undefined)
}

/// `N.cancel(id)`: removes a queued task (its signal was aborted).
fn n_cancel(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let id = vm.to_number(&c.arg(0))?;
    env(vm)
        .state
        .borrow_mut()
        .timers
        .retain(|t| f64::from(t.id) != id);
    Ok(Value::Undefined)
}

/// `N.context()`: the continuation data of the running script (the
/// scheduling state a task set; see `Vm::continuation_data`): promise
/// reactions and microtasks queued while it is set run with it, which is
/// how `scheduler.yield()` inherits the state across `await`s.
fn n_context(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(vm.continuation_data.clone())
}

/// `N.setContext(value)`: sets the continuation data (`undefined`
/// clears it).
fn n_set_context(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    vm.continuation_data = c.arg(0);
    Ok(Value::Undefined)
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("post", 3, n_post),
    ("setPriority", 2, n_set_priority),
    ("cancel", 1, n_cancel),
    ("context", 0, n_context),
    ("setContext", 1, n_set_context),
    ("navState", 0, crate::navigation::n_state),
];

/// Runs [`SCHEDULER_PRELUDE`] in the current realm.
pub(crate) fn install_scheduler_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:scheduler", SCHEDULER_PRELUDE, NATIVES);
}
