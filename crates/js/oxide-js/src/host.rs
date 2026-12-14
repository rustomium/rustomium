//! Host globals: `print` and the test262 `$262` object.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use oxide_js_builtins::atomics::{
    CAN_BLOCK_KEY, has_async_waiters, next_waiter_deadline, poll_waiters,
};
use oxide_js_vm::eval::ScriptError;
use oxide_js_vm::object::{
    ArrayBufferData, ExternalBytes, HostClass, HostData, HostPayload, JsObject, ObjectKind,
};
use oxide_js_vm::shape::attrs;
use oxide_js_vm::{CallCtx, JsResult, RealmId, Value, Vm};

use crate::runtime::Runtime;

/// Defines `print(...args)` on the current realm's global object.
pub(crate) fn install_print(vm: &mut Vm) {
    let g = vm.current_realm().global;
    vm.define_method(g, "print", 1, print);
}

fn print(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let mut parts = Vec::new();
    for a in c.args {
        parts.push(vm.to_string(a)?.to_rust_string());
    }
    let line = parts.join(" ");
    vm.host_print(&line);
    Ok(Value::Undefined)
}

fn native_realm(vm: &Vm, f: oxide_js_vm::ObjRef) -> Option<RealmId> {
    match &vm.obj_for_kind(f).kind {
        ObjectKind::Native(n) => Some(n.realm),
        _ => None,
    }
}

/// Defines the test262 host object `$262` on realm `realm`'s global.
pub(crate) fn install_262(vm: &mut Vm, realm: RealmId) {
    let o = vm.new_object();
    vm.define_method(o, "createRealm", 0, |vm, _| {
        let r = vm.create_realm();
        Ok(vm.realms[r as usize]
            .host
            .first()
            .cloned()
            .unwrap_or_default())
    });
    let eval_script: oxide_js_vm::NativeFn = |vm, c| {
        let realm = native_realm(vm, c.callee).unwrap_or(vm.realm);
        let src = vm.to_string(&c.arg(0))?.to_rust_string();
        match vm.eval_script_in(&src, realm) {
            Ok(v) => Ok(v),
            Err(ScriptError::Syntax(msg)) => {
                let saved = vm.realm;
                vm.realm = realm;
                let e = vm.throw_error(oxide_js_vm::ErrorType::Syntax, &msg);
                vm.realm = saved;
                Err(e)
            }
            Err(ScriptError::Throw(t)) => Err(t),
        }
    };
    vm.define_method(o, "evalScript", 1, eval_script);
    vm.define_method(o, "detachArrayBuffer", 1, |vm, c| {
        let Value::Object(b) = c.arg(0) else {
            return Err(vm.type_error("not an ArrayBuffer"));
        };
        match &mut vm.obj_mut(b).kind {
            ObjectKind::ArrayBuffer(d) if !d.shared => {
                d.bytes = oxide_js_vm::object::Bytes::none();
                Ok(Value::Null)
            }
            _ => Err(vm.type_error("not an ArrayBuffer")),
        }
    });
    vm.define_method(o, "gc", 0, |vm, _| {
        vm.collect_garbage();
        Ok(Value::Undefined)
    });
    let g = vm.current_realm().global;
    vm.define_value(o, "global", Value::Object(g), attrs::WC);
    let dda = vm.new_native("IsHTMLDDA", 0, |_, _| Ok(Value::Null), false);
    vm.set_html_dda(dda);
    vm.define_value(o, "IsHTMLDDA", Value::Object(dda), attrs::WC);
    if let Some(ams) = vm.intrinsic("AbstractModuleSource") {
        vm.define_value(o, "AbstractModuleSource", Value::Object(ams), attrs::WC);
    }
    let agent = vm.new_object();
    install_agent(vm, agent);
    vm.define_value(o, "agent", Value::Object(agent), attrs::WC);
    vm.define_method(g, "setTimeout", 2, set_timeout);
    vm.idle_hook = Some(idle);
    if !vm.host_data.contains_key(CAN_BLOCK_KEY) {
        // Agents may block, for at most a minute (a stuck test fails
        // instead of hanging the run).
        vm.host_data.insert(CAN_BLOCK_KEY, Value::Number(60_000.0));
    }
    vm.define_value(g, "$262", Value::Object(o), attrs::WC);
    vm.realms[realm as usize].host = vec![Value::Object(o)];
}

// ------------------------------------------------------------------ timers

