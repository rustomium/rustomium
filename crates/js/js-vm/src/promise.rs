//! Promise abstract operations ([§27.2.1](https://tc39.es/ecma262/#sec-promise-abstract-operations)).

use crate::object::{JsObject, ObjectKind, PromiseData, PromiseState, Reaction, RealmId, tags};
use crate::value::{ObjRef, PropertyKey, Value};
use crate::vm::{Job, JsResult, Throw, Vm};

/// A PromiseCapability record: (promise, resolve, reject).
pub type Capability = (Value, Value, Value);

/// What a host is told about a rejected promise
/// ([HostPromiseRejectionTracker](https://tc39.es/ecma262/#sec-host-promise-rejection-tracker)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectionOperation {
    /// It was rejected and has no handler.
    Reject,
    /// It got its first handler after it was rejected.
    Handle,
}

fn resolve_fn(vm: &mut Vm, ctx: &crate::object::CallCtx<'_>) -> JsResult<Value> {
    let slots = vm.native_slots(ctx.callee).to_vec();
    let (Some(Value::Object(p)), Some(Value::Object(rec))) = (slots.first(), slots.get(1)) else {
        return Ok(Value::Undefined);
    };
    if vm.take_already_resolved(*rec) {
        return Ok(Value::Undefined);
    }
    vm.resolve_promise(*p, ctx.arg(0))?;
    Ok(Value::Undefined)
}

fn reject_fn(vm: &mut Vm, ctx: &crate::object::CallCtx<'_>) -> JsResult<Value> {
    let slots = vm.native_slots(ctx.callee).to_vec();
    let (Some(Value::Object(p)), Some(Value::Object(rec))) = (slots.first(), slots.get(1)) else {
        return Ok(Value::Undefined);
    };
    if vm.take_already_resolved(*rec) {
        return Ok(Value::Undefined);
    }
    vm.reject_promise(*p, ctx.arg(0));
    Ok(Value::Undefined)
}

fn capability_executor(vm: &mut Vm, ctx: &crate::object::CallCtx<'_>) -> JsResult<Value> {
    // slots[0] = record object holding [resolve, reject].
    let rec = vm.native_slots(ctx.callee).first().cloned();
    let Some(Value::Object(rec)) = rec else {
        return Ok(Value::Undefined);
    };
    let (res, rej) = match &vm.obj_for_kind(rec).kind {
        ObjectKind::Slots(_, v) => (v[0].clone(), v[1].clone()),
        _ => (Value::Undefined, Value::Undefined),
    };
    if !res.is_undefined() || !rej.is_undefined() {
        return Err(vm.type_error("Promise executor has already been invoked"));
    }
    if let ObjectKind::Slots(_, v) = &mut vm.obj_mut(rec).kind {
        v[0] = ctx.arg(0);
        v[1] = ctx.arg(1);
    }
    Ok(Value::Undefined)
}

impl Vm {
    fn take_already_resolved(&mut self, rec: ObjRef) -> bool {
        if let ObjectKind::Slots(_, v) = &mut self.obj_mut(rec).kind {
            let was = matches!(v.first(), Some(Value::Bool(true)));
            if let Some(s) = v.first_mut() {
                *s = Value::Bool(true);
            }
            return was;
        }
        true
    }

    /// Whether `v` is a promise object.
    pub fn is_promise(&self, v: &Value) -> bool {
        matches!(v, Value::Object(o) if matches!(self.obj_for_kind(*o).kind, ObjectKind::Promise(_)))
    }

    /// Allocates a pending promise with the given prototype.
    pub fn new_promise_object(&mut self, proto: ObjRef) -> ObjRef {
        self.alloc(JsObject::new(
            Some(proto),
            ObjectKind::Promise(Box::new(PromiseData {
                state: PromiseState::Pending,
                reactions: Vec::new(),
                handled: false,
                reported: false,
            })),
        ))
    }

