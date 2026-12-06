//! Explicit resource management built-ins
//! ([§27.3–27.4 of ES2026 / proposal-explicit-resource-management](https://tc39.es/ecma262/#sec-disposablestack-objects)):
//! `SuppressedError`, `DisposableStack`, `AsyncDisposableStack` and
//! `%AsyncIteratorPrototype%[@@asyncDispose]`.
//! (`Iterator.prototype[@@dispose]` lives in `iterhelp.rs`.)
//!
//! Slots tags used here:
//! * [`DSTACK`] = 130 / [`ADSTACK`] = 131: `[disposed, (value, method,
//!   async)*]` — the [[DisposeCapability]] resource stack, flattened;
//! * [`DJOB`] = 132: an in-progress asynchronous DisposeResources, see the
//!   `J_*` indices.

use oxide_js_vm::shape::attrs;
use oxide_js_vm::{CallCtx, JsObject, JsResult, ObjRef, ObjectKind, PropertyKey, Throw, Value, Vm};

use crate::util::{define_global, to_string_tag};

/// Slots tag: DisposableStack.
pub(crate) const DSTACK: u32 = 130;
/// Slots tag: AsyncDisposableStack.
pub(crate) const ADSTACK: u32 = 131;
/// Slots tag: asynchronous disposal job.
pub(crate) const DJOB: u32 = 132;

// Disposal job slots.
const J_RESOLVE: usize = 0;
const J_REJECT: usize = 1;
const J_INDEX: usize = 2;
const J_HAS_ERR: usize = 3;
const J_ERR: usize = 4;
const J_NEEDS_AWAIT: usize = 5;
const J_HAS_AWAITED: usize = 6;
const J_RES: usize = 7;

pub(crate) fn init(vm: &mut Vm) {
    init_suppressed_error(vm);
    init_disposable_stack(vm);
    init_async_disposable_stack(vm);
    let aip = vm.intrinsics().async_iterator_prototype;
    let k = PropertyKey::Symbol(vm.symbols.async_dispose.clone());
    vm.define_method(aip, k, 0, async_iterator_async_dispose);
}

// ------------------------------------------------------- SuppressedError

fn init_suppressed_error(vm: &mut Vm) {
    let error = vm.intrinsics().error;
    let ep = vm.intrinsics().error_prototype;
    let p = vm.new_object_with(Some(ep), ObjectKind::Ordinary);
    let c = vm.new_native("SuppressedError", 3, suppressed_error_ctor, true);
    vm.set_proto_raw(c, Some(error));
    vm.define_value(c, "prototype", Value::Object(p), 0);
    vm.define_value(p, "constructor", Value::Object(c), attrs::WC);
    vm.define_value(p, "name", Value::str("SuppressedError"), attrs::WC);
    vm.define_value(p, "message", Value::str(""), attrs::WC);
    define_global(vm, "SuppressedError", Value::Object(c));
    vm.intrinsics_mut()
        .extra
        .insert("SuppressedErrorPrototype", p);
}

/// SuppressedError ( error, suppressed, message ).
fn suppressed_error_ctor(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let nt = c.new_target.unwrap_or(c.callee);
    let proto = vm.get_prototype_from_constructor_named(nt, "SuppressedErrorPrototype")?;
    let o = vm.new_error_object(proto);
    let msg = c.arg(2);
    if !msg.is_undefined() {
        let s = vm.to_string(&msg)?;
        vm.define_value(o, "message", Value::String(s), attrs::WC);
    }
    vm.define_value(o, "error", c.arg(0), attrs::WC);
    vm.define_value(o, "suppressed", c.arg(1), attrs::WC);
    Ok(Value::Object(o))
}

/// A new SuppressedError for DisposeResources (`error` thrown while
/// `suppressed` was already pending).
fn new_suppressed(vm: &mut Vm, error: Value, suppressed: Value) -> Value {
    let p = vm
        .intrinsic("SuppressedErrorPrototype")
        .unwrap_or(vm.intrinsics().error_prototype);
    let o = vm.new_error_object(p);
    vm.define_value(o, "error", error, attrs::WC);
    vm.define_value(o, "suppressed", suppressed, attrs::WC);
    Value::Object(o)
}

// ------------------------------------------------------ shared plumbing

fn stack_slots(vm: &Vm, this: &Value, tag: u32) -> Option<ObjRef> {
    match this {
        Value::Object(o) if matches!(&vm.obj_for_kind(*o).kind, ObjectKind::Slots(t, s) if *t == tag && !s.is_empty()) => {
            Some(*o)
        }
        _ => None,
    }
}

