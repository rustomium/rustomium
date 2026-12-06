//! Generators, async functions and async generators
//! ([§27.5](https://tc39.es/ecma262/#sec-generator-objects),
//! [§27.7](https://tc39.es/ecma262/#sec-async-function-objects),
//! [§27.6](https://tc39.es/ecma262/#sec-asyncgenerator-objects)).
//!
//! All three suspend by returning their [`Frame`] from `Vm::run`; the
//! frame is stored in the coroutine object and pushed again on resumption.
//! `await` subscribes native reaction closures to a promise that resume the
//! coroutine from the job queue.

use std::collections::VecDeque;

use crate::interp::{Frame, Outcome};
use crate::object::{
    AsyncGenRequest, CallCtx, CoroutineData, CoroutineKind, GenState, JsObject, ObjectKind,
    ResumeKind,
};
use crate::promise::Capability;
use crate::value::{ObjRef, PropertyKey, Value};
use crate::vm::{JsResult, Throw, Vm};

fn await_fulfilled(vm: &mut Vm, ctx: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(Value::Object(co)) = vm.native_slots(ctx.callee).first().cloned() {
        vm.resume_coroutine(co, ResumeKind::Next, ctx.arg(0))?;
    }
    Ok(Value::Undefined)
}

fn await_rejected(vm: &mut Vm, ctx: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(Value::Object(co)) = vm.native_slots(ctx.callee).first().cloned() {
        vm.resume_coroutine(co, ResumeKind::Throw, ctx.arg(0))?;
    }
    Ok(Value::Undefined)
}

fn await_return_fulfilled(vm: &mut Vm, ctx: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(Value::Object(g)) = vm.native_slots(ctx.callee).first().cloned() {
        vm.set_gen_state(g, GenState::Completed);
        vm.async_gen_complete_step(g, Ok(ctx.arg(0)), true)?;
        vm.async_gen_drain_queue(g)?;
    }
    Ok(Value::Undefined)
}

fn await_return_rejected(vm: &mut Vm, ctx: &CallCtx<'_>) -> JsResult<Value> {
    if let Some(Value::Object(g)) = vm.native_slots(ctx.callee).first().cloned() {
        vm.set_gen_state(g, GenState::Completed);
        vm.async_gen_complete_step(g, Err(ctx.arg(0)), true)?;
        vm.async_gen_drain_queue(g)?;
    }
    Ok(Value::Undefined)
}

impl Vm {
    fn coroutine(&mut self, o: ObjRef) -> Option<&mut CoroutineData> {
        match &mut self.obj_mut(o).kind {
            ObjectKind::Coroutine(c) => Some(c),
            _ => None,
        }
    }

    fn set_gen_state(&mut self, o: ObjRef, s: GenState) {
        if let Some(c) = self.coroutine(o) {
            c.state = s;
        }
    }

    fn gen_state(&self, o: ObjRef) -> Option<(GenState, CoroutineKind)> {
        match &self.obj_for_kind(o).kind {
            ObjectKind::Coroutine(c) => Some((c.state, c.kind)),
            _ => None,
        }
    }

    pub(crate) fn start_generator(
        &mut self,
        f: ObjRef,
        this: Value,
        args: &[Value],
    ) -> JsResult<Value> {
        let frame = self.prepare_frame(f, this, args.to_vec(), Value::Undefined, false)?;
        let is_async = frame.code.is_async;
        match self.run(frame, None)? {
            Outcome::GeneratorStart(frame) => {
                let default: fn(&crate::realm::Intrinsics) -> ObjRef = if is_async {
                    |i| i.async_generator_prototype
                } else {
                    |i| i.generator_prototype
                };
                let proto = self.get_prototype_from_constructor(f, default)?;
                let kind = if is_async {
                    CoroutineKind::AsyncGenerator
                } else {
                    CoroutineKind::Generator
                };
                let o = self.alloc(JsObject::new(
                    Some(proto),
                    ObjectKind::Coroutine(Box::new(CoroutineData {
                        state: GenState::SuspendedStart,
                        frame: Some(frame),
                        capability: None,
                        queue: VecDeque::new(),
                        kind,
                        module: None,
                    })),
                ));
                Ok(Value::Object(o))
            }
            Outcome::Return(v) => Ok(v),
            _ => Err(self.type_error("generator suspended before start")),
        }
    }

