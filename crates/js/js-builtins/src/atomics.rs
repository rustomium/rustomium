//! The Atomics object ([§25.4](https://tc39.es/ecma262/#sec-atomics-object)).
//!
//! Agents are threads, each with a VM of its own, that share the memory of
//! fixed-length `SharedArrayBuffer`s ([`oxide_js_vm::object::SharedBlock`]).
//! Every `Atomics` operation on shared memory, and the waiter list of
//! `wait`, `waitAsync` and `notify`, serialise through one process-wide
//! lock ([`LIST`]); a woken or timed-out `waitAsync` promise is resolved by
//! its own agent ([`poll_waiters`], called from the host's idle hook).

use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use oxide_js_vm::bigint::BigInt;
use oxide_js_vm::object::TypedKind;
use oxide_js_vm::typed::{raw_to_value, value_to_raw};
use oxide_js_vm::{CallCtx, JsResult, ObjRef, ObjectKind, PropertyKey, Value, Vm};

use crate::buffer::{buf_info, bytes, bytes_mut};
use crate::util::{define_global, to_string_tag};

type R = JsResult<Value>;

pub(crate) fn init(vm: &mut Vm) {
    let a = vm.new_object();
    define_global(vm, "Atomics", Value::Object(a));
    to_string_tag(vm, a, "Atomics");
    vm.define_method(a, "add", 3, |vm, c| rmw(vm, c, |o, v| o.wrapping_add(v)));
    vm.define_method(a, "and", 3, |vm, c| rmw(vm, c, |o, v| o & v));
    vm.define_method(a, "compareExchange", 4, compare_exchange);
    vm.define_method(a, "exchange", 3, |vm, c| rmw(vm, c, |_, v| v));
    vm.define_method(a, "isLockFree", 1, |vm, c| {
        let n = vm.to_integer_or_infinity(&c.arg(0))?;
        Ok(Value::Bool(n == 1.0 || n == 2.0 || n == 4.0 || n == 8.0))
    });
    vm.define_method(a, "load", 2, load);
    vm.define_method(a, "or", 3, |vm, c| rmw(vm, c, |o, v| o | v));
    vm.define_method(a, "store", 3, store);
    vm.define_method(a, "sub", 3, |vm, c| rmw(vm, c, |o, v| o.wrapping_sub(v)));
    vm.define_method(a, "wait", 4, |vm, c| wait(vm, c, false));
    vm.define_method(a, "waitAsync", 4, |vm, c| wait(vm, c, true));
    vm.define_method(a, "notify", 3, notify);
    vm.define_method(a, "xor", 3, |vm, c| rmw(vm, c, |o, v| o ^ v));
    vm.define_method(a, "pause", 0, |vm, c| {
        let n = c.arg(0);
        match n {
            Value::Undefined => {}
            Value::Number(x) if x.is_finite() && x.fract() == 0.0 => {}
            _ => return Err(vm.type_error("Atomics.pause: argument must be an integral Number")),
        }
        Ok(Value::Undefined)
    });
}

/// ValidateIntegerTypedArray ([§25.4.3.1](https://tc39.es/ecma262/#sec-validateintegertypedarray)):
/// (typed array, kind, buffer, byte offset, length).
fn validate_integer_ta(
    vm: &mut Vm,
    v: &Value,
    waitable: bool,
) -> JsResult<(ObjRef, TypedKind, ObjRef, usize, usize)> {
    validate_integer_ta_mode(vm, v, waitable, false)
}

fn validate_integer_ta_mode(
    vm: &mut Vm,
    v: &Value,
    waitable: bool,
    write: bool,
) -> JsResult<(ObjRef, TypedKind, ObjRef, usize, usize)> {
    let parts = match v {
        Value::Object(o) => match &vm.obj_for_kind(*o).kind {
            ObjectKind::TypedArray(t) => Some((*o, t.kind, t.buffer, t.offset)),
            _ => None,
        },
        _ => None,
    };
    let Some((o, kind, b, off)) = parts else {
        return Err(vm.type_error("Atomics operation requires an integer typed array"));
    };
    if write && crate::buffer::is_immutable(vm, b) {
        return Err(vm.type_error("Atomics write on an immutable buffer"));
    }
    let Some(len) = vm.typed_array_length(o) else {
        return Err(vm.type_error("typed array is detached or out of bounds"));
    };
    let ok = if waitable {
        matches!(kind, TypedKind::Int32 | TypedKind::BigInt64)
    } else {
        !matches!(
            kind,
            TypedKind::Uint8Clamped | TypedKind::Float16 | TypedKind::Float32 | TypedKind::Float64
        )
    };
    if !ok {
        return Err(vm.type_error("Atomics operation on an invalid typed array type"));
    }
    Ok((o, kind, b, off, len))
}

