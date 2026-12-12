//! Callbacks from built-ins (design-js-perf-plan.md V5 step 2).
//!
//! `Array.prototype.map`, `filter`, `forEach` and the other built-ins that
//! call a function once per element classify the function once
//! ([`Vm::callback`]) and then call it through [`Vm::call_callback`]. For a
//! plain bytecode function (not a class constructor, generator or async
//! function) what [`Vm::call`] looks up on every call is looked up once:
//! the code block (compiled on the first call if it is lazy, as a call
//! does), its environment, realm and script, whether `this` needs binding,
//! and the caller's accumulator. Each call then pushes the frame directly
//! and, when the function has compiled code that can run, enters that code
//! without the interpreter loop; a return from compiled code (the common
//! case) pops the frame right there. Anything else (an exception, compiled
//! code that leaves for the interpreter, a callee that is not compiled yet)
//! continues in the interpreter loop exactly as after a generic call's
//! entry into compiled code. Bound functions, proxies, native functions,
//! class constructors, generators and async functions take [`Vm::call`].
//!
//! Each call is a complete call: the frame is pushed and popped around it,
//! so nothing the built-in does between calls (element reads that run
//! getters, `[[DefineOwnProperty]]` on a species result, errors it throws)
//! sees the callee's frame or realm.
//!
//! [`Vm::call`] itself runs a plain bytecode function the same way, for
//! one call ([`Vm::call_bytecode_once`]): proxy traps, accessors called
//! through it, promise jobs and the embedder's calls enter compiled code
//! directly too.
//!
//! `OXJS_CALLBACK_FAST=0` sends every callback through [`Vm::call`] and
//! [`Vm::call`] through the interpreter loop's entry (`run_function`), for
//! A/B runs. `OXJS_IC_STATS` counts the calls of prepared callbacks
//! (`callback_fast`, also in `callback`), the single calls through
//! [`Vm::call`] (`callback_once`) and, of both, those answered by compiled
//! code without the interpreter loop (`callback_jit`).

use std::rc::Rc;

use oxide_js_bytecode::code::{CodeBlock, CodeKind};

use super::{ActiveFrame, Outcome};
use crate::icstats::{self, C};
use crate::jit::{EXIT_FRAMES, EXIT_THROW, RETURN_BIT};
use crate::object::{ObjectKind, RealmId};
use crate::value::{EnvRef, ObjRef, RawValue, Value};
use crate::vm::{JsResult, Throw, Vm};

/// A function a built-in calls repeatedly (see the module docs).
#[derive(Debug)]
pub struct Callback {
    f: Value,
    plain: Option<Plain>,
}

/// What a call of a plain bytecode function needs, looked up once.
#[derive(Debug)]
struct Plain {
    func: ObjRef,
    code: Rc<CodeBlock>,
    env: EnvRef,
    realm: RealmId,
    sm: Option<u32>,
    /// `code` is the stub of a lazily compiled function.
    lazy: bool,
    /// `this` is bound without conversion (arrow or strict code).
    this_as_is: bool,
    /// The accumulator when the built-in started calling (each call
    /// restores it, as [`Vm::call`] does).
    saved_acc: Value,
    /// The JIT state of `code` last found ready (0: none).
    ready: u64,
}

impl Callback {
    /// The function.
    pub fn function(&self) -> &Value {
        &self.f
    }
}

/// Whether callbacks take the prepared path (`OXJS_CALLBACK_FAST`, default
/// on).
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !std::env::var("OXJS_CALLBACK_FAST").is_ok_and(|v| v.trim() == "0"))
}