fn this_stack(vm: &mut Vm, this: &Value, tag: u32, method: &str) -> JsResult<ObjRef> {
    match stack_slots(vm, this, tag) {
        Some(o) => Ok(o),
        None => {
            let name = if tag == DSTACK {
                "DisposableStack"
            } else {
                "AsyncDisposableStack"
            };
            Err(vm.type_error(&format!(
                "{name}.prototype.{method} called on incompatible receiver"
            )))
        }
    }
}

fn is_disposed(vm: &Vm, o: ObjRef) -> bool {
    matches!(&vm.obj_for_kind(o).kind, ObjectKind::Slots(_, s) if matches!(s.first(), Some(Value::Bool(true))))
}

fn require_pending(vm: &mut Vm, o: ObjRef) -> JsResult<()> {
    if is_disposed(vm, o) {
        return Err(vm.throw_error(
            oxide_js_vm::ErrorType::Reference,
            "the stack has already been disposed",
        ));
    }
    Ok(())
}

fn push_resource(vm: &mut Vm, o: ObjRef, value: Value, method: Value, is_async: bool) {
    if let ObjectKind::Slots(_, s) = &mut vm.obj_mut(o).kind {
        s.push(value);
        s.push(method);
        s.push(Value::Bool(is_async));
    }
}

/// Marks the stack disposed and takes its resources.
fn take_resources(vm: &mut Vm, o: ObjRef) -> Vec<Value> {
    if let ObjectKind::Slots(_, s) = &mut vm.obj_mut(o).kind {
        let res = s.split_off(1);
        s[0] = Value::Bool(true);
        return res;
    }
    Vec::new()
}

fn new_stack(vm: &mut Vm, proto: ObjRef, tag: u32) -> ObjRef {
    let slots = vm.slot_values([Value::Bool(false)]);
    vm.alloc(JsObject::new(Some(proto), ObjectKind::Slots(tag, slots)))
}

/// The closure F of `adopt`: calls onDispose(value).
fn adopt_closure(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let s = vm.native_slots(c.callee).to_vec();
    let (f, v) = (
        s.first().cloned().unwrap_or_default(),
        s.get(1).cloned().unwrap_or_default(),
    );
    vm.call(&f, Value::Undefined, &[v])?;
    Ok(Value::Undefined)
}

fn stack_ctor(vm: &mut Vm, c: &CallCtx<'_>, tag: u32) -> JsResult<Value> {
    let (name, pname) = if tag == DSTACK {
        ("DisposableStack", "DisposableStackPrototype")
    } else {
        ("AsyncDisposableStack", "AsyncDisposableStackPrototype")
    };
    let Some(nt) = c.new_target else {
        return Err(vm.type_error(&format!("Constructor {name} requires 'new'")));
    };
    let proto = vm.get_prototype_from_constructor_named(nt, pname)?;
    Ok(Value::Object(new_stack(vm, proto, tag)))
}

fn stack_adopt(vm: &mut Vm, c: &CallCtx<'_>, tag: u32) -> JsResult<Value> {
    let o = this_stack(vm, &c.this, tag, "adopt")?;
    require_pending(vm, o)?;
    let (value, on_dispose) = (c.arg(0), c.arg(1));
    crate::util::require_callable(vm, &on_dispose, "onDispose")?;
    let f = vm.new_native_closure(adopt_closure, vec![on_dispose, value.clone()], 0);
    push_resource(vm, o, Value::Undefined, Value::Object(f), tag == ADSTACK);
    Ok(value)
}

fn stack_defer(vm: &mut Vm, c: &CallCtx<'_>, tag: u32) -> JsResult<Value> {
    let o = this_stack(vm, &c.this, tag, "defer")?;
    require_pending(vm, o)?;
    let on_dispose = c.arg(0);
    crate::util::require_callable(vm, &on_dispose, "onDispose")?;
    push_resource(vm, o, Value::Undefined, on_dispose, tag == ADSTACK);
    Ok(Value::Undefined)
}

fn stack_disposed(vm: &mut Vm, c: &CallCtx<'_>, tag: u32) -> JsResult<Value> {
    let o = this_stack(vm, &c.this, tag, "disposed")?;
    Ok(Value::Bool(is_disposed(vm, o)))
}