/// ValidateAtomicAccess: the byte index in the buffer.
fn validate_access(
    vm: &mut Vm,
    kind: TypedKind,
    off: usize,
    len: usize,
    index: &Value,
) -> JsResult<usize> {
    let i = vm.to_index(index)?;
    if i >= len {
        return Err(vm.range_error("Atomics access index out of range"));
    }
    Ok(i * kind.size() + off)
}

/// RevalidateAtomicAccess.
fn revalidate(vm: &mut Vm, o: ObjRef, b: ObjRef, byte_index: usize) -> JsResult<()> {
    if vm.typed_array_length(o).is_none() {
        return Err(vm.type_error("typed array is detached or out of bounds"));
    }
    let blen = buf_info(vm, b).map_or(0, |i| i.2);
    if byte_index >= blen {
        return Err(vm.range_error("Atomics access index out of range"));
    }
    Ok(())
}

/// Converts the operand: ToBigInt for BigInt arrays, else
/// 𝔽(ToIntegerOrInfinity(v)).
fn operand(vm: &mut Vm, kind: TypedKind, v: &Value) -> R {
    if kind.is_bigint() {
        Ok(Value::BigInt(vm.to_bigint(v)?))
    } else {
        let n = vm.to_integer_or_infinity(v)?;
        Ok(Value::Number(if n == 0.0 { 0.0 } else { n }))
    }
}

fn to_bits(kind: TypedKind, v: &Value) -> u64 {
    let raw = value_to_raw(kind, v);
    let mut b = [0u8; 8];
    b[..raw.len()].copy_from_slice(&raw);
    u64::from_le_bytes(b)
}

fn read_raw(vm: &Vm, b: ObjRef, at: usize, kind: TypedKind) -> Option<u64> {
    let d = bytes(vm, b)?;
    let s = d.get(at..at + kind.size())?;
    let mut r = [0u8; 8];
    r[..s.len()].copy_from_slice(s);
    Some(u64::from_le_bytes(r))
}

fn write_raw(vm: &mut Vm, b: ObjRef, at: usize, kind: TypedKind, bits: u64) {
    let size = kind.size();
    if let Some(d) = bytes_mut(vm, b)
        && let Some(dst) = d.get_mut(at..at + size)
    {
        dst.copy_from_slice(&bits.to_le_bytes()[..size]);
    }
}

fn bits_to_value(kind: TypedKind, bits: u64) -> Value {
    raw_to_value(kind, &bits.to_le_bytes()[..kind.size()])
}

/// AtomicReadModifyWrite ([§25.4.3.17](https://tc39.es/ecma262/#sec-atomicreadmodifywrite)).
fn rmw(vm: &mut Vm, c: &CallCtx<'_>, op: fn(u64, u64) -> u64) -> R {
    let (o, kind, b, off, len) = validate_integer_ta_mode(vm, &c.arg(0), false, true)?;
    let at = validate_access(vm, kind, off, len, &c.arg(1))?;
    let v = operand(vm, kind, &c.arg(2))?;
    revalidate(vm, o, b, at)?;
    let _g = shared_lock(vm, b);
    let old = read_raw(vm, b, at, kind).unwrap_or(0);
    write_raw(vm, b, at, kind, op(old, to_bits(kind, &v)));
    Ok(bits_to_value(kind, old))
}