impl Vm {
    /// Prepares calls of `f` (callable or not: a non-callable value fails
    /// at the call, as [`Vm::call`] does).
    pub fn callback(&mut self, f: &Value) -> Callback {
        let mut plain = None;
        if enabled()
            && let Value::Object(o) = *f
            && let ObjectKind::Function(fd) = &self.obj_for_kind(o).kind
        {
            let code = &fd.code;
            if !code.is_generator
                && !code.is_async
                && !matches!(
                    code.kind,
                    CodeKind::ClassConstructor | CodeKind::DerivedConstructor
                )
            {
                let this_as_is = code.kind == CodeKind::Arrow || code.strict;
                let (code, env, realm, sm) =
                    (code.clone(), fd.env, fd.realm, fd.script_or_module);
                let saved_acc = self.acc_val();
                self.root(&saved_acc);
                plain = Some(Plain {
                    func: o,
                    lazy: code.lazy.is_some(),
                    code,
                    env,
                    realm,
                    sm,
                    this_as_is,
                    saved_acc,
                    ready: 0,
                });
            }
        }
        Callback {
            f: f.clone(),
            plain,
        }
    }

    /// Call(F, `this`, `args`) for a callback prepared by [`Vm::callback`].
    pub fn call_callback(
        &mut self,
        cb: &mut Callback,
        this: &Value,
        args: &[Value],
    ) -> JsResult<Value> {
        let Some(p) = cb.plain.as_mut() else {
            return self.call(&cb.f, this.clone(), args);
        };
        if icstats::on() {
            self.count_callback();
            icstats::count(C::CallbackFast);
            // Calls back from the callback's own code are its own.
            let prev = icstats::set_native(None);
            let r = self.call_plain(p, this, args);
            icstats::set_native(prev);
            return r;
        }
        self.call_plain(p, this, args)
    }

    /// [`Vm::call`] of plain bytecode function `o` (not a class
    /// constructor, generator or async function): the path of
    /// [`Vm::call_callback`] for one call (proxy traps, getters and setters
    /// called through [`Vm::call`], promise jobs, the embedder).
    pub(crate) fn call_bytecode_once(
        &mut self,
        o: ObjRef,
        this: &Value,
        args: &[Value],
    ) -> JsResult<Value> {
        let ObjectKind::Function(fd) = &self.obj_for_kind(o).kind else {
            return Err(self.type_error("not a bytecode function"));
        };
        let this_as_is = fd.code.kind == CodeKind::Arrow || fd.code.strict;
        let mut p = Plain {
            func: o,
            lazy: fd.code.lazy.is_some(),
            code: fd.code.clone(),
            env: fd.env,
            realm: fd.realm,
            sm: fd.script_or_module,
            this_as_is,
            saved_acc: Value::Undefined,
            ready: 0,
        };
        p.saved_acc = self.acc_val();
        self.root(&p.saved_acc);
        if icstats::on() {
            icstats::count(C::CallbackOnce);
        }
        self.call_plain(&mut p, this, args)
    }