fn stack_move(vm: &mut Vm, c: &CallCtx<'_>, tag: u32) -> JsResult<Value> {
    let o = this_stack(vm, &c.this, tag, "move")?;
    require_pending(vm, o)?;
    let pname = if tag == DSTACK {
        "DisposableStackPrototype"
    } else {
        "AsyncDisposableStackPrototype"
    };
    let proto = vm
        .intrinsic(pname)
        .unwrap_or(vm.intrinsics().object_prototype);
    let res = take_resources(vm, o);
    let n = new_stack(vm, proto, tag);
    if let ObjectKind::Slots(_, s) = &mut vm.obj_mut(n).kind {
        s.extend(res);
    }
    Ok(Value::Object(n))
}

/// GetDisposeMethod(V, async-dispose) wrapper for a sync @@dispose
/// method: calls it and returns a promise for undefined.
fn async_from_sync_dispose(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let method = vm
        .native_slots(c.callee)
        .first()
        .cloned()
        .unwrap_or_default();
    let (p, res, rej) = vm.new_intrinsic_capability();
    match vm.call(&method, c.this.clone(), &[]) {
        Ok(_) => {
            vm.call(&res, Value::Undefined, &[Value::Undefined])?;
        }
        Err(Throw::Value(e)) => {
            vm.call(&rej, Value::Undefined, &[e])?;
        }
        Err(h) => return Err(h),
    }
    Ok(p)
}

fn stack_use(vm: &mut Vm, c: &CallCtx<'_>, tag: u32) -> JsResult<Value> {
    let o = this_stack(vm, &c.this, tag, "use")?;
    require_pending(vm, o)?;
    let value = c.arg(0);
    let is_async = tag == ADSTACK;
    if value.is_nullish() {
        // AddDisposableResource with a null/undefined value: only async
        // stacks record it (it forces an Await during disposal).
        if is_async {
            push_resource(vm, o, Value::Undefined, Value::Undefined, true);
        }
        return Ok(value);
    }
    if !value.is_object() {
        return Err(vm.type_error("DisposableStack.prototype.use: value is not an object"));
    }
    let method = if is_async {
        let k = PropertyKey::Symbol(vm.symbols.async_dispose.clone());
        let m = vm.get_method(&value, &k)?;
        if m.is_undefined() {
            let k = PropertyKey::Symbol(vm.symbols.dispose.clone());
            let m = vm.get_method(&value, &k)?;
            if m.is_undefined() {
                m
            } else {
                Value::Object(vm.new_native_closure(async_from_sync_dispose, vec![m], 0))
            }
        } else {
            m
        }
    } else {
        let k = PropertyKey::Symbol(vm.symbols.dispose.clone());
        vm.get_method(&value, &k)?
    };
    if method.is_undefined() {
        return Err(vm.type_error("value is not disposable"));
    }
    push_resource(vm, o, value.clone(), method, is_async);
    Ok(value)
}

// ------------------------------------------------------ DisposableStack

fn init_disposable_stack(vm: &mut Vm) {
    let proto = vm.new_object();
    crate::util::make_ctor(
        vm,
        "DisposableStack",
        0,
        |vm, c| stack_ctor(vm, c, DSTACK),
        proto,
    );
    vm.intrinsics_mut()
        .extra
        .insert("DisposableStackPrototype", proto);
    vm.define_method(proto, "adopt", 2, |vm, c| stack_adopt(vm, c, DSTACK));
    vm.define_method(proto, "defer", 1, |vm, c| stack_defer(vm, c, DSTACK));
    let dispose = vm.define_method(proto, "dispose", 0, ds_dispose);
    vm.define_getter(
        proto,
        "disposed",
        |vm, c| stack_disposed(vm, c, DSTACK),
        None,
    );
    vm.define_method(proto, "move", 0, |vm, c| stack_move(vm, c, DSTACK));
    vm.define_method(proto, "use", 1, |vm, c| stack_use(vm, c, DSTACK));
    let k = PropertyKey::Symbol(vm.symbols.dispose.clone());
    vm.define_value(proto, k, Value::Object(dispose), attrs::WC);
    to_string_tag(vm, proto, "DisposableStack");
}

/// DisposableStack.prototype.dispose ( ) — DisposeResources (sync).
fn ds_dispose(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let o = this_stack(vm, &c.this, DSTACK, "dispose")?;
    if is_disposed(vm, o) {
        return Ok(Value::Undefined);
    }
    let res = take_resources(vm, o);
    // Keep the resources reachable (they are no longer in the stack).
    let holder = vm.new_array(res.clone());
    vm.root(&Value::Object(holder));
    let mut err: Option<Value> = None;
    for r in res.as_chunks::<3>().0.iter().rev() {
        let (value, method) = (&r[0], &r[1]);
        if method.is_undefined() {
            continue;
        }
        match vm.call(method, value.clone(), &[]) {
            Ok(_) => {}
            Err(Throw::Value(e)) => {
                err = Some(match err {
                    Some(prev) => new_suppressed(vm, e, prev),
                    None => e,
                });
                if let Some(e) = &err {
                    vm.root(e);
                }
            }
            Err(h) => return Err(h),
        }
    }
    match err {
        Some(e) => Err(Throw::Value(e)),
        None => Ok(Value::Undefined),
    }
}