    /// GeneratorResume / GeneratorResumeAbrupt: returns the iterator result.
    pub fn generator_resume(
        &mut self,
        generator: &Value,
        kind: ResumeKind,
        value: Value,
    ) -> JsResult<Value> {
        let Value::Object(g) = generator else {
            return Err(self.type_error("not a generator object"));
        };
        let g = *g;
        let Some((state, CoroutineKind::Generator)) = self.gen_state(g) else {
            return Err(self.type_error("not a generator object"));
        };
        match state {
            GenState::Executing => return Err(self.type_error("Generator is already running")),
            GenState::Completed | GenState::AwaitingReturn => {
                return match kind {
                    ResumeKind::Next => Ok(self.create_iter_result(Value::Undefined, true)),
                    ResumeKind::Return => Ok(self.create_iter_result(value, true)),
                    ResumeKind::Throw => Err(Throw::Value(value)),
                };
            }
            GenState::SuspendedStart if kind != ResumeKind::Next => {
                self.set_gen_state(g, GenState::Completed);
                if let Some(c) = self.coroutine(g) {
                    c.frame = None;
                }
                return match kind {
                    ResumeKind::Return => Ok(self.create_iter_result(value, true)),
                    _ => Err(Throw::Value(value)),
                };
            }
            _ => {}
        }
        let Some(mut frame) = self.coroutine(g).and_then(|c| c.frame.take()) else {
            return Err(self.type_error("generator has no frame"));
        };
        self.set_gen_state(g, GenState::Executing);
        let inject = match kind {
            ResumeKind::Next => {
                frame.acc = value;
                None
            }
            ResumeKind::Return => {
                frame.acc = value;
                frame.resume_return = true;
                None
            }
            ResumeKind::Throw => Some(value),
        };
        let result = self.run(*frame, inject);
        match result {
            Ok(Outcome::Yield(v, raw, frame)) => {
                if let Some(c) = self.coroutine(g) {
                    c.frame = Some(frame);
                    c.state = GenState::SuspendedYield;
                }
                if raw {
                    Ok(v)
                } else {
                    Ok(self.create_iter_result(v, false))
                }
            }
            Ok(Outcome::Return(v)) => {
                self.set_gen_state(g, GenState::Completed);
                Ok(self.create_iter_result(v, true))
            }
            Ok(_) => {
                self.set_gen_state(g, GenState::Completed);
                Err(self.type_error("unexpected suspension in a generator"))
            }
            Err(e) => {
                self.set_gen_state(g, GenState::Completed);
                Err(e)
            }
        }
    }

    // --------------------------------------------------------- async functions

    pub(crate) fn start_async_function(
        &mut self,
        f: ObjRef,
        this: Value,
        args: &[Value],
    ) -> JsResult<Value> {
        let cap = self.new_intrinsic_capability();
        let promise = cap.0.clone();
        let co = self.alloc(JsObject::new(
            None,
            ObjectKind::Coroutine(Box::new(CoroutineData {
                state: GenState::Executing,
                frame: None,
                capability: Some(cap),
                queue: VecDeque::new(),
                kind: CoroutineKind::AsyncFunction,
                module: None,
            })),
        ));
        let frame = self.prepare_frame(f, this, args.to_vec(), Value::Undefined, false)?;
        self.async_function_step(co, frame, None)?;
        Ok(promise)
    }

    /// Starts an async coroutine for an arbitrary frame (used for async
    /// module bodies). Returns the promise.
    pub(crate) fn start_async_frame(
        &mut self,
        frame: Frame,
        module: Option<u32>,
    ) -> JsResult<Value> {
        let cap = self.new_intrinsic_capability();
        let promise = cap.0.clone();
        let co = self.alloc(JsObject::new(
            None,
            ObjectKind::Coroutine(Box::new(CoroutineData {
                state: GenState::Executing,
                frame: None,
                capability: Some(cap),
                queue: VecDeque::new(),
                kind: CoroutineKind::AsyncFunction,
                module,
            })),
        ));
        self.async_function_step(co, frame, None)?;
        Ok(promise)
    }

    fn async_function_step(
        &mut self,
        co: ObjRef,
        frame: Frame,
        inject: Option<Value>,
    ) -> JsResult<()> {
        self.root(&Value::Object(co));
        let cap = self.coroutine(co).and_then(|c| c.capability.clone());
        let Some((_, res, rej)) = cap else {
            return Ok(());
        };
        match self.run(frame, inject) {
            Ok(Outcome::Return(v)) => {
                self.set_gen_state(co, GenState::Completed);
                self.call(&res, Value::Undefined, &[v])?;
            }
            Ok(Outcome::Await(v, frame)) => {
                if let Some(c) = self.coroutine(co) {
                    c.frame = Some(frame);
                }
                self.await_value(co, v)?;
            }
            Ok(_) => {
                let e = self.make_error(
                    crate::vm::ErrorType::Type,
                    "unexpected yield in async function",
                );
                self.call(&rej, Value::Undefined, &[e])?;
            }
            Err(Throw::Value(e)) => {
                self.set_gen_state(co, GenState::Completed);
                self.call(&rej, Value::Undefined, &[e])?;
            }
            Err(h) => return Err(h),
        }
        Ok(())
    }