/// Atomics.compareExchange ([§25.4.5](https://tc39.es/ecma262/#sec-atomics.compareexchange)).
fn compare_exchange(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, kind, b, off, len) = validate_integer_ta_mode(vm, &c.arg(0), false, true)?;
    let at = validate_access(vm, kind, off, len, &c.arg(1))?;
    let expected = operand(vm, kind, &c.arg(2))?;
    let replacement = operand(vm, kind, &c.arg(3))?;
    revalidate(vm, o, b, at)?;
    let _g = shared_lock(vm, b);
    let old = read_raw(vm, b, at, kind).unwrap_or(0);
    if old == to_bits(kind, &expected) {
        write_raw(vm, b, at, kind, to_bits(kind, &replacement));
    }
    Ok(bits_to_value(kind, old))
}

/// Atomics.load ([§25.4.9](https://tc39.es/ecma262/#sec-atomics.load)).
fn load(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, kind, b, off, len) = validate_integer_ta(vm, &c.arg(0), false)?;
    let at = validate_access(vm, kind, off, len, &c.arg(1))?;
    revalidate(vm, o, b, at)?;
    let _g = shared_lock(vm, b);
    Ok(bits_to_value(kind, read_raw(vm, b, at, kind).unwrap_or(0)))
}

/// Atomics.store ([§25.4.12](https://tc39.es/ecma262/#sec-atomics.store)).
fn store(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (o, kind, b, off, len) = validate_integer_ta_mode(vm, &c.arg(0), false, true)?;
    let at = validate_access(vm, kind, off, len, &c.arg(1))?;
    let v = operand(vm, kind, &c.arg(2))?;
    revalidate(vm, o, b, at)?;
    let _g = shared_lock(vm, b);
    write_raw(vm, b, at, kind, to_bits(kind, &v));
    Ok(v)
}

/// A waiter in [`WaitList`].
struct Waiter {
    id: u64,
    /// Address of the buffer's first byte (the shared block) and the byte
    /// index waited on.
    block: usize,
    at: usize,
    /// The waiting agent ([`agent_id`]).
    agent: u64,
    deadline: Option<Instant>,
    is_async: bool,
    /// Set by `notify` for a synchronous waiter (which then removes itself).
    notified: bool,
}

/// The waiter lists of all agents (ECMA-262 §25.4.3.4 WaiterList records),
/// and the results of asynchronous waiters woken by `notify` that their
/// agents have yet to deliver: (agent, waiter id).
struct WaitList {
    waiters: Vec<Waiter>,
    woken: Vec<(u64, u64)>,
}

static LIST: Mutex<WaitList> = Mutex::new(WaitList {
    waiters: Vec::new(),
    woken: Vec::new(),
});
/// Signalled whenever a waiter is notified.
static WAKE: Condvar = Condvar::new();
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn lock() -> MutexGuard<'static, WaitList> {
    LIST.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The critical section for an operation on `b` if it is shared memory.
fn shared_lock(vm: &Vm, b: ObjRef) -> Option<MutexGuard<'static, WaitList>> {
    buf_info(vm, b).is_some_and(|i| i.0).then(lock)
}

/// Host data key: how long a synchronous `Atomics.wait` may block, in
/// milliseconds (a Number, `Infinity` for no bound), or `false` when the
/// agent cannot suspend (\[\[CanBlock]] false: `wait` throws a TypeError).
/// Absent: one second, after which the wait reports "timed-out".
pub const CAN_BLOCK_KEY: &str = "oxide-js.atomics.can-block";
const AGENT_KEY: &str = "oxide-js.atomics.agent";
const PROMISES_KEY: &str = "oxide-js.atomics.promises";
const PENDING_KEY: &str = "oxide-js.atomics.pending";

/// This agent's id (unique in the process).
fn agent_id(vm: &mut Vm) -> u64 {
    if let Some(Value::Number(n)) = vm.host_data.get(AGENT_KEY) {
        return *n as u64;
    }
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    vm.host_data.insert(AGENT_KEY, Value::Number(id as f64));
    id
}

/// Address of the first byte of `b` (identifies shared memory across
/// agents).
fn block_addr(vm: &Vm, b: ObjRef) -> usize {
    bytes(vm, b).map_or(0, |d| d.as_ptr() as usize)
}