    /// A call of plain bytecode function `p` (PrepareForOrdinaryCall,
    /// OrdinaryCallBindThis, OrdinaryCallEvaluateBody).
    fn call_plain(&mut self, p: &mut Plain, this: &Value, args: &[Value]) -> JsResult<Value> {
        // The checks and steps of `run_with` and `push_function_frame`, in
        // their order.
        self.check_stack()?;
        if self.frames.len() >= self.max_frames {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        if p.lazy {
            p.code = self.compile_lazy(p.func, &p.code)?;
            p.lazy = false;
        }
        let this = match this {
            Value::Object(_) => self.shapes.prims.raw(this),
            _ if p.this_as_is => self.shapes.prims.raw(this),
            Value::Undefined | Value::Null | Value::Empty => {
                RawValue::Object(self.realms[p.realm as usize].global_this)
            }
            v => {
                let b = self.bind_this(&p.code, p.realm, v.clone(), false)?;
                self.shapes.prims.raw(&b)
            }
        };
        let saved_realm = self.realm;
        let roots_mark = self.roots_mark();
        let base = self.stack.len();
        let n = p.code.num_regs as usize;
        self.stack.reserve(args.len() + n);
        for v in args {
            let r = match RawValue::plain(v) {
                Some(r) => r,
                None => self.shapes.prims.raw(v),
            };
            self.stack.push(r);
        }
        let rb = self.stack.len();
        self.stack.resize(rb + n, RawValue::Undefined);
        self.realm = p.realm;
        let entry = self.frames.len();
        self.frames.push(ActiveFrame {
            code: p.code.clone(),
            pc: 0,
            base,
            argc: args.len() as u32,
            regs: rb,
            env: p.env,
            env_depth: 0,
            this,
            new_target: RawValue::Undefined,
            func: Some(p.func),
            realm: p.realm,
            construct: false,
            resume_return: false,
            script_or_module: p.sm,
            virt: 0,
            result: RawValue::Empty,
        });
        let r = if crate::vm::interp_profile::on() {
            use crate::vm::interp_profile as prof;
            let o = prof::set_origin(prof::ORIGIN_NATIVE);
            let r = self.run_callback_frame(p, entry, roots_mark);
            prof::set_origin(o);
            r
        } else {
            self.run_callback_frame(p, entry, roots_mark)
        };
        self.frames.truncate(entry);
        self.stack.truncate(base);
        self.set_acc(&p.saved_acc);
        self.realm = saved_realm;
        self.roots_truncate(roots_mark);
        if let Ok(v) = &r {
            self.root(v);
        }
        r
    }

    /// Runs the frame just pushed (frame `entry`, the top one) until it
    /// returns.
    fn run_callback_frame(
        &mut self,
        p: &mut Plain,
        entry: usize,
        roots_mark: usize,
    ) -> JsResult<Value> {
        let outcome = match self.callback_entry(p) {
            Some(f) => {
                let Some(backend) = self.jit.clone() else {
                    return Err(self.type_error("internal error: lost JIT backend"));
                };
                let saved = std::mem::replace(&mut self.jit_roots_mark, roots_mark);
                let saved_id = std::mem::replace(&mut self.jit_running, backend.id());
                let r = backend.enter(self, f, 0);
                self.jit_roots_mark = saved;
                self.jit_running = saved_id;
                if r >= 0 && r & RETURN_BIT != 0 && self.frames.len() == entry + 1 {
                    // The callee's `Return` (compiled code leaves its
                    // execution to the caller, which pops the frame).
                    if icstats::on() {
                        icstats::count(C::CallbackJit);
                    }
                    return Ok(self.acc_val());
                }
                // Everything else continues as the interpreter loop does
                // after `jit_frame_entry`.
                match r {
                    EXIT_FRAMES => self.interpret(entry, None, roots_mark),
                    EXIT_THROW => match self.jit_pending.take() {
                        Some(Throw::Value(v)) => self.interpret(entry, Some(v), roots_mark),
                        Some(t) => Err(t),
                        None => Err(self.type_error("internal error: lost JIT exception")),
                    },
                    pc if pc >= 0 => {
                        if let Some(f) = self.frames.last_mut() {
                            f.pc = (pc & !RETURN_BIT) as usize;
                        }
                        if self.frames.len() != entry + 1 {
                            // See `jit_frame_entry`: a pc exit must leave the
                            // frame stack as it was entered.
                            debug_assert!(
                                false,
                                "compiled callback exited with pc {pc} but the frame stack changed"
                            );
                            self.note_bad_jit_exit();
                        }
                        self.interpret(entry, None, roots_mark)
                    }
                    _ => Err(self.type_error("internal error: bad JIT exit")),
                }
            }
            None => self.interpret(entry, None, roots_mark),
        };
        match outcome? {
            Outcome::Return(v) => Ok(v),
            _ => Err(self.type_error("unexpected suspension")),
        }
    }

    /// The running backend's compiled function of `p`'s code when it can
    /// run now (the interpreter loop counts calls and compiles otherwise).
    #[inline]
    fn callback_entry(&mut self, p: &mut Plain) -> Option<u32> {
        let backend = self.jit.as_ref()?;
        let state = p.code.jit.state.get();
        if state == 0 || (state >> 32) as u32 != backend.id() {
            return None;
        }
        if state != p.ready {
            if !Self::jit_ready(backend, &p.code, state as u32) {
                return None;
            }
            p.ready = state;
        }
        Some(state as u32)
    }
}