    /// Await(v) for coroutine `co`.
    fn await_value(&mut self, co: ObjRef, v: Value) -> JsResult<()> {
        let pc = Value::Object(self.intrinsics().promise);
        let promise = match self.promise_resolve(&pc, v) {
            Ok(p) => p,
            Err(Throw::Value(e)) => return self.resume_coroutine(co, ResumeKind::Throw, e),
            Err(h) => return Err(h),
        };
        let Value::Object(p) = promise else {
            return Ok(());
        };
        let f = self.new_native_closure(await_fulfilled, vec![Value::Object(co)], 1);
        let r = self.new_native_closure(await_rejected, vec![Value::Object(co)], 1);
        self.perform_promise_then(p, Value::Object(f), Value::Object(r), None);
        Ok(())
    }

    /// Resumes a suspended async coroutine after an await.
    pub fn resume_coroutine(&mut self, co: ObjRef, kind: ResumeKind, value: Value) -> JsResult<()> {
        let Some(c) = self.coroutine(co) else {
            return Ok(());
        };
        let ck = c.kind;
        let Some(mut frame) = c.frame.take() else {
            return Ok(());
        };
        let inject = match kind {
            ResumeKind::Throw => Some(value),
            _ => {
                frame.acc = value;
                None
            }
        };
        match ck {
            CoroutineKind::AsyncFunction => self.async_function_step(co, *frame, inject),
            CoroutineKind::AsyncGenerator => self.async_gen_run(co, *frame, inject),
            CoroutineKind::Generator => Ok(()),
        }
    }

    // ---------------------------------------------------------- async generators

    /// AsyncGenerator.prototype.next/return/throw: enqueues a request and
    /// returns its promise ([§27.6.3](https://tc39.es/ecma262/#sec-asyncgenerator-abstract-operations)).
    pub fn async_generator_enqueue(
        &mut self,
        generator: &Value,
        kind: ResumeKind,
        value: Value,
    ) -> JsResult<Value> {
        let cap = self.new_intrinsic_capability();
        let promise = cap.0.clone();
        let g = match generator {
            Value::Object(g)
                if matches!(self.gen_state(*g), Some((_, CoroutineKind::AsyncGenerator))) =>
            {
                *g
            }
            _ => {
                let e = self.make_error(crate::vm::ErrorType::Type, "not an async generator");
                self.call(&cap.2, Value::Undefined, &[e])?;
                return Ok(promise);
            }
        };
        let (mut state, _) = self.gen_state(g).expect("checked above");
        match kind {
            ResumeKind::Next => {
                if state == GenState::Completed {
                    let r = self.create_iter_result(Value::Undefined, true);
                    self.call(&cap.1, Value::Undefined, &[r])?;
                    return Ok(promise);
                }
            }
            ResumeKind::Throw => {
                if state == GenState::SuspendedStart {
                    self.set_gen_state(g, GenState::Completed);
                    if let Some(c) = self.coroutine(g) {
                        c.frame = None;
                    }
                    state = GenState::Completed;
                }
                if state == GenState::Completed {
                    self.call(&cap.2, Value::Undefined, &[value])?;
                    return Ok(promise);
                }
            }
            ResumeKind::Return => {}
        }
        if let Some(c) = self.coroutine(g) {
            c.queue.push_back(AsyncGenRequest {
                kind,
                value: value.clone(),
                capability: cap,
            });
        }
        match (kind, state) {
            (ResumeKind::Return, GenState::SuspendedStart | GenState::Completed) => {
                self.set_gen_state(g, GenState::AwaitingReturn);
                if let Some(c) = self.coroutine(g) {
                    c.frame = None;
                }
                self.async_gen_await_return(g)?;
            }
            (_, GenState::SuspendedStart | GenState::SuspendedYield) => {
                self.async_gen_resume(g, kind, value)?;
            }
            _ => {}
        }
        Ok(promise)
    }

    fn async_gen_resume(&mut self, g: ObjRef, kind: ResumeKind, value: Value) -> JsResult<()> {
        let Some(mut frame) = self.coroutine(g).and_then(|c| c.frame.take()) else {
            return Ok(());
        };
        self.set_gen_state(g, GenState::Executing);
        let inject = match kind {
            ResumeKind::Next => {
                frame.acc = value;
                None
            }
            ResumeKind::Return => {
                frame.acc = value;
                frame.resume_return = true;
                None
            }
            ResumeKind::Throw => Some(value),
        };
        self.async_gen_run(g, *frame, inject)
    }