/// DoWait ([§25.4.3.14](https://tc39.es/ecma262/#sec-dowait)).
fn wait(vm: &mut Vm, c: &CallCtx<'_>, is_async: bool) -> R {
    let (_, kind, b, off, len) = validate_integer_ta(vm, &c.arg(0), true)?;
    if !buf_info(vm, b).is_some_and(|i| i.0) {
        return Err(vm.type_error("Atomics.wait requires a shared typed array"));
    }
    let at = validate_access(vm, kind, off, len, &c.arg(1))?;
    let v = if kind == TypedKind::BigInt64 {
        let bi = vm.to_bigint(&c.arg(2))?;
        Value::BigInt(Rc::new(BigInt::from_i64(bi.to_i64_wrapping())))
    } else {
        Value::Number(f64::from(vm.to_int32(&c.arg(2))?))
    };
    let q = vm.to_number(&c.arg(3))?;
    let t = if q.is_nan() {
        f64::INFINITY
    } else {
        q.max(0.0)
    };
    let cap = match vm.host_data.get(CAN_BLOCK_KEY) {
        Some(Value::Bool(false)) if !is_async => {
            return Err(vm.type_error("Atomics.wait cannot be called in this context"));
        }
        Some(Value::Number(n)) => *n,
        _ => 1000.0,
    };
    let me = agent_id(vm);
    let block = block_addr(vm, b);
    let mut g = lock();
    let cur = read_raw(vm, b, at, kind).unwrap_or(0);
    let not_equal = cur != to_bits(kind, &v);
    if is_async && (not_equal || t == 0.0) {
        drop(g);
        let r = vm.new_object();
        let value = if not_equal { "not-equal" } else { "timed-out" };
        vm.set_prop(r, "async", Value::Bool(false), true)?;
        vm.set_prop(r, "value", Value::str(value), true)?;
        return Ok(Value::Object(r));
    }
    if not_equal {
        return Ok(Value::str("not-equal"));
    }
    let start = Instant::now();
    let limit = if is_async { t } else { t.min(cap) };
    let deadline = (limit.is_finite()).then(|| start + Duration::from_secs_f64(limit / 1000.0));
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    g.waiters.push(Waiter {
        id,
        block,
        at,
        agent: me,
        deadline,
        is_async,
        notified: false,
    });
    if is_async {
        drop(g);
        let (p, res, _) = vm.new_intrinsic_capability();
        let map = promise_map(vm);
        vm.set_prop(map, id.to_string().as_str(), res, true)?;
        let pending = pending_count(vm) + 1.0;
        vm.host_data.insert(PENDING_KEY, Value::Number(pending));
        let r = vm.new_object();
        vm.set_prop(r, "async", Value::Bool(true), true)?;
        vm.set_prop(r, "value", p, true)?;
        return Ok(Value::Object(r));
    }
    // Suspend until notified, timed out or interrupted (polled).
    let result = loop {
        let pos = g.waiters.iter().position(|w| w.id == id);
        if pos.is_none_or(|i| g.waiters[i].notified) {
            if let Some(i) = pos {
                g.waiters.remove(i);
            }
            break Ok("ok");
        }
        let now = Instant::now();
        let interrupted = vm.interrupt_flag().load(Ordering::Relaxed);
        if interrupted || deadline.is_some_and(|d| now >= d) {
            if let Some(i) = pos {
                g.waiters.remove(i);
            }
            break if interrupted {
                Err(())
            } else {
                Ok("timed-out")
            };
        }
        let mut step = Duration::from_millis(50);
        if let Some(d) = deadline {
            step = step.min(d - now);
        }
        g = WAKE
            .wait_timeout(g, step)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    };
    drop(g);
    match result {
        Ok(s) => Ok(Value::str(s)),
        Err(()) => {
            vm.tick(0)?;
            Ok(Value::str("timed-out"))
        }
    }
}

/// The agent's pending `waitAsync` resolve functions by waiter id (a
/// null-prototype object kept in `host_data`).
fn promise_map(vm: &mut Vm) -> ObjRef {
    if let Some(Value::Object(m)) = vm.host_data.get(PROMISES_KEY) {
        return *m;
    }
    let m = vm.new_object();
    vm.set_proto_raw(m, None);
    vm.host_data.insert(PROMISES_KEY, Value::Object(m));
    m
}