// ------------------------------------------------- AsyncDisposableStack

fn init_async_disposable_stack(vm: &mut Vm) {
    let proto = vm.new_object();
    crate::util::make_ctor(
        vm,
        "AsyncDisposableStack",
        0,
        |vm, c| stack_ctor(vm, c, ADSTACK),
        proto,
    );
    vm.intrinsics_mut()
        .extra
        .insert("AsyncDisposableStackPrototype", proto);
    vm.define_method(proto, "adopt", 2, |vm, c| stack_adopt(vm, c, ADSTACK));
    vm.define_method(proto, "defer", 1, |vm, c| stack_defer(vm, c, ADSTACK));
    let dispose = vm.define_method(proto, "disposeAsync", 0, ads_dispose_async);
    vm.define_getter(
        proto,
        "disposed",
        |vm, c| stack_disposed(vm, c, ADSTACK),
        None,
    );
    vm.define_method(proto, "move", 0, |vm, c| stack_move(vm, c, ADSTACK));
    vm.define_method(proto, "use", 1, |vm, c| stack_use(vm, c, ADSTACK));
    let k = PropertyKey::Symbol(vm.symbols.async_dispose.clone());
    vm.define_value(proto, k, Value::Object(dispose), attrs::WC);
    to_string_tag(vm, proto, "AsyncDisposableStack");
}

/// AsyncDisposableStack.prototype.disposeAsync ( ).
fn ads_dispose_async(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let (p, res, rej) = vm.new_intrinsic_capability();
    let Some(o) = stack_slots(vm, &c.this, ADSTACK) else {
        let e = vm.make_error(
            oxide_js_vm::ErrorType::Type,
            "AsyncDisposableStack.prototype.disposeAsync called on incompatible receiver",
        );
        vm.call(&rej, Value::Undefined, &[e])?;
        return Ok(p);
    };
    if is_disposed(vm, o) {
        vm.call(&res, Value::Undefined, &[Value::Undefined])?;
        return Ok(p);
    }
    let resources = take_resources(vm, o);
    let count = resources.len() / 3;
    let mut slots = vec![
        res,
        rej,
        Value::Number(count as f64),
        Value::Bool(false),
        Value::Undefined,
        Value::Bool(false),
        Value::Bool(false),
    ];
    slots.extend(resources);
    let slots = vm.slot_values_from(slots);
    let job = vm.alloc(JsObject::new(None, ObjectKind::Slots(DJOB, slots)));
    dispose_step(vm, job)?;
    Ok(p)
}

fn jslot(vm: &Vm, job: ObjRef, i: usize) -> Value {
    match &vm.obj_for_kind(job).kind {
        ObjectKind::Slots(_, s) => s.get(i).cloned().unwrap_or_default(),
        _ => Value::Undefined,
    }
}

fn set_jslot(vm: &mut Vm, job: ObjRef, i: usize, v: Value) {
    if let ObjectKind::Slots(_, s) = &mut vm.obj_mut(job).kind
        && let Some(x) = s.get_mut(i)
    {
        *x = v;
    }
}

fn record_error(vm: &mut Vm, job: ObjRef, e: Value) {
    let e = if matches!(jslot(vm, job, J_HAS_ERR), Value::Bool(true)) {
        let prev = jslot(vm, job, J_ERR);
        new_suppressed(vm, e, prev)
    } else {
        e
    };
    set_jslot(vm, job, J_ERR, e);
    set_jslot(vm, job, J_HAS_ERR, Value::Bool(true));
}

fn job_on_fulfilled(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(Value::Object(job)) = vm.native_slots(c.callee).first().cloned() {
        dispose_step(vm, job)?;
    }
    Ok(Value::Undefined)
}

fn job_on_rejected(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(Value::Object(job)) = vm.native_slots(c.callee).first().cloned() {
        record_error(vm, job, c.arg(0));
        dispose_step(vm, job)?;
    }
    Ok(Value::Undefined)
}