    /// CreateResolvingFunctions.
    pub fn create_resolving_functions(&mut self, p: ObjRef) -> (Value, Value) {
        let proto = self.intrinsics().object_prototype;
        let slots = self.slot_values([Value::Bool(false)]);
        let rec = self.alloc(JsObject::new(
            Some(proto),
            ObjectKind::Slots(tags::RESOLVE_RECORD, slots),
        ));
        let slots = vec![Value::Object(p), Value::Object(rec)];
        let res = self.new_native_closure(resolve_fn, slots.clone(), 1);
        let rej = self.new_native_closure(reject_fn, slots, 1);
        (Value::Object(res), Value::Object(rej))
    }

    /// A capability for a new %Promise% of the current realm (no user code).
    pub fn new_intrinsic_capability(&mut self) -> Capability {
        let proto = self.intrinsics().promise_prototype;
        let p = self.new_promise_object(proto);
        let (res, rej) = self.create_resolving_functions(p);
        (Value::Object(p), res, rej)
    }

    /// NewPromiseCapability(C).
    pub fn new_promise_capability(&mut self, c: &Value) -> JsResult<Capability> {
        if !self.is_constructor(c) {
            return Err(self.type_error("Promise capability constructor is not a constructor"));
        }
        if let Value::Object(co) = c
            && self.realms.iter().any(|r| r.intrinsics.promise == *co)
        {
            let realm = self.get_function_realm(*co)?;
            let proto = self.realms[realm as usize].intrinsics.promise_prototype;
            let p = self.new_promise_object(proto);
            let (res, rej) = self.create_resolving_functions(p);
            return Ok((Value::Object(p), res, rej));
        }
        let proto = self.intrinsics().object_prototype;
        let slots = self.slot_values([Value::Undefined, Value::Undefined]);
        let rec = self.alloc(JsObject::new(
            Some(proto),
            ObjectKind::Slots(100_000, slots),
        ));
        let exec = self.new_native_closure(capability_executor, vec![Value::Object(rec)], 2);
        let promise = self.construct(c, &[Value::Object(exec)], None)?;
        let (res, rej) = match &self.obj_for_kind(rec).kind {
            ObjectKind::Slots(_, v) => (v[0].clone(), v[1].clone()),
            _ => (Value::Undefined, Value::Undefined),
        };
        if !self.is_callable(&res) || !self.is_callable(&rej) {
            return Err(self.type_error("Promise resolve or reject function is not callable"));
        }
        Ok((promise, res, rej))
    }

    /// Promise Resolve Functions core ([§27.2.1.3.2](https://tc39.es/ecma262/#sec-promise-resolve-functions)).
    pub fn resolve_promise(&mut self, p: ObjRef, resolution: Value) -> JsResult<()> {
        if let Value::Object(r) = &resolution {
            if *r == p {
                let e = self.make_error(
                    crate::vm::ErrorType::Type,
                    "Chaining cycle detected for promise",
                );
                self.reject_promise(p, e);
                return Ok(());
            }
            let then = match self.get(*r, &PropertyKey::from_static("then"), &resolution) {
                Ok(t) => t,
                Err(Throw::Value(e)) => {
                    self.reject_promise(p, e);
                    return Ok(());
                }
                Err(h) => return Err(h),
            };
            if self.is_callable(&then) {
                self.enqueue_job(Job::ResolveThenable {
                    promise: Value::Object(p),
                    thenable: resolution,
                    then,
                });
                return Ok(());
            }
        }
        self.fulfill_promise(p, resolution);
        Ok(())
    }