fn pending_count(vm: &Vm) -> f64 {
    match vm.host_data.get(PENDING_KEY) {
        Some(Value::Number(n)) => *n,
        _ => 0.0,
    }
}

/// Whether this agent has `waitAsync` promises still pending.
pub fn has_async_waiters(vm: &Vm) -> bool {
    pending_count(vm) > 0.0
}

/// The earliest timeout of this agent's pending `waitAsync` waiters (None:
/// none has a finite timeout).
pub fn next_waiter_deadline(vm: &mut Vm) -> Option<Instant> {
    if !has_async_waiters(vm) {
        return None;
    }
    let me = agent_id(vm);
    lock()
        .waiters
        .iter()
        .filter(|w| w.agent == me && w.is_async)
        .filter_map(|w| w.deadline)
        .min()
}

/// Resolves this agent's `waitAsync` promises that were notified (with
/// "ok") or whose timeout passed (with "timed-out"). With `until`, if none
/// is ready, blocks until one is or until that instant. Returns whether it
/// resolved any.
pub fn poll_waiters(vm: &mut Vm, until: Option<Instant>) -> JsResult<bool> {
    if !has_async_waiters(vm) {
        return Ok(false);
    }
    let me = agent_id(vm);
    let mut ready: Vec<(u64, &str)> = Vec::new();
    {
        let mut g = lock();
        loop {
            let now = Instant::now();
            let list = &mut *g;
            list.woken.retain(|&(agent, id)| {
                if agent == me {
                    ready.push((id, "ok"));
                    false
                } else {
                    true
                }
            });
            let mut next: Option<Instant> = None;
            list.waiters.retain(|w| {
                if w.agent != me || !w.is_async {
                    return true;
                }
                match w.deadline {
                    Some(d) if d <= now => {
                        ready.push((w.id, "timed-out"));
                        false
                    }
                    Some(d) => {
                        next = Some(next.map_or(d, |n| n.min(d)));
                        true
                    }
                    None => true,
                }
            });
            let Some(until) = until else { break };
            if !ready.is_empty() || now >= until {
                break;
            }
            let wake = next.map_or(until, |n| n.min(until));
            g = WAKE
                .wait_timeout(g, wake.saturating_duration_since(now))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
    let map = promise_map(vm);
    for (id, result) in &ready {
        let key = id.to_string();
        let res = vm.get_prop(map, key.as_str())?;
        vm.ordinary_delete(map, &PropertyKey::from(key.as_str()));
        let pending = pending_count(vm) - 1.0;
        vm.host_data.insert(PENDING_KEY, Value::Number(pending));
        vm.root(&res);
        vm.call(&res, Value::Undefined, &[Value::str(result)])?;
    }
    Ok(!ready.is_empty())
}

/// Atomics.notify ([§25.4.11](https://tc39.es/ecma262/#sec-atomics.notify)).
fn notify(vm: &mut Vm, c: &CallCtx<'_>) -> R {
    let (_, kind, b, off, len) = validate_integer_ta(vm, &c.arg(0), true)?;
    let at = validate_access(vm, kind, off, len, &c.arg(1))?;
    let count = if c.arg(2).is_undefined() {
        f64::INFINITY
    } else {
        vm.to_integer_or_infinity(&c.arg(2))?.max(0.0)
    };
    if !buf_info(vm, b).is_some_and(|i| i.0) {
        return Ok(Value::Number(0.0));
    }
    let block = block_addr(vm, b);
    let mut n = 0usize;
    {
        let mut g = lock();
        let list = &mut *g;
        let mut woken = Vec::new();
        list.waiters.retain_mut(|w| {
            if (n as f64) >= count || w.block != block || w.at != at || w.notified {
                return true;
            }
            n += 1;
            if w.is_async {
                woken.push((w.agent, w.id));
                false
            } else {
                w.notified = true;
                true
            }
        });
        list.woken.extend(woken);
        WAKE.notify_all();
    }
    // This agent's own waiters are resolved right away.
    poll_waiters(vm, None)?;
    Ok(Value::Number(n as f64))
}