/// Pending `setTimeout` callbacks: (due time in ms of [`now_ms`], sequence
/// number, callback).
#[derive(Debug, Default)]
struct Timers(Vec<(f64, u64, Value)>, u64);

impl HostPayload for Timers {
    fn trace(&self, mark: &mut dyn FnMut(&Value)) {
        for (_, _, f) in &self.0 {
            mark(f);
        }
    }
    fn rescan_always(&self) -> bool {
        true
    }
}

static TIMERS_CLASS: HostClass = HostClass {
    name: "Timers",
    parent: None,
    exotic: None,
};
const TIMERS_KEY: &str = "oxide-js:timers";
const IDLE_KEY: &str = "oxide-js:idle-ms";

/// Milliseconds since the first call in this process (all agents share the
/// clock).
fn now_ms() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0
}

fn timers(vm: &mut Vm) -> oxide_js_vm::ObjRef {
    if let Some(Value::Object(o)) = vm.host_data.get(TIMERS_KEY) {
        return *o;
    }
    let mut data = HostData::new(&TIMERS_CLASS);
    data.payload = Some(Box::new(Timers::default()));
    let o = vm.alloc(JsObject::new(None, ObjectKind::Host(Box::new(data))));
    vm.host_data.insert(TIMERS_KEY, Value::Object(o));
    o
}

fn with_timers<R>(vm: &mut Vm, f: impl FnOnce(&mut Timers) -> R) -> Option<R> {
    let o = timers(vm);
    let t = vm.host_data_mut(o)?.payload_mut::<Timers>()?;
    Some(f(t))
}

/// `setTimeout(callback, delay)`: runs `callback` once the job queue is
/// empty and `delay` milliseconds have passed (see [`idle`]).
fn set_timeout(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let f = c.arg(0);
    if !vm.is_callable(&f) {
        return Err(vm.type_error("setTimeout: callback is not a function"));
    }
    let delay = vm.to_number(&c.arg(1))?;
    let delay = if delay.is_nan() { 0.0 } else { delay.max(0.0) };
    let due = now_ms() + delay;
    let id = with_timers(vm, |t| {
        t.1 += 1;
        t.0.push((due, t.1, f));
        t.1
    })
    .unwrap_or(0);
    Ok(Value::Number(id as f64))
}

/// Takes the earliest timer that is due.
fn take_due_timer(vm: &mut Vm) -> Option<Value> {
    let now = now_ms();
    with_timers(vm, |t| {
        let i =
            t.0.iter()
                .enumerate()
                .filter(|(_, e)| e.0 <= now)
                .min_by(|a, b| a.1.0.total_cmp(&b.1.0).then(a.1.1.cmp(&b.1.1)))
                .map(|(i, _)| i)?;
        Some(t.0.remove(i).2)
    })
    .flatten()
}

fn next_timer(vm: &mut Vm) -> Option<f64> {
    with_timers(vm, |t| t.0.iter().map(|e| e.0).min_by(f64::total_cmp)).flatten()
}

/// The idle hook of test262 runtimes ([`Vm::idle_hook`]): delivers
/// `Atomics.waitAsync` results and runs due timers, waiting for them when
/// the job queue is empty (for at most a minute per runtime).
fn idle(vm: &mut Vm, block: bool) -> JsResult<bool> {
    loop {
        if poll_waiters(vm, None)? {
            return Ok(true);
        }
        if !block {
            return Ok(false);
        }
        if let Some(f) = take_due_timer(vm) {
            vm.root(&f);
            vm.call(&f, Value::Undefined, &[])?;
            return Ok(true);
        }
        let next = next_timer(vm);
        // A waiter without a timeout is only worth waiting for if another
        // agent could notify it.
        let waiting = has_async_waiters(vm)
            && (vm.host_data.contains_key(HUB_KEY) || next_waiter_deadline(vm).is_some());
        // A runtime waits for at most a minute in all.
        let waited = match vm.host_data.get(IDLE_KEY) {
            Some(Value::Number(n)) => *n,
            _ => 0.0,
        };
        if (next.is_none() && !waiting) || waited > 60_000.0 {
            return Ok(false);
        }
        let t0 = now_ms();
        vm.tick(0)?;
        let mut step = 50.0f64;
        if let Some(n) = next {
            step = step.min((n - now_ms()).max(0.0));
        }
        let step = Duration::from_secs_f64(step / 1000.0);
        let resolved = if waiting {
            poll_waiters(vm, Some(Instant::now() + step))?
        } else {
            std::thread::sleep(step);
            false
        };
        let waited = waited + (now_ms() - t0);
        vm.host_data.insert(IDLE_KEY, Value::Number(waited));
        if resolved {
            return Ok(true);
        }
    }
}