    fn async_gen_run(&mut self, g: ObjRef, frame: Frame, inject: Option<Value>) -> JsResult<()> {
        self.root(&Value::Object(g));
        match self.run(frame, inject) {
            Ok(Outcome::Yield(v, _, frame)) => {
                if let Some(c) = self.coroutine(g) {
                    c.frame = Some(frame);
                    c.state = GenState::SuspendedYield;
                }
                self.async_gen_complete_step(g, Ok(v), false)?;
                let next = self
                    .coroutine(g)
                    .and_then(|c| c.queue.front().map(|r| (r.kind, r.value.clone())));
                if let Some((k, v)) = next {
                    self.async_gen_resume(g, k, v)?;
                }
                Ok(())
            }
            Ok(Outcome::Await(v, frame)) => {
                if let Some(c) = self.coroutine(g) {
                    c.frame = Some(frame);
                }
                self.await_value(g, v)
            }
            Ok(Outcome::Return(v)) => {
                self.set_gen_state(g, GenState::Completed);
                self.async_gen_complete_step(g, Ok(v), true)?;
                self.async_gen_drain_queue(g)
            }
            Ok(Outcome::GeneratorStart(_)) => Ok(()),
            Err(Throw::Value(e)) => {
                self.set_gen_state(g, GenState::Completed);
                self.async_gen_complete_step(g, Err(e), true)?;
                self.async_gen_drain_queue(g)
            }
            Err(h) => Err(h),
        }
    }

    /// AsyncGeneratorCompleteStep.
    fn async_gen_complete_step(
        &mut self,
        g: ObjRef,
        completion: Result<Value, Value>,
        done: bool,
    ) -> JsResult<()> {
        let Some(req) = self.coroutine(g).and_then(|c| c.queue.pop_front()) else {
            return Ok(());
        };
        let (_, res, rej): Capability = req.capability;
        match completion {
            Err(e) => {
                self.call(&rej, Value::Undefined, &[e])?;
            }
            Ok(v) => {
                let r = self.create_iter_result(v, done);
                self.call(&res, Value::Undefined, &[r])?;
            }
        }
        Ok(())
    }

    /// AsyncGeneratorDrainQueue.
    fn async_gen_drain_queue(&mut self, g: ObjRef) -> JsResult<()> {
        loop {
            let Some((kind, value)) = self
                .coroutine(g)
                .and_then(|c| c.queue.front().map(|r| (r.kind, r.value.clone())))
            else {
                return Ok(());
            };
            match kind {
                ResumeKind::Return => {
                    self.set_gen_state(g, GenState::AwaitingReturn);
                    return self.async_gen_await_return(g);
                }
                ResumeKind::Throw => self.async_gen_complete_step(g, Err(value), true)?,
                ResumeKind::Next => self.async_gen_complete_step(g, Ok(Value::Undefined), true)?,
            }
        }
    }

    /// AsyncGeneratorAwaitReturn.
    fn async_gen_await_return(&mut self, g: ObjRef) -> JsResult<()> {
        let Some(value) = self
            .coroutine(g)
            .and_then(|c| c.queue.front().map(|r| r.value.clone()))
        else {
            return Ok(());
        };
        let pc = Value::Object(self.intrinsics().promise);
        let promise = match self.promise_resolve(&pc, value) {
            Ok(p) => p,
            Err(Throw::Value(e)) => {
                self.set_gen_state(g, GenState::Completed);
                self.async_gen_complete_step(g, Err(e), true)?;
                return self.async_gen_drain_queue(g);
            }
            Err(h) => return Err(h),
        };
        let Value::Object(p) = promise else {
            return Ok(());
        };
        let f = self.new_native_closure(await_return_fulfilled, vec![Value::Object(g)], 1);
        let r = self.new_native_closure(await_return_rejected, vec![Value::Object(g)], 1);
        self.perform_promise_then(p, Value::Object(f), Value::Object(r), None);
        Ok(())
    }

    /// Whether `v` is a generator object of the given kind.
    pub fn is_coroutine_kind(&self, v: &Value, kind: CoroutineKind) -> bool {
        matches!(v, Value::Object(o) if matches!(&self.obj_for_kind(*o).kind, ObjectKind::Coroutine(c) if c.kind == kind))
    }

    /// Placeholder to keep the property-key import used.
    #[allow(dead_code)]
    fn generator_key() -> PropertyKey {
        PropertyKey::from_static("next")
    }
}