    fn settle(&mut self, p: ObjRef, state: PromiseState, fulfill: bool) {
        let reactions = match &mut self.obj_mut(p).kind {
            ObjectKind::Promise(d) => {
                if !matches!(d.state, PromiseState::Pending) {
                    return;
                }
                d.state = state.clone();
                std::mem::take(&mut d.reactions)
            }
            _ => return,
        };
        if !fulfill
            && self.track_rejections
            && matches!(&self.obj_for_kind(p).kind, ObjectKind::Promise(d) if !d.handled)
        {
            // HostPromiseRejectionTracker(promise, "reject").
            let track = self
                .rejection_hook
                .is_none_or(|hook| hook(self, p, RejectionOperation::Reject));
            if track {
                self.note_unhandled_rejection(p);
            }
        }
        let arg = match state {
            PromiseState::Fulfilled(v) | PromiseState::Rejected(v) => v,
            PromiseState::Pending => Value::Undefined,
        };
        for r in reactions {
            if r.fulfill == fulfill {
                self.enqueue_job(Job::Reaction {
                    reaction: r,
                    argument: arg.clone(),
                });
            }
        }
    }

    /// FulfillPromise.
    pub fn fulfill_promise(&mut self, p: ObjRef, v: Value) {
        self.settle(p, PromiseState::Fulfilled(v), true);
    }

    /// RejectPromise.
    pub fn reject_promise(&mut self, p: ObjRef, reason: Value) {
        self.settle(p, PromiseState::Rejected(reason), false);
    }

    /// PerformPromiseThen ([§27.2.5.4.1](https://tc39.es/ecma262/#sec-performpromisethen)).
    pub fn perform_promise_then(
        &mut self,
        p: ObjRef,
        on_fulfilled: Value,
        on_rejected: Value,
        capability: Option<Capability>,
    ) {
        let f = self.is_callable(&on_fulfilled).then_some(on_fulfilled);
        let r = self.is_callable(&on_rejected).then_some(on_rejected);
        let fr = Reaction {
            capability: capability.clone(),
            fulfill: true,
            handler: f,
            context: self.continuation_data.clone(),
        };
        let rr = Reaction {
            capability,
            fulfill: false,
            handler: r,
            context: self.continuation_data.clone(),
        };
        let state = match &self.obj_for_kind(p).kind {
            ObjectKind::Promise(d) => d.state.clone(),
            _ => return,
        };
        match state {
            PromiseState::Pending => {
                if let ObjectKind::Promise(d) = &mut self.obj_mut(p).kind {
                    d.reactions.push(fr);
                    d.reactions.push(rr);
                }
            }
            PromiseState::Fulfilled(v) => self.enqueue_job(Job::Reaction {
                reaction: fr,
                argument: v,
            }),
            PromiseState::Rejected(v) => self.enqueue_job(Job::Reaction {
                reaction: rr,
                argument: v,
            }),
        }
        self.mark_promise_handled(p);
    }

    /// Sets `[[PromiseIsHandled]]` of `p`.
    pub fn mark_promise_handled(&mut self, p: ObjRef) {
        let (was_handled, reported) = match &mut self.obj_mut(p).kind {
            ObjectKind::Promise(d) => (
                std::mem::replace(&mut d.handled, true),
                std::mem::take(&mut d.reported),
            ),
            _ => return,
        };
        if was_handled {
            return;
        }
        // HostPromiseRejectionTracker(promise, "handle"). (One that waits
        // to be reported is left out then: only the last is dropped here,
        // which `Promise.reject(…).catch(…)` and `await` add and take.)
        if reported {
            if let Some(hook) = self.rejection_hook {
                hook(self, p, RejectionOperation::Handle);
            }
        } else if matches!(self.unhandled_rejections.last(), Some((v, _)) if v.as_object() == Some(p))
        {
            self.unhandled_rejections.pop();
        }
    }

    fn note_unhandled_rejection(&mut self, p: ObjRef) {
        // (Those handled since go before the list grows: a long run of
        // microtasks does not keep them alive.)
        if self.unhandled_rejections.len() == self.unhandled_rejections.capacity() {
            let mut list = std::mem::take(&mut self.unhandled_rejections);
            list.retain(|(v, _)| {
                v.as_object()
                    .is_some_and(|p| self.unhandled_rejection(p).is_some())
            });
            // (Room for as many again: looking through them is paid for.)
            list.reserve(list.len().max(16));
            self.unhandled_rejections = list;
        }
        self.unhandled_rejections
            .push((Value::Object(p), self.realm));
    }