// ------------------------------------------------------------------ agents

/// The agents started by one test262 runtime (`$262.agent.start`), each a
/// thread with a runtime of its own.
#[derive(Debug, Default)]
struct Hub {
    state: Mutex<HubState>,
    cv: Condvar,
}

#[derive(Debug, Default)]
struct HubState {
    /// Set when the starting runtime is dropped: agents stop.
    closed: bool,
    agents: Vec<AgentSlot>,
    reports: VecDeque<String>,
}

#[derive(Default)]
struct AgentSlot {
    /// The agent runtime's interrupt flag (once it exists).
    interrupt: Option<Arc<AtomicBool>>,
    /// A broadcast not yet received: shared memory and a number.
    inbox: Option<(Box<dyn ExternalBytes + Send>, f64)>,
    /// The agent's thread has ended.
    gone: bool,
}

impl std::fmt::Debug for AgentSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentSlot")
            .field("inbox", &self.inbox.is_some())
            .field("gone", &self.gone)
            .finish()
    }
}

impl Hub {
    fn lock(&self) -> MutexGuard<'_, HubState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn close(&self) {
        let mut st = self.lock();
        st.closed = true;
        for a in &st.agents {
            if let Some(i) = &a.interrupt {
                i.store(true, Ordering::Relaxed);
            }
        }
        drop(st);
        self.cv.notify_all();
    }
}

/// Host payload linking a runtime to its hub: the starting runtime's
/// (`index` None) closes the hub when dropped.
#[derive(Debug)]
struct HubRef {
    hub: Arc<Hub>,
    index: Option<usize>,
}

impl HostPayload for HubRef {}

impl Drop for HubRef {
    fn drop(&mut self) {
        if self.index.is_none() {
            self.hub.close();
        }
    }
}

static HUB_CLASS: HostClass = HostClass {
    name: "AgentHub",
    parent: None,
    exotic: None,
};
const HUB_KEY: &str = "oxide-js:agent-hub";
const CALLBACK_KEY: &str = "oxide-js:agent-callback";

fn set_hub(vm: &mut Vm, hub: HubRef) {
    let mut data = HostData::new(&HUB_CLASS);
    data.payload = Some(Box::new(hub));
    let o = vm.alloc(JsObject::new(None, ObjectKind::Host(Box::new(data))));
    vm.host_data.insert(HUB_KEY, Value::Object(o));
}

/// This runtime's hub and its agent index (None: the starting runtime);
/// creates the hub on first use.
fn hub(vm: &mut Vm) -> (Arc<Hub>, Option<usize>) {
    if let Some(Value::Object(o)) = vm.host_data.get(HUB_KEY)
        && let Some(h) = vm.host_data(*o).and_then(|d| d.payload::<HubRef>())
    {
        return (h.hub.clone(), h.index);
    }
    let hub = Arc::new(Hub::default());
    set_hub(
        vm,
        HubRef {
            hub: hub.clone(),
            index: None,
        },
    );
    (hub, None)
}