/// Await(v) inside the disposal job: resumes `dispose_step` later.
fn job_await(vm: &mut Vm, job: ObjRef, v: Value) -> JsResult<()> {
    let pc = Value::Object(vm.intrinsics().promise);
    let p = match vm.promise_resolve(&pc, v) {
        Ok(p) => p,
        Err(Throw::Value(e)) => {
            // Await threw synchronously: continue with a throw completion
            // (still asynchronously, through a rejected promise).
            let (p, _, rej) = vm.new_intrinsic_capability();
            vm.call(&rej, Value::Undefined, &[e])?;
            p
        }
        Err(h) => return Err(h),
    };
    let f = vm.new_native_closure(job_on_fulfilled, vec![Value::Object(job)], 1);
    let r = vm.new_native_closure(job_on_rejected, vec![Value::Object(job)], 1);
    if let Value::Object(po) = p {
        vm.perform_promise_then(po, Value::Object(f), Value::Object(r), None);
    }
    Ok(())
}

/// Asynchronous DisposeResources: runs until the next Await or the end.
fn dispose_step(vm: &mut Vm, job: ObjRef) -> JsResult<()> {
    loop {
        let idx = match jslot(vm, job, J_INDEX) {
            Value::Number(n) => n as usize,
            _ => 0,
        };
        let needs_await = matches!(jslot(vm, job, J_NEEDS_AWAIT), Value::Bool(true));
        let has_awaited = matches!(jslot(vm, job, J_HAS_AWAITED), Value::Bool(true));
        if idx == 0 {
            if needs_await && !has_awaited {
                set_jslot(vm, job, J_NEEDS_AWAIT, Value::Bool(false));
                set_jslot(vm, job, J_HAS_AWAITED, Value::Bool(true));
                return job_await(vm, job, Value::Undefined);
            }
            if matches!(jslot(vm, job, J_HAS_ERR), Value::Bool(true)) {
                let rej = jslot(vm, job, J_REJECT);
                let e = jslot(vm, job, J_ERR);
                vm.call(&rej, Value::Undefined, &[e])?;
            } else {
                let res = jslot(vm, job, J_RESOLVE);
                vm.call(&res, Value::Undefined, &[Value::Undefined])?;
            }
            // Mark finished so a stray resumption does nothing harmful.
            set_jslot(vm, job, J_INDEX, Value::Number(0.0));
            return Ok(());
        }
        let base = J_RES + 3 * (idx - 1);
        let value = jslot(vm, job, base);
        let method = jslot(vm, job, base + 1);
        let is_async = matches!(jslot(vm, job, base + 2), Value::Bool(true));
        if !is_async && needs_await && !has_awaited {
            set_jslot(vm, job, J_NEEDS_AWAIT, Value::Bool(false));
            return job_await(vm, job, Value::Undefined);
        }
        set_jslot(vm, job, J_INDEX, Value::Number((idx - 1) as f64));
        if method.is_undefined() {
            set_jslot(vm, job, J_NEEDS_AWAIT, Value::Bool(true));
            continue;
        }
        match vm.call(&method, value, &[]) {
            Ok(r) => {
                if is_async {
                    set_jslot(vm, job, J_HAS_AWAITED, Value::Bool(true));
                    return job_await(vm, job, r);
                }
            }
            Err(Throw::Value(e)) => record_error(vm, job, e),
            Err(h) => return Err(h),
        }
    }
}

// ------------------------------------- %AsyncIteratorPrototype%[@@asyncDispose]

fn return_undefined(_vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(Value::Undefined)
}

/// %AsyncIteratorPrototype% [ @@asyncDispose ] ( ).
fn async_iterator_async_dispose(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let cap = vm.new_intrinsic_capability();
    let r = (|| -> JsResult<Option<Value>> {
        let m = vm.get_method(&c.this, &PropertyKey::from_static("return"))?;
        if m.is_undefined() {
            return Ok(None);
        }
        let result = vm.call(&m, c.this.clone(), &[])?;
        let pc = Value::Object(vm.intrinsics().promise);
        Ok(Some(vm.promise_resolve(&pc, result)?))
    })();
    match r {
        Ok(None) => {
            vm.call(&cap.1, Value::Undefined, &[Value::Undefined])?;
        }
        Ok(Some(Value::Object(w))) => {
            let f = vm.new_native_closure(return_undefined, Vec::new(), 1);
            vm.perform_promise_then(w, Value::Object(f), Value::Undefined, Some(cap.clone()));
        }
        Ok(Some(_)) => {}
        Err(Throw::Value(e)) => {
            vm.call(&cap.2, Value::Undefined, &[e])?;
        }
        Err(h) => return Err(h),
    }
    Ok(cap.0)
}