    /// The reason `p` was rejected with, if it was.
    pub fn rejection_reason(&self, p: ObjRef) -> Option<Value> {
        match &self.try_obj(p)?.kind {
            ObjectKind::Promise(d) => match &d.state {
                PromiseState::Rejected(r) => Some(r.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    /// The reason `p` was rejected with, if it was and has no handler.
    pub fn unhandled_rejection(&self, p: ObjRef) -> Option<Value> {
        let handled = matches!(&self.try_obj(p)?.kind, ObjectKind::Promise(d) if d.handled);
        if handled {
            None
        } else {
            self.rejection_reason(p)
        }
    }

    /// Notes that the host reported `p` as rejected without a handler:
    /// [`Vm::rejection_hook`] is told if it gets one. (The promise knows
    /// it: nothing keeps it alive for that.)
    pub fn mark_rejection_reported(&mut self, p: ObjRef) {
        if let ObjectKind::Promise(d) = &mut self.obj_mut(p).kind
            && !d.handled
        {
            d.reported = true;
        }
    }

    /// Takes the promises rejected without a handler since the last call
    /// that still have none (with [`Vm::track_rejections`] on), with their
    /// rejection reasons and the realms that were running: HTML's
    /// "about-to-be-notified rejected promises list", reported by the host
    /// after a microtask checkpoint.
    pub fn take_unhandled_rejections(&mut self) -> Vec<(ObjRef, Value, RealmId)> {
        if self.unhandled_rejections.is_empty() {
            return Vec::new();
        }
        std::mem::take(&mut self.unhandled_rejections)
            .into_iter()
            .filter_map(|(v, realm)| {
                let p = v.as_object()?;
                Some((p, self.unhandled_rejection(p)?, realm))
            })
            .collect()
    }

    /// PromiseResolve(C, x).
    pub fn promise_resolve(&mut self, c: &Value, x: Value) -> JsResult<Value> {
        if self.is_promise(&x)
            && let Value::Object(xo) = &x
        {
            let ctor = self.get(*xo, &PropertyKey::from_static("constructor"), &x)?;
            if crate::conv::same_value(&ctor, c) {
                return Ok(x);
            }
        }
        let (p, res, _) = self.new_promise_capability(c)?;
        self.call(&res, Value::Undefined, &[x])?;
        Ok(p)
    }

    pub(crate) fn promise_reaction_job(
        &mut self,
        reaction: Reaction,
        argument: Value,
    ) -> JsResult<()> {
        let result = match &reaction.handler {
            None => {
                if reaction.fulfill {
                    Ok(argument)
                } else {
                    Err(Throw::Value(argument))
                }
            }
            Some(h) => self.call(h, Value::Undefined, &[argument]),
        };
        let Some((_, res, rej)) = reaction.capability else {
            return match result {
                Err(Throw::Halt(h)) => Err(Throw::Halt(h)),
                _ => Ok(()),
            };
        };
        match result {
            Ok(v) => {
                self.call(&res, Value::Undefined, &[v])?;
            }
            Err(Throw::Value(e)) => {
                self.call(&rej, Value::Undefined, &[e])?;
            }
            Err(h) => return Err(h),
        }
        Ok(())
    }

    pub(crate) fn promise_resolve_thenable_job(
        &mut self,
        promise: Value,
        thenable: Value,
        then: Value,
    ) -> JsResult<()> {
        let Value::Object(p) = promise else {
            return Ok(());
        };
        let (res, rej) = self.create_resolving_functions(p);
        match self.call(&then, thenable, &[res, rej.clone()]) {
            Ok(_) => Ok(()),
            Err(Throw::Value(e)) => {
                self.call(&rej, Value::Undefined, &[e])?;
                Ok(())
            }
            Err(h) => Err(h),
        }
    }
}