fn install_agent(vm: &mut Vm, agent: oxide_js_vm::ObjRef) {
    vm.define_method(agent, "start", 1, |vm, c| {
        let src = vm.to_string(&c.arg(0))?.to_rust_string();
        let (hub, _) = hub(vm);
        let index = {
            let mut st = hub.lock();
            st.agents.push(AgentSlot::default());
            st.agents.len() - 1
        };
        let h = hub.clone();
        let spawned = std::thread::Builder::new()
            .name("test262-agent".into())
            .stack_size(32 << 20)
            .spawn(move || agent_main(&h, index, &src));
        if spawned.is_err() {
            hub.lock().agents[index].gone = true;
            return Err(vm.type_error("$262.agent.start: cannot start a thread"));
        }
        Ok(Value::Undefined)
    });
    vm.define_method(agent, "broadcast", 2, |vm, c| {
        let shareable = |vm: &Vm| match &c.arg(0) {
            Value::Object(o) => match &vm.obj_for_kind(*o).kind {
                ObjectKind::ArrayBuffer(d) if d.shared => d.bytes.external()?.share(),
                _ => None,
            },
            _ => None,
        };
        if shareable(vm).is_none() {
            return Err(vm.type_error("$262.agent.broadcast: not a fixed-length SharedArrayBuffer"));
        };
        let num = match c.arg(1) {
            Value::Undefined => 0.0,
            v => vm.to_number(&v)?,
        };
        let (hub, _) = hub(vm);
        let mut st = hub.lock();
        for a in st.agents.iter_mut().filter(|a| !a.gone) {
            a.inbox = shareable(vm).map(|b| (b, num));
        }
        hub.cv.notify_all();
        // Returns once every agent has received it.
        while !st.closed && st.agents.iter().any(|a| !a.gone && a.inbox.is_some()) {
            st = hub
                .cv
                .wait_timeout(st, Duration::from_millis(50))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            if vm.interrupt_flag().load(Ordering::Relaxed) {
                drop(st);
                vm.tick(0)?;
                st = hub.lock();
            }
        }
        Ok(Value::Undefined)
    });
    vm.define_method(agent, "getReport", 0, |vm, _| {
        let (hub, _) = hub(vm);
        let r = hub.lock().reports.pop_front();
        Ok(r.map_or(Value::Null, |s| Value::str(&s)))
    });
    vm.define_method(agent, "receiveBroadcast", 1, |vm, c| {
        vm.host_data.insert(CALLBACK_KEY, c.arg(0));
        Ok(Value::Undefined)
    });
    vm.define_method(agent, "report", 1, |vm, c| {
        let s = vm.to_string(&c.arg(0))?.to_rust_string();
        let (hub, _) = hub(vm);
        hub.lock().reports.push_back(s);
        Ok(Value::Undefined)
    });
    vm.define_method(agent, "leaving", 0, |_, _| Ok(Value::Undefined));
    vm.define_method(agent, "sleep", 1, |vm, c| {
        let ms = vm.to_number(&c.arg(0))?;
        if ms > 0.0 {
            std::thread::sleep(Duration::from_secs_f64(ms.min(60_000.0) / 1000.0));
        }
        vm.tick(0)?;
        Ok(Value::Undefined)
    });
    vm.define_method(agent, "monotonicNow", 0, |_, _| {
        Ok(Value::Number(now_ms().floor()))
    });
}

/// An agent's thread: runs `src`, then delivers broadcasts to the callback
/// it registered until the hub closes.
fn agent_main(hub: &Arc<Hub>, index: usize, src: &str) {
    let mut rt = Runtime::builder().test262_host(true).build();
    rt.set_stack_limit(24 << 20);
    {
        let mut st = hub.lock();
        let flag = rt.interrupt_handle();
        if st.closed {
            flag.store(true, Ordering::Relaxed);
        }
        st.agents[index].interrupt = Some(flag);
    }
    set_hub(
        &mut rt.vm,
        HubRef {
            hub: hub.clone(),
            index: Some(index),
        },
    );
    let _ = rt.eval_script(src, "agent").and_then(|()| rt.run_jobs());
    loop {
        let msg = {
            let mut st = hub.lock();
            loop {
                if st.closed {
                    break None;
                }
                if let Some(m) = st.agents[index].inbox.take() {
                    hub.cv.notify_all();
                    break Some(m);
                }
                st = hub
                    .cv
                    .wait_timeout(st, Duration::from_millis(50))
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
        };
        let Some((memory, num)) = msg else { break };
        let r = crate::context::enter(&mut rt, |vm, _| {
            let cb = vm.host_data.get(CALLBACK_KEY).cloned().unwrap_or_default();
            if !vm.is_callable(&cb) {
                return Ok(());
            }
            let proto = vm.current_realm().intrinsics.shared_array_buffer_prototype;
            let bytes: Box<dyn ExternalBytes> = memory;
            let sab = vm.alloc(JsObject::new(
                Some(proto),
                ObjectKind::ArrayBuffer(Box::new(ArrayBufferData {
                    bytes: bytes.into(),
                    max_len: None,
                    shared: true,
                    detach_key: Value::Undefined,
                })),
            ));
            vm.root(&Value::Object(sab));
            vm.call(
                &cb,
                Value::Undefined,
                &[Value::Object(sab), Value::Number(num)],
            )?;
            Ok(())
        });
        let _ = r.and_then(|()| rt.run_jobs());
    }
    hub.lock().agents[index].gone = true;
    hub.cv.notify_all();
}
