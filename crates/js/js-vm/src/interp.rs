//! The bytecode interpreter loop.
//!
//! # Frame layout
//!
//! Active activations live on [`Vm`]'s frame stack (`ActiveFrame`); their
//! arguments and registers live in one contiguous value stack
//! (`Vm::stack`), and the accumulator is a single VM field (`Vm::acc`):
//!
//! ```text
//! stack: … caller registers | arg0 … arg(argc-1) | r0 … r(num_regs-1) |
//!                           ^ frame.base         ^ frame.regs
//! ```
//!
//! An inline JS→JS call copies the argument registers to the top of the
//! stack and appends the callee's registers, so a call allocates nothing
//! but the `ActiveFrame` record (the frame vector is reused). The layout is
//! meant to be shared with the planned baseline JIT: a register is the
//! value at `stack[frame.regs + r]`, an argument is `stack[frame.base + i]`
//! (`undefined` when `i >= argc`).
//!
//! Suspended activations (generators, async functions, the frames handed
//! to `Vm::run`) use the detached [`Frame`] form, which owns its
//! registers; `run` moves them onto the stack and back.
//!
//! JS→JS calls of ordinary functions push a frame and continue in the same
//! loop (no native recursion). Calls that need a separate activation —
//! built-ins, generators, async functions, getters invoked from Rust —
//! re-enter `Vm::run`, guarded by [`Vm::check_stack`]. Exceptions unwind
//! through the code blocks' handler tables. Every `QUANTUM` instructions
//! the loop reaches a GC safepoint and charges the step budget.

use crate::value::Raw;
use std::rc::Rc;

use oxide_js_bytecode::code::{
    BinOp, CodeBlock, CodeKind, Constant, ErrorKind, InlineCache, Insn, JitInfo, UnOp,
};

use crate::bigint::BigInt;
use crate::conv::Numeric;
use crate::heap::Cell;
use crate::ic::{self, LoadHit, StoreHit};
use crate::icstats::{self, C, load_counter, store_counter};
use crate::object::{ObjectKind, RealmId};
use crate::value::{EnvRef, JsStr, ObjRef, PropertyKey, RawValue, Value};
use crate::vm::{ErrorType, Halt, JsResult, Throw, Vm};

/// Arguments of a `Call` of a native function that are passed in a buffer
/// on the native stack instead of an argument vector.
const NATIVE_INLINE_ARGS: usize = 4;

/// A detached activation record: a frame that is not on the frame stack
/// (a suspended generator or async function, or a frame about to be run by
/// `Vm::run`). It owns its registers and arguments.
#[derive(Debug, Clone)]
pub struct Frame {
    /// Code being executed.
    pub code: Rc<CodeBlock>,
    /// Next instruction.
    pub pc: usize,
    /// Accumulator.
    pub acc: Value,
    /// Registers.
    pub regs: Vec<Value>,
    /// Current environment.
    pub env: EnvRef,
    /// Environments pushed by this frame.
    pub env_depth: u32,
    /// Arguments.
    pub args: Vec<Value>,
    /// `this` argument (coerced).
    pub this: Value,
    /// `new.target`.
    pub new_target: Value,
    /// Active function.
    pub func: Option<ObjRef>,
    /// Realm.
    pub realm: RealmId,
    /// Called via `[[Construct]]`.
    pub construct: bool,
    /// The last resumption was a `return`.
    pub resume_return: bool,
    /// Script or module index (for dynamic import / import.meta).
    pub script_or_module: Option<u32>,
}

/// An activation on the frame stack. Its arguments are
/// `Vm::stack[base .. base + argc]` and its registers start at
/// `Vm::stack[regs]` (see the module docs).
#[derive(Debug)]
pub(crate) struct ActiveFrame {
    /// Code being executed.
    pub code: Rc<CodeBlock>,
    /// Next instruction (only up to date while the frame is not the one
    /// executing, or at a call / safepoint / exception).
    pub pc: usize,
    /// Stack index of the first argument.
    pub base: usize,
    /// Number of arguments passed.
    pub argc: u32,
    /// Stack index of register 0 (`base + argc`).
    pub regs: usize,
    /// Current environment.
    pub env: EnvRef,
    /// Environments pushed by this frame.
    pub env_depth: u32,
    /// `this` argument (coerced).
    pub this: RawValue,
    /// `new.target`.
    pub new_target: RawValue,
    /// Active function.
    pub func: Option<ObjRef>,
    /// Realm.
    pub realm: RealmId,
    /// Called via `[[Construct]]`.
    pub construct: bool,
    /// The last resumption was a `return`.
    pub resume_return: bool,
    /// Script or module index (for dynamic import / import.meta).
    pub script_or_module: Option<u32>,
    /// While optimized code of this frame calls out of inlined code: the
    /// virtual frames of the inlined callees between this frame and the
    /// callee's (`crate::jit::VirtualFrame`, design-jsir.md §14.25): the
    /// backend's descriptor id in the low 32 bits, the stack index of the
    /// descriptor's slots relative to `regs` in the high 32 bits. 0: none.
    /// Stack traces, `f.caller` and `f.arguments` read them; compiled code
    /// sets and clears the word around the call.
    pub virt: u64,
    /// What a return gives the caller instead of the returned value: a
    /// setter's frame that optimized code ran inline and materialized
    /// (design-jsir.md §14.26) gives the stored value, as `SetNamed` leaves
    /// it. `RawValue::Empty`: the returned value.
    pub result: RawValue,
}

/// How a [`Vm::run`] activation ended.
#[derive(Debug)]
pub(crate) enum Outcome {
    Return(Value),
    Yield(Value, bool, Box<Frame>),
    Await(Value, Box<Frame>),
    GeneratorStart(Box<Frame>),
}

enum Flow {
    Next,
    /// A frame was pushed: continue with it.
    Call,
    Yield(Value, bool),
    Await(Value),
    GeneratorStart,
}

/// Where the arguments of a new activation come from.
pub(crate) enum ArgSrc<'a> {
    /// A slice outside the value stack.
    Slice(&'a [Value]),
    /// `count` values of the value stack starting at `start`.
    Stack(usize, usize),
}

/// Instructions between safepoints (GC, interrupts, step budget).
pub(crate) const QUANTUM: u32 = 1024;

mod callback;
mod jit_exec;
pub use callback::Callback;
pub(crate) use callback::enabled as callback_enabled;
pub(crate) use jit_exec::DIRECT_CALL_STACK;

/// Whether bytecode of this kind runs inline (pushed frame) when called.
pub(crate) fn runs_inline(code: &CodeBlock) -> bool {
    !code.is_async && !code.is_generator
}

impl Vm {
    pub(crate) fn const_str(&self, fi: usize, i: u32) -> JsStr {
        match &self.frames[fi].code.consts[i as usize] {
            Constant::String(s) => s.clone(),
            _ => JsStr::empty(),
        }
    }

    fn key_const(&self, fi: usize, i: u32) -> PropertyKey {
        PropertyKey::from_str_value(self.const_str(fi, i))
    }

    #[inline]
    fn reg(&self, rb: usize, r: u32) -> Value {
        self.shapes.prims.val(&self.stack[rb + r as usize])
    }

    #[inline]
    fn set_reg(&mut self, rb: usize, r: u32, v: &Value) {
        self.stack[rb + r as usize] = self.shapes.prims.raw(v);
    }

    /// The arguments of frame `fi` (raw).
    pub(crate) fn frame_args(&self, fi: usize) -> &[RawValue] {
        let f = &self.frames[fi];
        &self.stack[f.base..f.base + f.argc as usize]
    }

    /// `Object.prototype.hasOwnProperty` called with `this` and key `key`
    /// (design-js-perf-plan.md V3), when the answer needs no conversion
    /// and no exotic behaviour: an ordinary object or Array receiver and a
    /// string or integer-index key. `None`: run the built-in.
    pub(crate) fn has_own_fast(&mut self, this: RawValue, key: RawValue) -> Option<bool> {
        let o = this.as_object()?;
        let key = match self.shapes.prims.val(&key) {
            Value::String(s) => match s.as_array_index() {
                Some(i) => PropertyKey::Index(i),
                None => PropertyKey::String(s),
            },
            Value::Number(n) if (0.0..4294967295.0).contains(&n) && n.fract() == 0.0 => {
                PropertyKey::Index(n as u32)
            }
            _ => return None,
        };
        if self.proto_pending_key(o, &key) {
            return None;
        }
        let b = match &key {
            PropertyKey::String(s) if icstats::knobs().has_own_absent => self.has_own_str(o, s)?,
            _ => self.ordinary_has_own(o, &key)?,
        };
        if icstats::on() {
            icstats::count(C::CallHasOwnFast);
        }
        Some(b)
    }

    /// [`Vm::ordinary_has_own`] for string key `s` (not an array index),
    /// recording misses on shaped ordinary receivers as absent entries of
    /// the keyed megamorphic table (`ic::kind::ABSENT`), which answer the
    /// next test of the same key string on the same shape in the probe
    /// (React's `RESERVED_PROPS.hasOwnProperty(propName)` is mostly
    /// misses). `OXJS_HAS_OWN_ABSENT=0`: no such entries.
    fn has_own_str(&mut self, o: ObjRef, s: &JsStr) -> Option<bool> {
        let (ordinary, guard) = {
            let (ob, guard) = self.recv_view(o);
            (matches!(ob.kind, ObjectKind::Ordinary), guard)
        };
        let key = PropertyKey::String(s.clone());
        if !ordinary {
            return self.ordinary_has_own(o, &key);
        }
        if let Some(b) = self.keyed_has_own_guard(guard, s) {
            if icstats::on() {
                icstats::count(if b {
                    C::HasOwnTableTrue
                } else {
                    C::HasOwnTableFalse
                });
            }
            if icstats::verify() {
                assert_eq!(
                    self.obj(o).props.attrs(&self.shapes, &key).is_some(),
                    b,
                    "OXJS_IC_VERIFY: keyed table answer of hasOwnProperty({}) is wrong",
                    s.to_rust_string()
                );
            }
            return Some(b);
        }
        let b = self.obj(o).props.attrs(&self.shapes, &key).is_some();
        if !b && guard != crate::shape::DICT_GUARD {
            if icstats::on() {
                icstats::count(C::HasOwnAbsentAdd);
            }
            self.keyed_note_absent(guard, s);
        }
        Some(b)
    }

    /// A fresh arguments object of frame `fi` for a function that elides
    /// it (`GetArgKeyed`, `CallApplyArgs`): mapped (with no parameter
    /// mapped: the scope analysis elides a mapped object only where the
    /// mapping cannot be seen) or unmapped. It is left in the accumulator,
    /// which roots it.
    pub(crate) fn elided_arguments_object(&mut self, fi: usize, mapped: bool) -> ObjRef {
        let map = mapped.then(|| Rc::<[u32]>::from(Vec::new()));
        let o = self.create_arguments_object(fi, map);
        self.acc = RawValue::Object(o);
        o
    }

    /// The arguments of frame `fi` from the `from`th on, appended to `out`.
    pub(crate) fn frame_args_into(&self, fi: usize, from: usize, out: &mut Vec<Value>) {
        let args = self.frame_args(fi);
        out.extend(args.iter().skip(from).map(|r| self.shapes.prims.val(r)));
    }

    /// A vector for temporary argument lists (reused to avoid allocating
    /// on every native call).
    fn take_arg_vec(&mut self) -> Vec<Value> {
        self.arg_pool.pop().unwrap_or_default()
    }

    fn give_arg_vec(&mut self, mut v: Vec<Value>) {
        v.clear();
        if self.arg_pool.len() < 16 && v.capacity() <= 64 {
            self.arg_pool.push(v);
        }
    }

    /// Copies `count` registers starting at `start` into a pooled vector.
    fn regs_to_vec(&mut self, start: usize, count: usize) -> Vec<Value> {
        let mut v = self.take_arg_vec();
        v.reserve(count);
        for r in &self.stack[start..start + count] {
            // Field by field (compiled code writes the tag word and the
            // payload separately: a 16-byte load would not be forwarded).
            v.push(self.shapes.prims.val(r));
        }
        v
    }

    /// Pushes a detached frame on the frame stack.
    fn push_detached(&mut self, frame: Frame) -> JsResult<()> {
        if self.frames.len() >= self.max_frames {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        let Frame {
            code,
            pc,
            acc,
            regs,
            env,
            env_depth,
            args,
            this,
            new_target,
            func,
            realm,
            construct,
            resume_return,
            script_or_module,
        } = frame;
        let base = self.stack.len();
        let argc = args.len();
        for v in &args {
            let r = self.shapes.prims.raw(v);
            self.stack.push(r);
        }
        let rb = self.stack.len();
        for v in &regs {
            let r = self.shapes.prims.raw(v);
            self.stack.push(r);
        }
        let n = rb + code.num_regs as usize;
        if self.stack.len() < n {
            self.stack.resize(n, RawValue::Undefined);
        }
        self.set_acc(&acc);
        let this = self.shapes.prims.raw(&this);
        let new_target = self.shapes.prims.raw(&new_target);
        self.realm = realm;
        self.frames.push(ActiveFrame {
            code,
            pc,
            base,
            argc: argc as u32,
            regs: rb,
            env,
            env_depth,
            this,
            new_target,
            func,
            realm,
            construct,
            resume_return,
            script_or_module,
            virt: 0,
            result: RawValue::Empty,
        });
        Ok(())
    }

    /// Pops the top frame into its detached form (for a suspension).
    fn detach_top(&mut self) -> Frame {
        let f = self.frames.pop().expect("a frame to detach");
        let regs = self.stack[f.regs..]
            .iter()
            .map(|r| self.shapes.prims.val(r))
            .collect();
        let args = self.stack[f.base..f.regs]
            .iter()
            .map(|r| self.shapes.prims.val(r))
            .collect();
        self.stack.truncate(f.base);
        Frame {
            code: f.code,
            pc: f.pc,
            acc: self.acc_val(),
            regs,
            env: f.env,
            env_depth: f.env_depth,
            args,
            this: self.shapes.prims.val(&f.this),
            new_target: self.shapes.prims.val(&f.new_target),
            func: f.func,
            realm: f.realm,
            construct: f.construct,
            resume_return: f.resume_return,
            script_or_module: f.script_or_module,
        }
    }

    /// OrdinaryCallBindThis for a function of `code` in `realm`.
    fn bind_this(
        &mut self,
        code: &CodeBlock,
        realm: RealmId,
        this: Value,
        construct: bool,
    ) -> JsResult<Value> {
        if code.kind == CodeKind::Arrow || code.strict || construct {
            return Ok(this);
        }
        Ok(match this {
            Value::Undefined | Value::Null | Value::Empty => {
                Value::Object(self.realms[realm as usize].global_this)
            }
            Value::Object(o) => Value::Object(o),
            v => {
                let saved = self.realm;
                self.realm = realm;
                let o = self.to_object(&v);
                self.realm = saved;
                Value::Object(o?)
            }
        })
    }

    /// Pushes an activation of bytecode function `func` (PrepareForOrdinaryCall
    /// + OrdinaryCallBindThis) directly on the stacks.
    pub(crate) fn push_function_frame(
        &mut self,
        func: ObjRef,
        this: Value,
        args: ArgSrc<'_>,
        new_target: Value,
        construct: bool,
    ) -> JsResult<()> {
        if self.frames.len() >= self.max_frames {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        let ObjectKind::Function(fd) = &self.obj_for_kind(func).kind else {
            return Err(self.type_error("not a bytecode function"));
        };
        let mut code = fd.code.clone();
        let env = fd.env;
        let realm = fd.realm;
        let sm = fd.script_or_module;
        if code.lazy.is_some() {
            code = self.compile_lazy(func, &code)?;
        }
        let this = self.bind_this(&code, realm, this, construct)?;
        let base = self.stack.len();
        match args {
            ArgSrc::Slice(s) => {
                self.stack.reserve(s.len() + code.num_regs as usize);
                for v in s {
                    let r = match RawValue::plain(v) {
                        Some(r) => r,
                        None => self.shapes.prims.raw(v),
                    };
                    self.stack.push(r);
                }
            }
            ArgSrc::Stack(start, count) => self.stack.extend_from_within(start..start + count),
        }
        let rb = self.stack.len();
        self.stack
            .resize_with(rb + code.num_regs as usize, || RawValue::Undefined);
        let this = self.shapes.prims.raw(&this);
        let new_target = self.shapes.prims.raw(&new_target);
        self.realm = realm;
        self.frames.push(ActiveFrame {
            code,
            pc: 0,
            base,
            argc: (rb - base) as u32,
            regs: rb,
            env,
            env_depth: 0,
            this,
            new_target,
            func: Some(func),
            realm,
            construct,
            resume_return: false,
            script_or_module: sm,
            virt: 0,
            result: RawValue::Empty,
        });
        Ok(())
    }

    /// Runs `frame` until it returns, yields or awaits. With `inject`, the
    /// frame is resumed by throwing the value at its current position.
    pub(crate) fn run(&mut self, frame: Frame, inject: Option<Value>) -> JsResult<Outcome> {
        self.run_with(inject, |vm| vm.push_detached(frame))
    }

    /// Calls bytecode function `func` (which must run inline) in a new
    /// activation of the interpreter loop.
    pub(crate) fn run_function(
        &mut self,
        func: ObjRef,
        this: Value,
        args: &[Value],
        new_target: Value,
        construct: bool,
    ) -> JsResult<Value> {
        use crate::vm::interp_profile as prof;
        let origin = prof::on().then(|| prof::set_origin(prof::ORIGIN_NATIVE));
        let r = self.run_with(None, |vm| {
            vm.push_function_frame(func, this, ArgSrc::Slice(args), new_target, construct)
        });
        if let Some(o) = origin {
            prof::set_origin(o);
        }
        match r? {
            Outcome::Return(v) => Ok(v),
            _ => Err(self.type_error("unexpected suspension")),
        }
    }

    fn run_with(
        &mut self,
        inject: Option<Value>,
        push: impl FnOnce(&mut Vm) -> JsResult<()>,
    ) -> JsResult<Outcome> {
        self.check_stack()?;
        let entry = self.frames.len();
        let stack_mark = self.stack.len();
        let saved_realm = self.realm;
        // The caller's accumulator stays rooted while this activation runs.
        let saved_acc = self.acc_val();
        self.root(&saved_acc);
        let roots_mark = self.roots_mark();
        let result = match push(self) {
            Ok(()) => self.interpret(entry, inject, roots_mark),
            Err(e) => Err(e),
        };
        self.frames.truncate(entry);
        self.stack.truncate(stack_mark);
        self.set_acc(&saved_acc);
        self.realm = saved_realm;
        self.roots_truncate(roots_mark);
        if let Ok(Outcome::Return(v) | Outcome::Yield(v, _, _) | Outcome::Await(v, _)) = &result {
            self.root(v);
        }
        result
    }

    /// Safepoint: GC, interrupts and the step budget. `used` is the number
    /// of instructions since the last one; returns the next quantum.
    #[cold]
    #[inline(never)]
    pub(crate) fn safepoint(&mut self, roots_mark: usize, used: u32) -> JsResult<u32> {
        self.roots_truncate(roots_mark);
        self.maybe_gc();
        self.check_halt()?;
        if let Some(limit) = self.heap_limit
            && self.heap_live() > limit
        {
            self.collect_garbage();
            if self.heap_live() > limit {
                return Err(Throw::Halt(Halt::HeapLimit));
            }
        }
        if self.heap.stress() {
            self.steps_left = self.steps_left.saturating_sub(u64::from(used));
            if self.steps_left == 0 {
                return Err(self.halt(Halt::StepLimit));
            }
            return Ok(1);
        }
        if self.steps_left != u64::MAX {
            self.steps_left = self.steps_left.saturating_sub(u64::from(used));
            if self.steps_left == 0 {
                return Err(self.halt(Halt::StepLimit));
            }
            return Ok(self.steps_left.min(u64::from(QUANTUM)) as u32);
        }
        Ok(QUANTUM)
    }

    /// Unwinds to the innermost handler at or above `entry`. On success the
    /// handler's frame is on top with its pc at the handler.
    fn unwind(&mut self, entry: usize, t: Throw) -> Result<(), Throw> {
        let Throw::Value(exc) = t else {
            return Err(t);
        };
        while self.frames.len() > entry {
            let fi = self.frames.len() - 1;
            let f = &self.frames[fi];
            let pc = f.pc.saturating_sub(1) as u32;
            let handler = f
                .code
                .handlers
                .iter()
                .find(|h| h.start <= pc && pc < h.end)
                .copied();
            if let Some(h) = handler {
                while self.frames[fi].env_depth > h.env_depth {
                    let env = self.frames[fi].env;
                    let parent = self.env(env).parent.unwrap_or(env);
                    self.frames[fi].env = parent;
                    self.frames[fi].env_depth -= 1;
                }
                self.frames[fi].pc = h.target as usize;
                self.set_acc(&exc);
                self.realm = self.frames[fi].realm;
                return Ok(());
            }
            let f = self.frames.pop().expect("frame");
            self.stack.truncate(f.base);
        }
        Err(Throw::Value(exc))
    }

    /// Pops the top frame returning `v`. Returns the outcome when it was
    /// the entry frame.
    #[inline]
    fn pop_return(&mut self, entry: usize, v: Value) -> Option<Outcome> {
        let f = self.frames.pop().expect("frame");
        self.stack.truncate(f.base);
        if f.construct
            && let Some(t) = f.this.as_object()
        {
            self.observe_receiver(&f.code, t);
        }
        let v = if f.construct && !v.is_object() {
            self.shapes.prims.val(&f.this)
        } else if !matches!(f.result, RawValue::Empty) {
            self.shapes.prims.val(&f.result)
        } else {
            v
        };
        if self.frames.len() == entry {
            return Some(Outcome::Return(v));
        }
        self.realm = self.frames[self.frames.len() - 1].realm;
        self.set_acc(&v);
        None
    }

    /// The interpreter loop: runs from frame `entry` (already pushed) until
    /// it returns or suspends.
    fn interpret(
        &mut self,
        entry: usize,
        inject: Option<Value>,
        roots_mark: usize,
    ) -> JsResult<Outcome> {
        let mut pending = inject.map(Throw::Value);
        let mut quantum: u32 = 1;
        let mut tick: u32 = 1;
        'frames: loop {
            if let Some(t) = pending.take()
                && let Err(t) = self.unwind(entry, t)
            {
                // Leaving with the exception: charge the instructions run
                // since the last safepoint (`tick` is per activation).
                self.charge_tail(quantum - tick);
                return Err(t);
            }
            let fi = self.frames.len() - 1;
            let code = self.frames[fi].code.clone();
            let insns: &[Insn] = &code.insns;
            let rb = self.frames[fi].regs;
            let mut pc = self.frames[fi].pc;
            if self.jit.is_some()
                && let Some(r) = self.jit_frame_entry(&code, pc, roots_mark)
            {
                match r {
                    crate::jit::Resume::At(p) => pc = p,
                    crate::jit::Resume::Frames => continue 'frames,
                    crate::jit::Resume::Throw(t) => {
                        pending = Some(t);
                        continue 'frames;
                    }
                }
            }
            let err: Throw = loop {
                tick -= 1;
                if tick == 0 {
                    self.frames[fi].pc = pc;
                    if crate::vm::interp_profile::on() {
                        let class = self.jit_class(&code);
                        crate::vm::interp_profile::add(&code, quantum, class);
                    }
                    match self.safepoint(roots_mark, quantum) {
                        Ok(q) => {
                            quantum = q;
                            tick = q;
                        }
                        Err(e) => break e,
                    }
                }
                let Some(&insn) = insns.get(pc) else {
                    self.frames[fi].pc = pc;
                    if let Some(o) = self.pop_return(entry, Value::Undefined) {
                        self.interp_tail(&code, quantum - tick);
                        return Ok(o);
                    }
                    continue 'frames;
                };
                pc += 1;
                match insn {
                    Insn::LdaUndefined => self.acc = RawValue::Undefined,
                    Insn::LdaNull => self.acc = RawValue::Null,
                    Insn::LdaTrue => self.acc = RawValue::Bool(true),
                    Insn::LdaFalse => self.acc = RawValue::Bool(false),
                    Insn::LdaHole => self.acc = RawValue::Empty,
                    Insn::LdaInt(i) => self.acc = RawValue::int(i),
                    Insn::LdaConst(i) => match &code.consts[i as usize] {
                        Constant::Number(n) => self.acc = RawValue::Number(*n),
                        Constant::String(s) => {
                            self.acc = RawValue::String(self.shapes.prims.string(s))
                        }
                        _ => {
                            let v = self.load_const(fi, i);
                            self.set_acc(&v);
                        }
                    },
                    Insn::Ldar(r) => self.acc = self.stack[rb + r as usize],
                    Insn::Star(r) => self.stack[rb + r as usize] = self.acc,
                    Insn::Mov { src, dst } => {
                        let v = self.stack[rb + src as usize];
                        self.stack[rb + dst as usize] = v;
                    }
                    Insn::LdaArg(i) => {
                        let f = &self.frames[fi];
                        self.acc = if i < f.argc {
                            self.stack[f.base + i as usize]
                        } else {
                            RawValue::Undefined
                        };
                    }
                    Insn::LdaThisArg => self.acc = self.frames[fi].this,
                    Insn::LdaEnv { depth, slot } => {
                        let e = self.env_at(fi, depth);
                        self.acc = self.env_slot_raw(e, slot);
                    }
                    Insn::StaEnv { depth, slot } => {
                        let e = self.env_at(fi, depth);
                        let r = self.acc;
                        self.env_slot_set_raw(e, slot, r);
                    }
                    Insn::Jump(t) => {
                        let t = t as usize;
                        // A loop back-edge: count it and continue in
                        // compiled code once the loop is hot.
                        if t < pc && self.jit.is_some() && self.jit_backedge(&code, t) {
                            continue 'frames;
                        }
                        pc = t;
                    }
                    Insn::JumpIfTrue(t) => {
                        let b = match self.acc.as_bool() {
                            Some(b) => b,
                            None => self.truthy_raw(&self.acc),
                        };
                        if b {
                            let t = t as usize;
                            if t < pc && self.jit.is_some() && self.jit_backedge(&code, t) {
                                continue 'frames;
                            }
                            pc = t;
                        }
                    }
                    Insn::JumpIfFalse(t) => {
                        let b = match self.acc.as_bool() {
                            Some(b) => b,
                            None => self.truthy_raw(&self.acc),
                        };
                        if !b {
                            pc = t as usize;
                        }
                    }
                    Insn::JumpIfNullish(t) => {
                        if self.acc.is_nullish() {
                            pc = t as usize;
                        }
                    }
                    Insn::JumpIfNotNullish(t) => {
                        if !self.acc.is_nullish() {
                            pc = t as usize;
                        }
                    }
                    Insn::JumpIfUndefined(t) => {
                        if self.acc.is_undefined() {
                            pc = t as usize;
                        }
                    }
                    Insn::JumpIfNotUndefined(t) => {
                        if !self.acc.is_undefined() {
                            pc = t as usize;
                        }
                    }
                    Insn::JumpIfIntEq { reg, value, target } => {
                        if self.stack[rb + reg as usize].as_number() == Some(f64::from(value)) {
                            pc = target as usize;
                        }
                    }
                    Insn::Binary { op, lhs } => {
                        if let Some(v) = raw_binary(op, self.stack[rb + lhs as usize], self.acc) {
                            // Fuse a comparison with the conditional jump
                            // that usually follows it.
                            if let Some(b) = v.as_bool() {
                                match insns.get(pc) {
                                    Some(Insn::JumpIfFalse(t)) => {
                                        pc = if b { pc + 1 } else { *t as usize };
                                    }
                                    Some(Insn::JumpIfTrue(t)) => {
                                        pc = if b { *t as usize } else { pc + 1 };
                                    }
                                    _ => {}
                                }
                            }
                            self.acc = v;
                            continue;
                        }
                        if let Some(v) =
                            self.string_binary(op, self.stack[rb + lhs as usize], self.acc)
                        {
                            code.jit
                                .note(pc - 1, JitInfo::SEEN | JitInfo::SEEN_NON_NUMBER);
                            self.acc = v;
                            continue;
                        }
                        self.frames[fi].pc = pc;
                        let l = self.shapes.prims.val(&self.stack[rb + lhs as usize]);
                        let r = self.acc_val();
                        note_non_number(&code, pc - 1, &l, &r);
                        match self.binary_op(op, &l, &r) {
                            Ok(v) => self.set_acc(&v),
                            Err(e) => {
                                self.set_acc(&r);
                                break e;
                            }
                        }
                    }
                    Insn::BinaryReg { op, lhs, rhs } => {
                        if let Some(v) = raw_binary(
                            op,
                            self.stack[rb + lhs as usize],
                            self.stack[rb + rhs as usize],
                        ) {
                            if let Some(b) = v.as_bool() {
                                match insns.get(pc) {
                                    Some(Insn::JumpIfFalse(t)) => {
                                        pc = if b { pc + 1 } else { *t as usize };
                                    }
                                    Some(Insn::JumpIfTrue(t)) => {
                                        pc = if b { *t as usize } else { pc + 1 };
                                    }
                                    _ => {}
                                }
                            }
                            self.acc = v;
                            continue;
                        }
                        if let Some(v) = self.string_binary(
                            op,
                            self.stack[rb + lhs as usize],
                            self.stack[rb + rhs as usize],
                        ) {
                            code.jit
                                .note(pc - 1, JitInfo::SEEN | JitInfo::SEEN_NON_NUMBER);
                            self.acc = v;
                            continue;
                        }
                        self.frames[fi].pc = pc;
                        let l = self.shapes.prims.val(&self.stack[rb + lhs as usize]);
                        let r = self.shapes.prims.val(&self.stack[rb + rhs as usize]);
                        note_non_number(&code, pc - 1, &l, &r);
                        match self.binary_op(op, &l, &r) {
                            Ok(v) => self.set_acc(&v),
                            Err(e) => break e,
                        }
                    }
                    Insn::BinaryInt { op, lhs, imm } => {
                        let y = f64::from(imm);
                        if let Some(v) =
                            raw_binary(op, self.stack[rb + lhs as usize], RawValue::Int32(imm))
                        {
                            if let Some(b) = v.as_bool() {
                                match insns.get(pc) {
                                    Some(Insn::JumpIfFalse(t)) => {
                                        pc = if b { pc + 1 } else { *t as usize };
                                    }
                                    Some(Insn::JumpIfTrue(t)) => {
                                        pc = if b { *t as usize } else { pc + 1 };
                                    }
                                    _ => {}
                                }
                            }
                            self.acc = v;
                            continue;
                        }
                        self.frames[fi].pc = pc;
                        let l = self.shapes.prims.val(&self.stack[rb + lhs as usize]);
                        note_non_number(&code, pc - 1, &l, &Value::Number(y));
                        match self.binary_op(op, &l, &Value::Number(y)) {
                            Ok(v) => self.set_acc(&v),
                            Err(e) => break e,
                        }
                    }
                    Insn::Unary(op) => {
                        if let Some(a) = self.acc.as_int32()
                            && let Some(r) = int_unary(op, a)
                        {
                            self.acc = r;
                            continue;
                        }
                        if let Some(n) = self.acc.as_number() {
                            let r = match op {
                                UnOp::Inc => Some(n + 1.0),
                                UnOp::Dec => Some(n - 1.0),
                                UnOp::Neg => Some(-n),
                                UnOp::Plus | UnOp::ToNumeric => Some(n),
                                UnOp::BitNot => {
                                    self.acc = RawValue::int(!crate::conv::f64_to_int32(n));
                                    continue;
                                }
                                // See `unary_op`.
                                UnOp::ToPropertyKey => Some(n),
                                _ => None,
                            };
                            if let Some(r) = r {
                                self.acc = RawValue::Number(r);
                                continue;
                            }
                        }
                        if op == UnOp::Not
                            && let Some(b) = self.acc.as_bool()
                        {
                            self.acc = RawValue::Bool(!b);
                            continue;
                        }
                        if op == UnOp::TypeOf {
                            // One of eight pinned strings: nothing to
                            // decode, allocate or enter.
                            if !self.acc.is_number() {
                                code.jit
                                    .note(pc - 1, JitInfo::SEEN | JitInfo::SEEN_NON_NUMBER);
                            }
                            self.acc = self.type_of_raw(self.acc);
                            continue;
                        }
                        self.frames[fi].pc = pc;
                        let v = self.acc_val();
                        note_non_number(&code, pc - 1, &v, &Value::Number(0.0));
                        match self.unary_op(op, &v) {
                            Ok(r) => self.set_acc(&r),
                            Err(e) => {
                                self.set_acc(&v);
                                break e;
                            }
                        }
                    }
                    Insn::GetNamed { obj, name, ic } => {
                        let site = &code.ics[ic as usize];
                        if let Some(o) = self.stack[rb + obj as usize].as_object() {
                            let h = site.0[0].get();
                            let hit = if o.is_compact() {
                                // A compact object (`crate::compact`):
                                // ordinary, its shape in its header.
                                match self.c_unforwarded(o) {
                                    Some((w, hd))
                                        if oxide_js_gc::header::shape(hd) == ic::head_shape(h)
                                            && ic::head_kind(h) == ic::kind::OWN_DATA =>
                                    {
                                        code.jit.note(pc - 1, JitInfo::SEEN_COMPACT);
                                        self.c_slot(w, hd, ic::head_slot(h))
                                    }
                                    _ => None,
                                }
                            } else {
                                let Cell::Object(ob) = self.heap.get(o.0) else {
                                    unreachable!("object handle refers to an environment")
                                };
                                if ob.props.shape() == Some(ic::head_shape(h))
                                    && ic::head_kind(h) == ic::kind::OWN_DATA
                                    && ic::receiver_ok(h, ob)
                                {
                                    ob.props.slot_raw(ic::head_slot(h))
                                } else {
                                    None
                                }
                            };
                            if let Some(v) = hit {
                                if icstats::on() {
                                    icstats::count(C::LoadOwn);
                                }
                                // Fuse the `Star` that usually follows.
                                if let Some(Insn::Star(r)) = insns.get(pc) {
                                    self.stack[rb + *r as usize] = v;
                                    pc += 1;
                                }
                                self.acc = v;
                                continue;
                            }
                        }
                        self.frames[fi].pc = pc;
                        match self.get_named_miss(fi, rb + obj as usize, name, site) {
                            Ok(true) => continue 'frames,
                            Ok(false) => {}
                            Err(e) => break e,
                        }
                    }
                    Insn::SetNamed { obj, name, ic } => {
                        let site = &code.ics[ic as usize];
                        if let Some(o) = &self.stack[rb + obj as usize].as_object() {
                            let o = *o;
                            let h = site.0[0].get();
                            if o.is_compact() {
                                code.jit.note(pc - 1, JitInfo::SEEN_COMPACT);
                            }
                            let (ob, guard) = self.recv_view(o);
                            if guard == ic::head_shape(h)
                                && ic::head_kind(h) == ic::kind::OWN_DATA
                                && ic::store_ok(h, &ob)
                            {
                                drop(ob);
                                let r = self.acc;
                                if self.obj_set_slot_raw(o, ic::head_slot(h), r) {
                                    if icstats::on() {
                                        icstats::count(C::StoreOwn);
                                    }
                                    continue;
                                }
                            }
                        }
                        self.frames[fi].pc = pc;
                        if let Err(e) = self.set_named_miss(fi, rb + obj as usize, name, site) {
                            break e;
                        }
                    }
                    Insn::LdaGlobal { name, ic } => {
                        let site = &code.ics[ic as usize];
                        let realm = self.frames[fi].realm;
                        if let Some(v) = self.ic_global_load(site, realm) {
                            self.set_acc(&v);
                            continue;
                        }
                        self.frames[fi].pc = pc;
                        let n = self.const_str(fi, name);
                        match self.global_get(fi, &n, false) {
                            Ok(v) => {
                                self.set_acc(&v);
                                self.ic_fill_global(site, realm, &n, false);
                            }
                            Err(e) => break e,
                        }
                    }
                    Insn::StaGlobal { name, ic } => {
                        let site = &code.ics[ic as usize];
                        let realm = self.frames[fi].realm;
                        let v = self.acc_val();
                        if self.ic_global_store(site, realm, &v) {
                            continue;
                        }
                        self.frames[fi].pc = pc;
                        let n = self.const_str(fi, name);
                        let strict = code.strict;
                        match self.global_set(fi, &n, v, strict) {
                            Ok(()) => self.ic_fill_global(site, realm, &n, true),
                            Err(e) => break e,
                        }
                    }
                    Insn::GetKeyed { obj, ic } => {
                        code.jit.note(
                            pc - 1,
                            if self.acc.is_number() {
                                JitInfo::SEEN | JitInfo::SEEN_ELEMENT
                            } else {
                                JitInfo::SEEN
                            },
                        );
                        if let (Some(o), Some(n)) = (
                            self.stack[rb + obj as usize].as_object(),
                            self.acc.as_number(),
                        ) {
                            let i = n as usize;
                            // (Compact objects have no elements.)
                            if i as f64 == n && !o.is_compact() {
                                let Cell::Object(ob) = self.heap.get(o.0) else {
                                    unreachable!("object handle refers to an environment")
                                };
                                if matches!(
                                    ob.kind,
                                    ObjectKind::Array { .. } | ObjectKind::Ordinary
                                ) {
                                    if let Some(d) = ob.props.dense()
                                        && let Some(&v) = d.get(i)
                                        && !matches!(v, RawValue::Empty)
                                    {
                                        self.acc = v;
                                        continue;
                                    }
                                } else if let Some(v) = self.typed_get_fast(ob, i) {
                                    // Elements that are not always int32s.
                                    let wide = !matches!(
                                        &ob.kind,
                                        ObjectKind::TypedArray(t) if matches!(
                                            t.kind,
                                            crate::object::TypedKind::Int8
                                                | crate::object::TypedKind::Uint8
                                                | crate::object::TypedKind::Uint8Clamped
                                                | crate::object::TypedKind::Int16
                                                | crate::object::TypedKind::Uint16
                                                | crate::object::TypedKind::Int32
                                        )
                                    );
                                    self.set_acc(&v);
                                    let bits = if wide {
                                        JitInfo::SEEN_TYPED_ARRAY | JitInfo::SEEN_WIDE_ELEMENT
                                    } else {
                                        JitInfo::SEEN_TYPED_ARRAY
                                    };
                                    code.jit.note(pc - 1, bits);
                                    continue;
                                }
                            }
                        }
                        code.jit.note(pc - 1, JitInfo::SEEN_DENSE_MISS);
                        self.frames[fi].pc = pc;
                        let o = self.shapes.prims.val(&self.stack[rb + obj as usize]);
                        let k = self.acc_val();
                        match self.get_keyed(&o, &k, &code.keyed[ic as usize]) {
                            Ok(v) => self.set_acc(&v),
                            Err(e) => break e,
                        }
                    }
                    Insn::SetKeyed { obj, key } => {
                        code.jit.note(
                            pc - 1,
                            if self.stack[rb + key as usize].is_number() {
                                JitInfo::SEEN | JitInfo::SEEN_ELEMENT
                            } else {
                                JitInfo::SEEN
                            },
                        );
                        if let (Some(o), Some(n)) = (
                            self.stack[rb + obj as usize].as_object(),
                            self.stack[rb + key as usize].as_number(),
                        ) {
                            let i = n as usize;
                            if i as f64 == n {
                                if let Some(x) = self.acc.as_number()
                                    && self.typed_set_fast(o, i, x)
                                {
                                    code.jit.note(pc - 1, JitInfo::SEEN_TYPED_ARRAY);
                                    continue;
                                }
                                let r = self.acc;
                                if !o.is_compact()
                                    && let Cell::Object(ob) = self.cell_mut_storing_raw(o.0, &r)
                                    && let ObjectKind::Array { length, .. } = ob.kind
                                    && i < length as usize
                                    && ob.extensible
                                    && let Some(d) = ob.props.dense_mut()
                                    && let Some(slot) = d.get_mut(i)
                                    && !slot.is_empty()
                                {
                                    *slot = r;
                                    continue;
                                }
                            }
                        }
                        code.jit.note(pc - 1, JitInfo::SEEN_DENSE_MISS);
                        self.frames[fi].pc = pc;
                        let o = self.shapes.prims.val(&self.stack[rb + obj as usize]);
                        let k = self.shapes.prims.val(&self.stack[rb + key as usize]);
                        let v = self.acc_val();
                        let strict = code.strict;
                        if let Err(e) = self.set_keyed(&o, &k, v, strict) {
                            break e;
                        }
                    }
                    Insn::Call {
                        callee,
                        this,
                        args,
                        argc,
                    } => {
                        self.frames[fi].pc = pc;
                        match self.op_call(rb, callee, this, args, argc) {
                            Ok(true) => {
                                code.jit
                                    .note(pc - 1, JitInfo::SEEN | JitInfo::SEEN_BYTECODE_CALL);
                                continue 'frames;
                            }
                            Ok(false) => {
                                code.jit.note(pc - 1, JitInfo::SEEN);
                                // A built-in that entered large strings:
                                // safepoint (and sweep the table) at the
                                // next instruction, charging only the
                                // instructions run.
                                if self.shapes.prims.sweep_wanted() {
                                    quantum -= tick - 1;
                                    tick = 1;
                                }
                            }
                            Err(e) => break e,
                        }
                    }
                    Insn::Return => {
                        self.frames[fi].pc = pc;
                        let v = self.acc_val();
                        if let Some(o) = self.pop_return(entry, v) {
                            self.interp_tail(&code, quantum - tick);
                            return Ok(o);
                        }
                        continue 'frames;
                    }
                    other => {
                        self.frames[fi].pc = pc;
                        match self.step(fi, rb, other) {
                            Ok(Flow::Next) => pc = self.frames[fi].pc,
                            Ok(Flow::Call) => continue 'frames,
                            Ok(Flow::Yield(v, raw)) => {
                                let frame = self.detach_top();
                                self.interp_tail(&code, quantum - tick);
                                return Ok(Outcome::Yield(v, raw, Box::new(frame)));
                            }
                            Ok(Flow::Await(v)) => {
                                let frame = self.detach_top();
                                self.interp_tail(&code, quantum - tick);
                                return Ok(Outcome::Await(v, Box::new(frame)));
                            }
                            Ok(Flow::GeneratorStart) => {
                                let frame = self.detach_top();
                                self.interp_tail(&code, quantum - tick);
                                return Ok(Outcome::GeneratorStart(Box::new(frame)));
                            }
                            Err(e) => break e,
                        }
                    }
                }
            };
            pending = Some(err);
        }
    }

    /// Leaving the interpreter loop: the instructions run since its last
    /// safepoint are charged to the step budget (and the profile), so an
    /// activation shorter than a quantum (a callback, a getter, an
    /// interpreted callee of compiled code) counts every instruction it ran,
    /// as compiled code does, instead of one step.
    #[inline]
    fn interp_tail(&mut self, code: &CodeBlock, steps: u32) {
        self.charge_tail(steps);
        if crate::vm::interp_profile::on() {
            self.profile_tail(code, steps);
        }
    }

    /// Charges `steps` to the step budget without a safepoint: a budget
    /// that runs out stops the code at the next safepoint (which charges at
    /// least one step and halts at zero).
    #[inline]
    fn charge_tail(&mut self, steps: u32) {
        if self.steps_left != u64::MAX {
            self.steps_left = self.steps_left.saturating_sub(u64::from(steps));
        }
    }

    /// `OXJS_INTERP_PROFILE`: charges the instructions run since the last
    /// safepoint to `code` when the interpreter returns to its caller.
    #[cold]
    fn profile_tail(&self, code: &CodeBlock, steps: u32) {
        let class = self.jit_class(code);
        crate::vm::interp_profile::add(code, steps, class);
    }

    fn load_const(&mut self, fi: usize, i: u32) -> Value {
        match &self.frames[fi].code.consts[i as usize] {
            Constant::Number(n) => Value::Number(*n),
            Constant::String(s) => Value::String(s.clone()),
            Constant::BigInt(digits) => {
                let dec = oxide_js_bytecode::bigint_literal_to_decimal(digits);
                Value::BigInt(Rc::new(BigInt::parse_digits(&dec, 10).unwrap_or_default()))
            }
            _ => Value::Undefined,
        }
    }

    #[inline]
    fn env_at(&self, fi: usize, depth: u32) -> EnvRef {
        let mut e = self.frames[fi].env;
        for _ in 0..depth {
            e = self.env(e).parent.unwrap_or(e);
        }
        e
    }

    /// Executes one (less frequent) instruction of frame `fi` whose
    /// registers start at `rb`. The frame's pc is up to date (past the
    /// instruction); jumps update it.
    #[inline(never)]
    fn step(&mut self, fi: usize, rb: usize, insn: Insn) -> JsResult<Flow> {
        match insn {
            Insn::LdaNewTarget => {
                self.acc = self.frames[fi].new_target;
            }
            Insn::LdaFunc => {
                let v = self.frames[fi].func.map_or(Value::Undefined, Value::Object);
                self.set_acc(&v);
            }
            Insn::LdaGlobalThis => {
                let r = self.frames[fi].realm;
                self.acc = RawValue::Object(self.realms[r as usize].global_this);
            }
            Insn::CreateUnmappedArguments => {
                let o = self.create_arguments_object(fi, None);
                self.acc = RawValue::Object(o);
            }
            Insn::LdaArgc => {
                self.acc = RawValue::Number(f64::from(self.frames[fi].argc));
            }
            Insn::GetArgKeyed { mapped } => {
                if let Some(n) = self.acc.as_number()
                    && n >= 0.0
                    && let i = n as usize
                    && i as f64 == n
                    && let Some(&v) = self.frame_args(fi).get(i)
                {
                    self.acc = v;
                    return Ok(Flow::Next);
                }
                let k = self.acc_val();
                let key = self.to_property_key(&k)?;
                let o = self.elided_arguments_object(fi, mapped);
                let v = self.get_v(&Value::Object(o), &key)?;
                self.set_acc(&v);
            }
            Insn::CallApplyArgs {
                callee,
                this,
                args,
                mapped,
            } => {
                let c = self.reg(rb, callee);
                let target = self.reg(rb, this);
                let new_this = self.reg(rb, args);
                if let Value::Object(co) = c
                    && let ObjectKind::Native(n) = &self.obj(co).kind
                    && n.special == crate::object::NativeSpecial::FunctionApply
                    && self.is_callable(&target)
                {
                    if icstats::on() {
                        icstats::count(C::CallApplyArgs);
                    }
                    let (base, argc) = (self.frames[fi].base, self.frames[fi].argc as usize);
                    if let Value::Object(t) = target
                        && let ObjectKind::Function(fd) = &self.obj(t).kind
                        && runs_inline(&fd.code)
                        && !matches!(
                            fd.code.kind,
                            CodeKind::ClassConstructor | CodeKind::DerivedConstructor
                        )
                    {
                        // The optimizing tier inlines the functions an
                        // `apply` forwards to (design-jsir.md §14.26).
                        let key = std::rc::Rc::as_ptr(&fd.code) as usize;
                        self.frames[fi].code.jit.note_apply(
                            self.frames[fi].pc.saturating_sub(1),
                            key,
                            t.to_bits(),
                        );
                        self.push_function_frame(
                            t,
                            new_this,
                            ArgSrc::Stack(base, argc),
                            Value::Undefined,
                            false,
                        )?;
                        return Ok(Flow::Call);
                    }
                    if let Value::Object(t) = target
                        && matches!(self.obj(t).kind, ObjectKind::Native(_))
                    {
                        // The optimizing tier calls a WebAssembly function
                        // an `apply` forwards to directly.
                        self.frames[fi].code.jit.note_apply_native(
                            self.frames[fi].pc.saturating_sub(1),
                            RawValue::Object(t).bits(),
                        );
                    }
                    let a = self.regs_to_vec(base, argc);
                    let r = self.call_value(target, new_this, &a);
                    self.give_arg_vec(a);
                    return r;
                }
                let o = self.elided_arguments_object(fi, mapped);
                return self.call_value(c, target, &[new_this, Value::Object(o)]);
            }
            Insn::CreateMappedArguments(c) => {
                let map = match &self.frames[fi].code.consts[c as usize] {
                    Constant::ArgMap(m) => m.clone(),
                    _ => Rc::from(Vec::new()),
                };
                let o = self.create_arguments_object(fi, Some(map));
                self.acc = RawValue::Object(o);
            }
            Insn::CreateRest(i) => {
                let n = self.frame_args(fi).len().saturating_sub(i as usize);
                let mut rest = self.shapes.bufs.values.take(n);
                self.frame_args_into(fi, i as usize, &mut rest);
                let a = self.new_array(rest);
                self.acc = RawValue::Object(a);
            }
            Insn::PushEnv(c) => {
                let Constant::Scope(info) = &self.frames[fi].code.consts[c as usize] else {
                    return Err(self.type_error("bad scope constant"));
                };
                let info = info.clone();
                let parent = self.frames[fi].env;
                let e = self.new_decl_env(Some(parent), info);
                self.frames[fi].env = e;
                self.frames[fi].env_depth += 1;
            }
            Insn::PopEnv => {
                let e = self.frames[fi].env;
                let parent = self.env(e).parent.unwrap_or(e);
                self.frames[fi].env = parent;
                self.frames[fi].env_depth = self.frames[fi].env_depth.saturating_sub(1);
            }
            Insn::CopyEnv => {
                let e = self.frames[fi].env;
                let n = self.copy_env(e);
                self.frames[fi].env = n;
            }
            Insn::PushWith => {
                let v = self.acc_val();
                let o = self.to_object(&v)?;
                let parent = self.frames[fi].env;
                let e = self.alloc_env(crate::heap::Env {
                    parent: Some(parent),
                    kind: crate::heap::EnvKind::Object(o),
                });
                self.frames[fi].env = e;
                self.frames[fi].env_depth += 1;
            }
            Insn::LdaGlobalOrUndef { name } => {
                let n = self.const_str(fi, name);
                let v = self.global_get(fi, &n, true)?;
                self.set_acc(&v);
            }
            Insn::InitGlobalLex { name } => {
                let n = self.const_str(fi, name);
                let v = self.acc;
                self.shapes.prims.escape_raw(&v);
                let r = self.frames[fi].realm as usize;
                if let Some(b) = self.realms[r].lex_mut(&n) {
                    b.value = v;
                }
            }
            Insn::DeclareGlobals(c) => {
                let Constant::GlobalDecls(d) = &self.frames[fi].code.consts[c as usize] else {
                    return Err(self.type_error("bad declarations constant"));
                };
                let d = d.clone();
                self.global_declaration_instantiation(fi, &d)?;
            }
            Insn::DeclareGlobalFunc { name } => {
                let n = self.const_str(fi, name);
                let v = self.acc_val();
                self.create_global_function_binding(fi, n, v, false)?;
            }
            Insn::DeclareEvalVars(c) => {
                let Constant::GlobalDecls(d) = &self.frames[fi].code.consts[c as usize] else {
                    return Err(self.type_error("bad declarations constant"));
                };
                let d = d.clone();
                self.eval_declaration_instantiation(fi, &d)?;
            }
            Insn::StaEvalVar { name } => {
                let n = self.const_str(fi, name);
                let v = self.acc_val();
                self.eval_annex_b_set(fi, n, v)?;
            }
            Insn::DeclareEvalFunc { name } => {
                let n = self.const_str(fi, name);
                let v = self.acc_val();
                self.eval_declare_function(fi, n, v)?;
            }
            Insn::LdaName { name } => {
                let n = self.const_str(fi, name);
                let v = self.dyn_get(fi, &n, false)?.0;
                self.set_acc(&v);
            }
            Insn::LdaNameOrUndef { name } => {
                let n = self.const_str(fi, name);
                let v = self.dyn_get(fi, &n, true)?.0;
                self.set_acc(&v);
            }
            Insn::LdaNameThis { name, this } => {
                let n = self.const_str(fi, name);
                let (v, t) = self.dyn_get(fi, &n, false)?;
                self.set_acc(&v);
                self.set_reg(rb, this, &t);
            }
            Insn::StaName { name } => {
                let n = self.const_str(fi, name);
                let v = self.acc_val();
                self.dyn_set(fi, &n, v)?;
            }
            Insn::ResolveName { name, dst } => {
                let n = self.const_str(fi, name);
                let b = self.dyn_resolve_base(fi, &n)?;
                self.set_reg(rb, dst, &b);
            }
            Insn::LdaNameRef { name, base } => {
                let n = self.const_str(fi, name);
                let b = self.reg(rb, base);
                let v = self.dyn_get_ref(fi, &n, &b)?;
                self.set_acc(&v);
            }
            Insn::StaNameRef { name, base } => {
                let n = self.const_str(fi, name);
                let b = self.reg(rb, base);
                let v = self.acc_val();
                self.dyn_set_ref(fi, &n, &b, v)?;
            }
            Insn::DeleteName { name } => {
                let n = self.const_str(fi, name);
                let r = self.dyn_delete(fi, &n)?;
                self.acc = RawValue::Bool(r);
            }
            Insn::LdaDynSpecial { name } => {
                let n = self.const_str(fi, name);
                let v = self.dyn_special(fi, &n);
                self.set_acc(&v);
            }
            Insn::ThrowIfHole(name) => {
                if matches!(self.acc, RawValue::Empty) {
                    let n = self.const_str(fi, name);
                    let msg = if n.eq_str("this") {
                        "Must call super constructor in derived class before accessing 'this' or returning from derived constructor".to_owned()
                    } else {
                        format!("Cannot access '{n}' before initialization")
                    };
                    return Err(self.throw_error(ErrorType::Reference, &msg));
                }
            }
            Insn::ThrowIfNotHole => {
                if !matches!(self.acc, RawValue::Empty) {
                    return Err(self.throw_error(
                        ErrorType::Reference,
                        "Super constructor may only be called once",
                    ));
                }
            }
            Insn::ThrowConstAssign(name) => {
                let n = self.const_str(fi, name);
                return Err(self.type_error(&format!("Assignment to constant variable '{n}'")));
            }
            Insn::CreateClosure(c) => {
                let Constant::Function(code) = &self.frames[fi].code.consts[c as usize] else {
                    return Err(self.type_error("bad function constant"));
                };
                let code = code.clone();
                let env = self.frames[fi].env;
                let sm = self.frames[fi].script_or_module;
                let f = self.create_closure(code, env, sm);
                self.acc = RawValue::Object(f);
            }
            Insn::SetFunctionName { key, prefix } => {
                let k = self.reg(rb, key);
                if let Some(f) = self.acc.as_object() {
                    let pk = self.to_property_key(&k)?;
                    let p = match prefix {
                        1 => Some("get"),
                        2 => Some("set"),
                        _ => None,
                    };
                    self.set_function_name(f, &pk, p);
                }
            }
            Insn::CreateObject { site, props } => {
                let o = self.new_literal_object(fi, site, props);
                self.acc = RawValue::Object(o);
            }
            Insn::CreateArray => {
                let o = self.new_array(Vec::new());
                self.acc = RawValue::Object(o);
            }
            Insn::ArrayPush(r) => {
                let a = self.reg(rb, r);
                let v = self.acc_val();
                if let Value::Object(a) = a {
                    self.array_push_raw(a, v);
                }
            }
            Insn::ArrayHole(r) => {
                if let Value::Object(a) = self.reg(rb, r)
                    && let ObjectKind::Array { length, .. } = &mut self.obj_mut(a).kind
                {
                    *length += 1;
                }
            }
            Insn::ArraySpread(r) => {
                let a = self.reg(rb, r);
                let src = self.acc_val();
                if let Value::Object(a) = a {
                    self.array_spread(a, &src)?;
                }
            }
            Insn::DefineOwn { obj, key } => {
                let o = self.reg(rb, obj);
                let k = self.reg(rb, key);
                let v = self.acc_val();
                if let Value::Object(o) = o {
                    let k = self.to_property_key(&k)?;
                    self.create_data_property_or_throw(o, k, v)?;
                }
            }
            Insn::DefineNamed { obj, name, ic } => {
                let o = self.reg(rb, obj);
                let v = self.acc_val();
                if let Value::Object(o) = o {
                    let code = self.frames[fi].code.clone();
                    let site = &code.ics[ic as usize];
                    if !self.ic_define(site, o, &v) {
                        let k = self.key_const(fi, name);
                        let before = self.shape_of(o);
                        // A compact object: in place (no forward).
                        let done = match self.c_unforwarded(o) {
                            Some((w, h)) => self.c_define(w, h, &k, &v).is_some(),
                            None => false,
                        };
                        if !done {
                            self.shapes.named_store.set(true);
                            let r = self.create_data_property_or_throw(o, k.clone(), v);
                            self.shapes.named_store.set(false);
                            r?;
                        }
                        self.ic_fill_define(site, o, &k, before);
                    }
                }
            }
            Insn::DefineMethod {
                obj,
                key,
                kind,
                enumerable,
            } => {
                let o = self.reg(rb, obj);
                let k = self.reg(rb, key);
                let f = self.acc_val();
                if let (Value::Object(o), Value::Object(f)) = (o, f) {
                    let k = self.to_property_key(&k)?;
                    self.define_method_property(o, k, f, kind, enumerable)?;
                }
            }
            Insn::SetProtoLiteral { obj } => {
                let o = self.reg(rb, obj);
                let p = self.acc_val();
                if let Value::Object(o) = o {
                    match p {
                        Value::Object(p) => {
                            self.set_prototype_of(o, Some(p))?;
                        }
                        Value::Null => {
                            self.set_prototype_of(o, None)?;
                        }
                        _ => {}
                    }
                }
            }
            Insn::CopyDataProperties {
                target,
                excluded,
                count,
            } => {
                let t = self.reg(rb, target);
                let src = self.acc_val();
                let mut ex = Vec::new();
                for i in 0..count {
                    let k = self.reg(rb, excluded + i);
                    ex.push(self.to_property_key(&k)?);
                }
                if let Value::Object(t) = t {
                    self.copy_data_properties(t, &src, &ex)?;
                }
            }
            Insn::GetTemplateObject(c) => {
                let o = self.get_template_object(fi, c);
                self.acc = RawValue::Object(o);
            }
            Insn::CreateRegExp(c) => {
                let (p, fl) = match &self.frames[fi].code.consts[c as usize] {
                    Constant::RegExp { pattern, flags } => (pattern.clone(), flags.clone()),
                    _ => (JsStr::empty(), JsStr::empty()),
                };
                let ctor = Value::Object(self.intrinsics().regexp);
                let r = self.construct(&ctor, &[Value::String(p), Value::String(fl)], None)?;
                self.set_acc(&r);
            }
            Insn::DeleteKeyed { obj } => {
                let o = self.reg(rb, obj);
                let k = self.acc_val();
                let o = self.to_object(&o)?;
                let k = self.to_property_key(&k)?;
                let r = self.delete(o, &k)?;
                if !r && self.frames[fi].code.strict {
                    return Err(
                        self.type_error(&format!("Cannot delete property '{}'", k.to_js_string()))
                    );
                }
                self.acc = RawValue::Bool(r);
            }
            Insn::GetMethod { obj, name } => {
                let o = self.reg(rb, obj);
                let k = self.key_const(fi, name);
                let m = self.get_method(&o, &k)?;
                self.set_acc(&m);
            }
            Insn::GetSuper { home_fn, this } => {
                let h = self.reg(rb, home_fn);
                let t = self.reg(rb, this);
                let k = self.acc_val();
                let base = self.super_base(&h)?;
                let k = self.to_property_key(&k)?;
                let Some(base) = base else {
                    return Err(self.type_error("Cannot read properties of null (super)"));
                };
                let v = self.get(base, &k, &t)?;
                self.set_acc(&v);
            }
            Insn::SetSuper { home_fn, this, key } => {
                let h = self.reg(rb, home_fn);
                let t = self.reg(rb, this);
                let k = self.reg(rb, key);
                let v = self.acc_val();
                let base = self.super_base(&h)?;
                let k = self.to_property_key(&k)?;
                let Some(base) = base else {
                    return Err(self.type_error("Cannot set properties of null (super)"));
                };
                let ok = self.set(base, k.clone(), v, &t)?;
                if !ok && self.frames[fi].code.strict {
                    return Err(self.type_error(&format!(
                        "Cannot assign to read only property '{}'",
                        k.to_js_string()
                    )));
                }
            }
            Insn::CreatePrivateName(c) => {
                let d = self.const_str(fi, c);
                let s = crate::value::Symbol::new_private(d);
                self.set_acc(&(Value::Symbol(s)));
            }
            Insn::GetPrivate { obj } => {
                let o = self.reg(rb, obj);
                let n = self.acc_val();
                let v = self.private_get(&o, &n)?;
                self.set_acc(&v);
            }
            Insn::SetPrivate { obj, name } => {
                let o = self.reg(rb, obj);
                let n = self.reg(rb, name);
                let v = self.acc_val();
                self.private_set(&o, &n, v)?;
            }
            Insn::PrivateIn { name } => {
                let n = self.reg(rb, name);
                let o = self.acc_val();
                let Value::Object(o) = o else {
                    return Err(self.type_error(
                        "Cannot use 'in' operator to search for a private field in a non-object",
                    ));
                };
                let Value::Symbol(s) = n else {
                    return Err(self.type_error("bad private name"));
                };
                let has = self.obj(o).privates.iter().any(|(k, _)| *k == s);
                self.acc = RawValue::Bool(has);
            }
            Insn::CreateClass {
                ctor,
                heritage,
                name,
                proto_dst,
            } => {
                let code = match &self.frames[fi].code.consts[ctor as usize] {
                    Constant::Function(c) => c.clone(),
                    _ => return Err(self.type_error("bad class constructor")),
                };
                let h = if heritage == oxide_js_bytecode::code::NO_REG {
                    None
                } else {
                    Some(self.reg(rb, heritage))
                };
                let n = self.reg(rb, name);
                let (f, proto) = self.create_class(fi, code, h, n)?;
                self.stack[rb + proto_dst as usize] = RawValue::Object(proto);
                self.acc = RawValue::Object(f);
            }
            Insn::DefinePrivateMethod {
                class,
                name,
                kind,
                is_static,
            } => {
                let c = self.reg(rb, class);
                let n = self.reg(rb, name);
                let m = self.acc_val();
                self.define_private_method(&c, &n, &m, kind, is_static)?;
            }
            Insn::DefineField { obj, key } => {
                let o = self.reg(rb, obj);
                let k = self.reg(rb, key);
                let v = self.acc_val();
                self.define_field(&o, &k, v)?;
            }
            Insn::SetClassFields { class } => {
                let c = self.reg(rb, class);
                let init = self.acc_val();
                if let (Value::Object(c), Value::Object(init)) = (c, init) {
                    let proto = self
                        .obj(c)
                        .props
                        .get_data(&self.shapes, &PropertyKey::from_static("prototype"));
                    if let ObjectKind::Function(fd) = &mut self.obj_mut(init).kind {
                        fd.home = proto.and_then(|p| p.as_object());
                    }
                    if let ObjectKind::Function(fd) = &mut self.obj_mut(c).kind {
                        fd.class_mut().fields = Some(init);
                    }
                }
            }
            Insn::FinishClass { class, proto } => {
                for r in [class, proto] {
                    if let Value::Object(o) = self.reg(rb, r) {
                        self.finish_building_one(o);
                    }
                }
            }
            Insn::RunStaticInit { class } => {
                let c = self.reg(rb, class);
                let init = self.acc_val();
                if let (Value::Object(co), Value::Object(io)) = (&c, &init) {
                    if let ObjectKind::Function(fd) = &mut self.obj_mut(*io).kind {
                        fd.home = Some(*co);
                    }
                    self.call(&init, c.clone(), &[])?;
                }
            }
            Insn::InitFields { func } => {
                let f = self.reg(rb, func);
                let this = self.acc_val();
                if let (Value::Object(f), Value::Object(t)) = (f, this) {
                    self.initialize_instance_elements(t, f)?;
                }
            }
            Insn::GetSuperConstructor { func } => {
                let f = self.reg(rb, func);
                let v = match f {
                    Value::Object(f) => {
                        self.get_prototype_of(f)?.map_or(Value::Null, Value::Object)
                    }
                    _ => Value::Null,
                };
                self.set_acc(&v);
            }
            Insn::CallSpread { callee, this, args } => {
                let c = self.reg(rb, callee);
                let t = self.reg(rb, this);
                let a = self.array_values(&self.reg(rb, args));
                return self.call_value(c, t, &a);
            }
            Insn::CallEval {
                callee,
                this,
                args,
                argc,
                info,
            } => {
                let c = self.reg(rb, callee);
                let t = self.reg(rb, this);
                let a: Vec<Value> = if argc == u32::MAX {
                    self.array_values(&self.reg(rb, args))
                } else {
                    self.stack[rb + args as usize..rb + (args + argc) as usize]
                        .iter()
                        .map(|r| self.shapes.prims.val(r))
                        .collect()
                };
                let realm = self.frames[fi].realm;
                if let Value::Object(o) = c
                    && o == self.realms[realm as usize].intrinsics.eval
                {
                    let Constant::EvalInfo(info) = &self.frames[fi].code.consts[info as usize]
                    else {
                        return Err(self.type_error("bad eval info"));
                    };
                    let info = info.clone();
                    let src = a.first().cloned().unwrap_or_default();
                    let v = self.direct_eval(fi, src, &info)?;
                    self.set_acc(&v);
                    return Ok(Flow::Next);
                }
                return self.call_value(c, t, &a);
            }
            Insn::New { callee, args, argc } => {
                let c = self.reg(rb, callee);
                if let Value::Object(o) = &c {
                    let f = &self.frames[fi];
                    f.code.jit.note_new(f.pc.wrapping_sub(1), o.to_bits());
                }
                return self.construct_value(c, ArgSrc::Stack(rb + args as usize, argc as usize));
            }
            Insn::NewSpread { callee, args } => {
                let c = self.reg(rb, callee);
                let a = self.array_values(&self.reg(rb, args));
                return self.construct_value(c, ArgSrc::Slice(&a));
            }
            Insn::SuperCall {
                ctor,
                new_target,
                args,
                argc,
            } => {
                let c = self.reg(rb, ctor);
                let nt = self.reg(rb, new_target);
                let a = self.regs_to_vec(rb + args as usize, argc as usize);
                let v = self.super_call(c, nt, &a);
                self.give_arg_vec(a);
                self.set_acc(&(v?));
            }
            Insn::SuperCallSpread {
                ctor,
                new_target,
                args,
            } => {
                let c = self.reg(rb, ctor);
                let nt = self.reg(rb, new_target);
                let a = self.array_values(&self.reg(rb, args));
                let v = self.super_call(c, nt, &a)?;
                self.set_acc(&v);
            }
            Insn::SuperCallForward { ctor, new_target } => {
                let c = self.reg(rb, ctor);
                let nt = self.reg(rb, new_target);
                let mut a = Vec::new();
                self.frame_args_into(fi, 0, &mut a);
                let v = self.super_call(c, nt, &a)?;
                self.set_acc(&v);
            }
            Insn::JumpIfObject(t) => {
                if self.acc.is_object() {
                    self.frames[fi].pc = t as usize;
                }
            }
            Insn::JumpIfNotHole(t) => {
                if !matches!(self.acc, RawValue::Empty) {
                    self.frames[fi].pc = t as usize;
                }
            }
            Insn::Throw => {
                let v = self.acc_val();
                if self.profiler.is_some() {
                    self.profile_throw(&v);
                }
                if !matches!(&v, Value::Object(o) if matches!(self.obj_for_kind(*o).kind, ObjectKind::Error(_)))
                {
                    self.last_throw_stack = self.capture_stack(None);
                }
                return Err(Throw::Value(v));
            }
            Insn::ThrowError { kind, msg } => {
                let m = self.const_str(fi, msg).to_rust_string();
                let ty = match kind {
                    ErrorKind::Type => ErrorType::Type,
                    ErrorKind::Reference => ErrorType::Reference,
                    ErrorKind::Syntax => ErrorType::Syntax,
                    ErrorKind::Range => ErrorType::Range,
                };
                return Err(self.throw_error(ty, &m));
            }
            Insn::ThrowIfNotObject(msg) => {
                if !self.acc.is_object() {
                    let m = self.const_str(fi, msg).to_rust_string();
                    return Err(self.type_error(&m));
                }
            }
            Insn::RequireObjectCoercible => {
                if self.acc.is_nullish() {
                    return Err(self.type_error("Cannot destructure 'undefined' or 'null'"));
                }
            }
            Insn::Debugger | Insn::Nop => {}
            Insn::GetIterator {
                dst,
                is_async,
                lazy,
            } => {
                if lazy && !is_async && self.lazy_array_iterator(self.acc) {
                    self.stack[rb + dst as usize] = RawValue::Number(0.0);
                    self.stack[rb + dst as usize + 1] = self.acc;
                    return Ok(Flow::Next);
                }
                let v = self.acc_val();
                let (it, next) = if is_async {
                    self.get_async_iterator(&v)?
                } else {
                    self.get_iterator(&v)?
                };
                self.set_reg(rb, dst, &it);
                self.set_reg(rb, dst + 1, &next);
            }
            Insn::IterStep { iter, done } => {
                // A lazy array iteration (`Vm::lazy_array_iterator`).
                if let Some(index) = self.stack[rb + iter as usize].as_number() {
                    let step = match self.stack[rb + iter as usize + 1].as_object() {
                        Some(a) => self.lazy_iter_step(a, index),
                        None => Ok(None),
                    };
                    let next = match &step {
                        Ok(Some(_)) => index + 1.0,
                        _ => crate::iter::LAZY_ITER_DONE,
                    };
                    self.stack[rb + iter as usize] = RawValue::Number(next);
                    match step? {
                        Some(v) => self.acc = v,
                        None => self.frames[fi].pc = done as usize,
                    }
                    return Ok(Flow::Next);
                }
                let it = self.reg(rb, iter);
                let next = self.reg(rb, iter + 1);
                if let (Value::Object(ito), Value::Object(nf)) = (&it, &next)
                    && *nf == self.intrinsics().array_iterator_next
                    && let Some(step) = self.array_iter_step(*ito)
                {
                    match step {
                        Some(v) => self.set_acc(&v),
                        None => self.frames[fi].pc = done as usize,
                    }
                    return Ok(Flow::Next);
                }
                match self.iterator_step_value(&it, &next)? {
                    Some(v) => self.set_acc(&v),
                    None => self.frames[fi].pc = done as usize,
                }
            }
            Insn::IterNext { iter } => {
                let it = self.reg(rb, iter);
                let next = self.reg(rb, iter + 1);
                let arg = self.acc_val();
                let r = self.call(&next, it, &[arg])?;
                self.set_acc(&r);
            }
            Insn::IterClose { iter } => {
                if let Some(it) = self.lazy_iter_close(rb, iter) {
                    self.iterator_close(&it)?;
                }
            }
            Insn::IterCloseQuiet { iter } => {
                if let Some(it) = self.lazy_iter_close(rb, iter) {
                    let acc = self.acc_val();
                    self.root(&acc);
                    let _ = self.iterator_close_quiet(&it);
                    self.set_acc(&acc);
                }
            }
            Insn::ForInPrepare { dst } => {
                let v = self.acc_val();
                let at = rb + dst as usize;
                match self.for_in_fast_start(&v) {
                    Some(pos) => {
                        self.stack[at] = self.acc;
                        self.stack[at + 1] = RawValue::Number(pos);
                    }
                    None => {
                        let it = self.for_in_iterator(&v)?;
                        self.set_reg(rb, dst, &it);
                        self.stack[at + 1] = RawValue::Undefined;
                    }
                }
            }
            Insn::ForInNext { iter, done } => {
                let at = rb + iter as usize;
                let next = if let Some(pos) = self.stack[at + 1].as_number() {
                    let o = self.stack[at].as_object().expect("for-in object");
                    let (k, pos) = self.for_in_fast_next(o, pos)?;
                    self.stack[at + 1] = RawValue::Number(pos);
                    k
                } else {
                    let it = self.reg(rb, iter);
                    self.for_in_next(&it)?
                };
                match next {
                    Some(k) => self.set_acc(&k),
                    None => self.frames[fi].pc = done as usize,
                }
            }
            Insn::GeneratorStart => return Ok(Flow::GeneratorStart),
            Insn::Yield => return Ok(Flow::Yield(self.acc_val(), false)),
            Insn::YieldRaw => return Ok(Flow::Yield(self.acc_val(), true)),
            Insn::ResumeIsReturn(t) => {
                if self.frames[fi].resume_return {
                    self.frames[fi].resume_return = false;
                    self.frames[fi].pc = t as usize;
                }
            }
            Insn::Await => return Ok(Flow::Await(self.acc_val())),
            Insn::DynamicImport { options, phase } => {
                let spec = self.acc_val();
                let opts = self.reg(rb, options);
                let sm = self.frames[fi].script_or_module;
                let p = self.dynamic_import(sm, spec, opts, phase)?;
                self.set_acc(&p);
            }
            Insn::ImportMeta => {
                let sm = self.frames[fi].script_or_module;
                let v = self.import_meta(sm);
                self.set_acc(&v);
            }
            Insn::Dispose { stack, op } => {
                let st = self.reg(rb, stack);
                let acc = self.acc_val();
                let v = self.dispose_op(op, &st, acc)?;
                self.set_acc(&v);
            }
            // Handled by the main loop.
            Insn::LdaUndefined
            | Insn::LdaNull
            | Insn::LdaTrue
            | Insn::LdaFalse
            | Insn::LdaHole
            | Insn::LdaInt(_)
            | Insn::LdaConst(_)
            | Insn::Ldar(_)
            | Insn::Star(_)
            | Insn::Mov { .. }
            | Insn::LdaArg(_)
            | Insn::LdaThisArg
            | Insn::LdaEnv { .. }
            | Insn::StaEnv { .. }
            | Insn::Jump(_)
            | Insn::JumpIfTrue(_)
            | Insn::JumpIfFalse(_)
            | Insn::JumpIfNullish(_)
            | Insn::JumpIfNotNullish(_)
            | Insn::JumpIfUndefined(_)
            | Insn::JumpIfNotUndefined(_)
            | Insn::JumpIfIntEq { .. }
            | Insn::Binary { .. }
            | Insn::BinaryReg { .. }
            | Insn::BinaryInt { .. }
            | Insn::Unary(_)
            | Insn::GetNamed { .. }
            | Insn::SetNamed { .. }
            | Insn::LdaGlobal { .. }
            | Insn::StaGlobal { .. }
            | Insn::GetKeyed { .. }
            | Insn::SetKeyed { .. }
            | Insn::Call { .. }
            | Insn::Return => unreachable!("instruction handled by the main loop"),
        }
        Ok(Flow::Next)
    }

    /// One step of the built-in array values iterator `it` over an Array
    /// (`Some(None)` when done), or `None` when the generic protocol is
    /// needed (other kinds, holes, non-arrays).
    pub(crate) fn array_iter_step(&mut self, it: ObjRef) -> Option<Option<Value>> {
        let ObjectKind::Slots(crate::object::tags::ARRAY_ITERATOR, s) = &self.obj_for_kind(it).kind
        else {
            return None;
        };
        let (Value::Number(index), Value::Number(kind)) = (s.get(1)?, s.get(2)?) else {
            return None;
        };
        if *kind != 1.0 {
            return None;
        }
        let index = *index as usize;
        let t = match s.first()? {
            Value::Object(t) => *t,
            Value::Undefined => return Some(None),
            _ => return None,
        };
        let tob = self.obj(t);
        let ObjectKind::Array { length, .. } = tob.kind else {
            return None;
        };
        if index >= length as usize {
            if let ObjectKind::Slots(_, s) = &mut self.obj_mut(it).kind {
                s[0] = Value::Undefined;
            }
            return Some(None);
        }
        let v = match *tob.props.dense()?.get(index)? {
            RawValue::Empty => return None,
            v => self.shapes.prims.val(&v),
        };
        if let ObjectKind::Slots(_, s) = &mut self.obj_mut(it).kind {
            s[1] = Value::Number((index + 1) as f64);
        }
        Some(Some(v))
    }

    /// ToBoolean with the IsHTMLDDA special case.
    pub fn truthy(&self, v: &Value) -> bool {
        match v {
            Value::Object(o) => self.c_unforwarded(*o).is_some() || !self.obj(*o).html_dda,
            v => v.to_boolean(),
        }
    }

    fn unary_op(&mut self, op: UnOp, v: &Value) -> JsResult<Value> {
        Ok(match op {
            UnOp::Not => Value::Bool(!self.truthy(v)),
            UnOp::TypeOf => self.type_of_value(v),
            UnOp::ToString => Value::String(self.to_string(v)?),
            // Numbers, strings and symbols stay as they are: every consumer
            // of a computed key (keyed access, definitions, function names,
            // rest exclusions) converts it again, and ToPropertyKey of a
            // primitive has no side effects. Numbers then need no string
            // (`a[i] += x`).
            UnOp::ToPropertyKey => match v {
                Value::Number(_) | Value::String(_) | Value::Symbol(_) => v.clone(),
                _ => self.to_property_key(v)?.to_value(),
            },
            UnOp::ToObject => Value::Object(self.to_object(v)?),
            UnOp::Plus => Value::Number(self.to_number(v)?),
            UnOp::Neg | UnOp::BitNot | UnOp::ToNumeric | UnOp::Inc | UnOp::Dec => {
                match self.to_numeric(v)? {
                    Numeric::Number(n) => Value::Number(match op {
                        UnOp::Neg => -n,
                        UnOp::BitNot => f64::from(!crate::conv::f64_to_int32(n)),
                        UnOp::Inc => n + 1.0,
                        UnOp::Dec => n - 1.0,
                        _ => n,
                    }),
                    Numeric::BigInt(b) => Value::BigInt(Rc::new(match op {
                        UnOp::Neg => b.neg(),
                        UnOp::BitNot => b.bitnot(),
                        UnOp::Inc => b.add(&BigInt::from_i64(1)),
                        UnOp::Dec => b.sub(&BigInt::from_i64(1)),
                        _ => (*b).clone(),
                    })),
                }
            }
        })
    }

    /// `Call` instruction: pushes a frame for an inline bytecode callee
    /// (returns true) or calls it and leaves the result in acc.
    fn op_call(
        &mut self,
        rb: usize,
        callee: u32,
        this: u32,
        args: u32,
        argc: u32,
    ) -> JsResult<bool> {
        if let Some(o) = self.stack[rb + callee as usize].as_object()
            && let ObjectKind::Function(fd) = &self.obj_for_kind(o).kind
            && runs_inline(&fd.code)
        {
            if matches!(
                fd.code.kind,
                CodeKind::ClassConstructor | CodeKind::DerivedConstructor
            ) {
                return Err(self.type_error("Class constructor cannot be invoked without 'new'"));
            }
            if icstats::on() {
                icstats::count(C::CallBytecode);
            }
            let t = self.shapes.prims.val(&self.stack[rb + this as usize]);
            self.push_function_frame(
                o,
                t,
                ArgSrc::Stack(rb + args as usize, argc as usize),
                Value::Undefined,
                false,
            )?;
            return Ok(true);
        }
        if let Some(pushed) = self.call_bound_inline(rb, callee, args, argc)? {
            return Ok(pushed);
        }
        if let Some(o) = self.stack[rb + callee as usize].as_object()
            && let ObjectKind::Native(n) = &self.obj_for_kind(o).kind
        {
            let (f, realm, special) = (n.f, n.realm, n.special);
            if matches!(
                special,
                crate::object::NativeSpecial::FunctionCall
                    | crate::object::NativeSpecial::FunctionApply
            ) && let Some(pushed) = self.call_special(rb, special, this, args, argc)?
            {
                if icstats::on() {
                    icstats::count(C::CallSpecial);
                }
                return Ok(pushed);
            }
            if special == crate::object::NativeSpecial::HasOwnProperty
                && argc > 0
                && let Some(b) = self.has_own_fast(
                    self.stack[rb + this as usize],
                    self.stack[rb + args as usize],
                )
            {
                self.acc = RawValue::Bool(b);
                return Ok(false);
            }
            let argc = argc as usize;
            // A built-in answered without an activation.
            if let crate::object::NativeSpecial::Pure(p) = special
                && icstats::knobs().native_call
            {
                let start = rb + args as usize;
                let arg = |vm: &Vm, i: usize| {
                    if i < argc {
                        vm.stack[start + i]
                    } else {
                        RawValue::Undefined
                    }
                };
                let (t, a, b) = (self.stack[rb + this as usize], arg(self, 0), arg(self, 1));
                if let Some(r) = self.pure_native(p, t, a, b, argc) {
                    self.acc = r;
                    return Ok(false);
                }
            }
            // The callee, `this` and the arguments stay in this frame's
            // registers (rooted) while the built-in runs.
            let t = self.shapes.prims.val(&self.stack[rb + this as usize]);
            if argc <= NATIVE_INLINE_ARGS && icstats::knobs().native_call {
                // Few arguments (nearly every call): decoded into a buffer
                // of this native frame, no argument vector.
                if icstats::on() {
                    icstats::count(C::CallNativeFast);
                }
                let mut buf: [Value; NATIVE_INLINE_ARGS] = Default::default();
                let start = rb + args as usize;
                for (b, r) in buf.iter_mut().zip(&self.stack[start..start + argc]) {
                    *b = self.shapes.prims.val(r);
                }
                let r = self.call_native_rooted(o, f, realm, t, &buf[..argc]);
                self.set_acc(&(r?));
                return Ok(false);
            }
            if icstats::on() {
                icstats::count(C::CallNative);
            }
            let a = self.regs_to_vec(rb + args as usize, argc);
            let r = self.call_native_rooted(o, f, realm, t, &a);
            self.give_arg_vec(a);
            self.set_acc(&(r?));
            return Ok(false);
        }
        let c = self.shapes.prims.val(&self.stack[rb + callee as usize]);
        if !self.is_callable(&c) {
            return Err(self.not_callable_error(false));
        }
        if icstats::on() {
            icstats::count(C::CallOther);
        }
        let t = self.shapes.prims.val(&self.stack[rb + this as usize]);
        let a = self.regs_to_vec(rb + args as usize, argc as usize);
        let r = self.call(&c, t, &a);
        self.give_arg_vec(a);
        self.set_acc(&(r?));
        Ok(false)
    }

    /// A bound function in register `callee` whose target is a bytecode
    /// function that runs inline: the target's frame is pushed with the
    /// bound `this` and the bound arguments before the call's
    /// (`Some(true)`), as `[[Call]]` of the bound function would call it,
    /// without a nested activation. `None` (nothing done) for any other
    /// callee.
    fn call_bound_inline(
        &mut self,
        rb: usize,
        callee: u32,
        args: u32,
        argc: u32,
    ) -> JsResult<Option<bool>> {
        let Some(o) = self.stack[rb + callee as usize].as_object() else {
            return Ok(None);
        };
        let ObjectKind::Bound(b) = &self.obj_for_kind(o).kind else {
            return Ok(None);
        };
        let target = b.target;
        let ObjectKind::Function(fd) = &self.obj_for_kind(target).kind else {
            return Ok(None);
        };
        if !runs_inline(&fd.code)
            || matches!(
                fd.code.kind,
                CodeKind::ClassConstructor | CodeKind::DerivedConstructor
            )
        {
            // Class constructors throw from their nested call.
            return Ok(None);
        }
        let ObjectKind::Bound(b) = &self.obj_for_kind(o).kind else {
            unreachable!("checked above")
        };
        let this = b.this.clone();
        if icstats::on() {
            icstats::count(C::CallSpecial);
        }
        let start = rb + args as usize;
        if b.args.is_empty() {
            self.push_function_frame(
                target,
                this,
                ArgSrc::Stack(start, argc as usize),
                Value::Undefined,
                false,
            )?;
        } else {
            let mut a = b.args.clone();
            for r in &self.stack[start..start + argc as usize] {
                a.push(self.shapes.prims.val(r));
            }
            self.push_function_frame(target, this, ArgSrc::Slice(&a), Value::Undefined, false)?;
        }
        Ok(Some(true))
    }

    /// `Function.prototype.call` / `apply` called by `Call`, as the
    /// built-in would call its target, without running the built-in in a
    /// nested activation: a bytecode target's frame is pushed directly
    /// (`Some(true)`); an ordinary built-in target (`hasOwnProperty`,
    /// `Array.prototype.slice`, ...) is called directly with the arguments
    /// read from this frame's registers, its result in acc (`Some(false)`).
    /// Returns `None` (nothing done) when the built-in must run: another
    /// target, or an `apply` argument list that is not a dense Array or
    /// arguments object (reading it could run code).
    fn call_special(
        &mut self,
        rb: usize,
        special: crate::object::NativeSpecial,
        this: u32,
        args: u32,
        argc: u32,
    ) -> JsResult<Option<bool>> {
        use crate::object::NativeSpecial;
        let Some(target) = self.stack[rb + this as usize].as_object() else {
            return Ok(None);
        };
        let fd = match &self.obj_for_kind(target).kind {
            ObjectKind::Function(fd) => fd,
            ObjectKind::Native(n)
                if n.special == NativeSpecial::HasOwnProperty
                    && special == NativeSpecial::FunctionCall
                    && argc > 1 =>
            {
                // `hasOwnProperty.call(o, k)`.
                let start = rb + args as usize;
                let (f, realm) = (n.f, n.realm);
                let Some(b) = self.has_own_fast(self.stack[start], self.stack[start + 1]) else {
                    return self.call_special_native(rb, special, target, f, realm, args, argc);
                };
                self.acc = RawValue::Bool(b);
                return Ok(Some(false));
            }
            ObjectKind::Native(n)
                if matches!(
                    n.special,
                    NativeSpecial::None | NativeSpecial::HasOwnProperty | NativeSpecial::Pure(_)
                ) =>
            {
                let (f, realm) = (n.f, n.realm);
                return self.call_special_native(rb, special, target, f, realm, args, argc);
            }
            _ => return Ok(None),
        };
        if !runs_inline(&fd.code)
            || matches!(
                fd.code.kind,
                CodeKind::ClassConstructor | CodeKind::DerivedConstructor
            )
        {
            return Ok(None);
        }
        let start = rb + args as usize;
        let argc = argc as usize;
        let new_this = if argc > 0 {
            self.shapes.prims.val(&self.stack[start])
        } else {
            Value::Undefined
        };
        match special {
            NativeSpecial::FunctionCall => {
                let (from, n) = if argc > 0 {
                    (start + 1, argc - 1)
                } else {
                    (start, 0)
                };
                self.push_function_frame(
                    target,
                    new_this,
                    ArgSrc::Stack(from, n),
                    Value::Undefined,
                    false,
                )?;
                Ok(Some(true))
            }
            NativeSpecial::FunctionApply => {
                let Some(vals) = self.apply_list(start, argc)? else {
                    return Ok(None);
                };
                let r = self.push_function_frame(
                    target,
                    new_this,
                    ArgSrc::Slice(&vals),
                    Value::Undefined,
                    false,
                );
                self.recycle_values(vals);
                r?;
                Ok(Some(true))
            }
            NativeSpecial::None
            | NativeSpecial::LazyProperty
            | NativeSpecial::HasOwnProperty
            | NativeSpecial::Pure(_) => Ok(None),
        }
    }

    /// The arguments `Function.prototype.apply` passes (its second argument,
    /// at `start + 1` of the stack when `argc > 1`) when reading them runs
    /// no code: none for `undefined` or `null`, the elements of a dense
    /// Array or arguments object; `None` otherwise.
    fn apply_list(&mut self, start: usize, argc: usize) -> JsResult<Option<Vec<Value>>> {
        let list = if argc > 1 {
            self.shapes.prims.val(&self.stack[start + 1])
        } else {
            Value::Undefined
        };
        let mut vals = self.take_values(0);
        match list {
            Value::Undefined | Value::Null => {}
            Value::Object(l) => {
                let ok = self
                    .unobservable_length(l)
                    .is_some_and(|len| self.dense_values_into(l, len, &mut vals));
                if !ok {
                    self.recycle_values(vals);
                    return Ok(None);
                }
            }
            _ => {
                self.recycle_values(vals);
                return Ok(None);
            }
        }
        Ok(Some(vals))
    }

    /// [`Vm::call_special`] with an ordinary built-in target (`target`,
    /// whose function is `f`): calls it with `this` and the arguments
    /// `call` or `apply` give it, from this frame's registers, the result
    /// in acc (`Some(false)`). `Function.prototype.call`'s arguments stay
    /// in the registers (rooted) and few of them are copied into a buffer
    /// (no argument vector).
    #[allow(clippy::too_many_arguments)]
    fn call_special_native(
        &mut self,
        rb: usize,
        special: crate::object::NativeSpecial,
        target: ObjRef,
        f: crate::object::NativeFn,
        realm: RealmId,
        args: u32,
        argc: u32,
    ) -> JsResult<Option<bool>> {
        use crate::object::NativeSpecial;
        let start = rb + args as usize;
        let argc = argc as usize;
        let new_this = if argc > 0 {
            self.shapes.prims.val(&self.stack[start])
        } else {
            Value::Undefined
        };
        let r = match special {
            NativeSpecial::FunctionCall => {
                let (from, n) = if argc > 0 {
                    (start + 1, argc - 1)
                } else {
                    (start, 0)
                };
                if n <= NATIVE_INLINE_ARGS {
                    let mut buf: [Value; NATIVE_INLINE_ARGS] = Default::default();
                    for (b, r) in buf.iter_mut().zip(&self.stack[from..from + n]) {
                        *b = self.shapes.prims.val(r);
                    }
                    self.call_native_rooted(target, f, realm, new_this, &buf[..n])
                } else {
                    let a = self.regs_to_vec(from, n);
                    let r = self.call_native_rooted(target, f, realm, new_this, &a);
                    self.give_arg_vec(a);
                    r
                }
            }
            NativeSpecial::FunctionApply => {
                let Some(vals) = self.apply_list(start, argc)? else {
                    return Ok(None);
                };
                // The elements are no longer reachable from the registers
                // once the built-in runs (it may change the list).
                let mark = self.roots.mark();
                for v in &vals {
                    self.root(v);
                }
                let r = self.call_native_rooted(target, f, realm, new_this, &vals);
                self.roots.truncate(mark);
                self.recycle_values(vals);
                r
            }
            NativeSpecial::None
            | NativeSpecial::LazyProperty
            | NativeSpecial::HasOwnProperty
            | NativeSpecial::Pure(_) => {
                return Ok(None);
            }
        };
        self.set_acc(&(r?));
        Ok(Some(false))
    }

    /// The `length` of an Array, or of an arguments object whose `length`
    /// is still the data property it was created with, if reading it runs
    /// no code.
    fn unobservable_length(&self, o: ObjRef) -> Option<usize> {
        let ob = self.obj(o);
        match &ob.kind {
            ObjectKind::Array { length, .. } => Some(*length as usize),
            ObjectKind::Arguments(a) => {
                let mapped = usize::from(a.is_some());
                // By layout: an arguments object of another realm has the
                // same properties with another prototype.
                let layout = |s: Option<u32>| s.map(|s| self.shapes.layout(s));
                if ob.props.shape().is_none()
                    || layout(ob.props.shape()) != layout(self.arguments_shapes[mapped])
                {
                    return None;
                }
                match ob.props.slot_raw(0).and_then(|r| r.as_number()) {
                    Some(n) if n >= 0.0 && n.fract() == 0.0 && n < 1e9 => Some(n as usize),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The TypeError of a call (`construct`: a `new`) at the active
    /// instruction of the top frame whose callee is not callable, named
    /// after the callee's source text as V8 does (`a.b is not a function`).
    fn not_callable_error(&mut self, construct: bool) -> Throw {
        let what = if construct { "constructor" } else { "function" };
        // The innermost frame, virtual frames of optimized code included
        // (design-jsir.md §14.25: a call out of inlined code).
        let text = self.frames_top_down().next().and_then(|fr| {
            let at = fr.code.position_at(fr.pc.saturating_sub(1));
            crate::stack::callee_text(&fr.code.source, at as usize, construct)
        });
        match text {
            Some(t) => self.type_error(&format!("{t} is not a {what}")),
            None => self.type_error(&format!("not a {what}")),
        }
    }

    /// Calls `callee` with arguments `args`, inline when possible.
    fn call_value(&mut self, callee: Value, this: Value, args: &[Value]) -> JsResult<Flow> {
        if !self.is_callable(&callee) {
            return Err(self.not_callable_error(false));
        }
        if let Value::Object(o) = &callee
            && let ObjectKind::Function(fd) = &self.obj_for_kind(*o).kind
            && runs_inline(&fd.code)
        {
            if matches!(
                fd.code.kind,
                CodeKind::ClassConstructor | CodeKind::DerivedConstructor
            ) {
                return Err(self.type_error("Class constructor cannot be invoked without 'new'"));
            }
            self.push_function_frame(*o, this, ArgSrc::Slice(args), Value::Undefined, false)?;
            return Ok(Flow::Call);
        }
        let v = self.call(&callee, this, args)?;
        self.set_acc(&v);
        Ok(Flow::Next)
    }

    fn construct_value(&mut self, callee: Value, args: ArgSrc<'_>) -> JsResult<Flow> {
        if let Value::Object(o) = &callee
            && let ObjectKind::Function(fd) = &self.obj_for_kind(*o).kind
            && fd.code.is_constructor
            && fd.code.kind != CodeKind::DerivedConstructor
        {
            let o = *o;
            let this = self.ordinary_create_from_constructor(o, |i| i.object_prototype)?;
            self.push_function_frame(o, Value::Object(this), args, Value::Object(o), true)?;
            return Ok(Flow::Call);
        }
        if !self.is_constructor(&callee) {
            return Err(self.not_callable_error(true));
        }
        let v = match args {
            ArgSrc::Slice(a) => self.construct(&callee, a, None),
            ArgSrc::Stack(start, count) => {
                let a = self.regs_to_vec(start, count);
                let v = self.construct(&callee, &a, None);
                self.give_arg_vec(a);
                v
            }
        }?;
        self.set_acc(&v);
        Ok(Flow::Next)
    }

    fn super_call(&mut self, ctor: Value, new_target: Value, args: &[Value]) -> JsResult<Value> {
        if !self.is_constructor(&ctor) {
            return Err(self.type_error("Super constructor is not a constructor"));
        }
        let nt = new_target.as_object();
        self.construct(&ctor, args, nt)
    }

    /// The elements of an array created by the compiler (spread arguments).
    pub(crate) fn array_values(&self, v: &Value) -> Vec<Value> {
        let Value::Object(o) = v else {
            return Vec::new();
        };
        let obj = self.obj(*o);
        let len = match obj.kind {
            ObjectKind::Array { length, .. } => length as usize,
            _ => 0,
        };
        // The compiler's arrays are dense and without holes: read the
        // elements directly when they are.
        if let Some(d) = obj.props.dense()
            && d.len() >= len
            && d[..len].iter().all(|r| !r.is_empty())
        {
            return d[..len].iter().map(|r| self.shapes.prims.val(r)).collect();
        }
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            out.push(
                obj.props
                    .get_data(&self.shapes, &PropertyKey::Index(i as u32))
                    .unwrap_or_default(),
            );
        }
        out
    }

    /// Calls getter `g` (from an inline cache) on `recv`: pushes a frame
    /// for an inline bytecode getter (returns true) or leaves the result
    /// in acc.
    fn call_getter(&mut self, g: Option<ObjRef>, recv: Value) -> JsResult<bool> {
        let Some(g) = g else {
            self.acc = RawValue::Undefined;
            return Ok(false);
        };
        match &self.obj_for_kind(g).kind {
            ObjectKind::Function(fd)
                if runs_inline(&fd.code)
                    && !matches!(
                        fd.code.kind,
                        CodeKind::ClassConstructor | CodeKind::DerivedConstructor
                    ) =>
            {
                if icstats::on() {
                    icstats::count(C::GetterBytecode);
                }
                self.push_function_frame(g, recv, ArgSrc::Slice(&[]), Value::Undefined, false)?;
                return Ok(true);
            }
            ObjectKind::Native(n) if icstats::knobs().native_accessor => {
                // A native getter (a WebIDL attribute, say), called
                // straight from the entry: no dispatch on the callee's
                // kind, no argument vector, no root-stack frame. The
                // receiver stays in its register and the result goes to
                // the accumulator; the getter is kept alive here in case
                // it redefines its own property.
                let (f, realm) = (n.f, n.realm);
                if icstats::on() {
                    icstats::count(C::GetterNativeFast);
                }
                self.roots.push(Value::Object(g));
                let v = self.call_native_rooted(g, f, realm, recv, &[])?;
                self.set_acc(&v);
                return Ok(false);
            }
            k => {
                if icstats::on() {
                    icstats::count(if matches!(k, ObjectKind::Native(_)) {
                        C::GetterNative
                    } else {
                        C::GetterOther
                    });
                }
            }
        }
        let v = self.call(&Value::Object(g), recv, &[])?;
        self.set_acc(&v);
        Ok(false)
    }

    /// Calls setter `s` (from an inline cache) on the receiver in stack
    /// slot `at` with `v`. The accumulator (the value of the assignment)
    /// is left as it is.
    fn call_setter(&mut self, s: ObjRef, at: usize, v: Value) -> JsResult<()> {
        let recv = self.shapes.prims.val(&self.stack[at]);
        if let ObjectKind::Native(n) = &self.obj_for_kind(s).kind
            && icstats::knobs().native_accessor
        {
            // See `call_getter`. The value stays rooted in the
            // accumulator.
            let (f, realm) = (n.f, n.realm);
            if icstats::on() {
                icstats::count(C::SetterNativeFast);
            }
            self.roots.push(Value::Object(s));
            self.call_native_rooted(s, f, realm, recv, std::slice::from_ref(&v))?;
            return Ok(());
        }
        if icstats::on() {
            icstats::count(match &self.obj_for_kind(s).kind {
                ObjectKind::Function(_) => C::SetterBytecode,
                ObjectKind::Native(_) => C::SetterNative,
                _ => C::SetterOther,
            });
        }
        self.call(&Value::Object(s), recv, std::slice::from_ref(&v))?;
        Ok(())
    }

    /// What the site of a `GetNamed`, its polymorphic entries or the
    /// megamorphic cache answer for object receiver `o` (see
    /// [`ic::load_ok`] for `declined`).
    #[inline]
    fn site_load(
        &self,
        fi: usize,
        o: ObjRef,
        name: u32,
        site: &InlineCache,
        declined: bool,
    ) -> Option<LoadHit> {
        let h = site.0[0].get();
        let (ob, guard) = self.recv_view(o);
        let ob = &*ob;
        let mut hit = None;
        if guard == ic::head_shape(h) && ic::load_ok(h, ob, declined) {
            hit = self.ic_load_hit(site, o, ob, h);
            if hit.is_some() && icstats::on() {
                icstats::count(load_counter(ic::head_kind(h)));
            }
        } else if let Some(e) = ic::pic_find(site, guard)
            && ic::load_ok(e, ob, declined)
        {
            hit = self.slot_of(o, ic::head_slot(e)).map(LoadHit::Raw);
            if hit.is_some() && icstats::on() {
                icstats::count(C::LoadPic);
            }
        }
        if hit.is_none()
            && guard != crate::shape::DICT_GUARD
            && let Constant::String(nm) = &self.frames[fi].code.consts[name as usize]
        {
            hit = self.mega_load(site, o, ob, guard, nm, declined);
            if hit.is_some() && icstats::on() {
                icstats::count(C::LoadMega);
            }
        }
        if let Some(hit) = &hit
            && icstats::verify()
        {
            let key = self.key_const(fi, name);
            self.ic_verify_load(o, &key, hit);
        }
        hit
    }

    /// `GetNamed` beyond the monomorphic own-data hit: the site's other
    /// kinds, primitives, the megamorphic cache, then the generic lookup.
    /// The result goes to acc; returns true if a getter frame was pushed.
    #[inline(never)]
    pub(super) fn get_named_miss(
        &mut self,
        fi: usize,
        at: usize,
        name: u32,
        site: &InlineCache,
    ) -> JsResult<bool> {
        let recv = &self.stack[at];
        let hit = if let Some(o) = recv.as_object() {
            if o.is_compact() {
                self.note_compact(fi);
            }
            let h = site.0[0].get();
            let ob = self.obj_for_kind(o);
            // An Array's `length` (always an own data property).
            if ic::head_kind(h) == ic::kind::ARRAY_LENGTH
                && let ObjectKind::Array { length, .. } = ob.kind
            {
                if icstats::on() {
                    icstats::count(C::LoadArrayLength);
                }
                self.acc = RawValue::uint(length);
                return Ok(false);
            }
            let mut hit = self.site_load(fi, o, name, site, false);
            if hit.is_none()
                && let ObjectKind::Host(hd) = &self.obj_for_kind(o).kind
                && let Some(e) = hd.class.exotic
                && ic::recv_class(&self.obj_for_kind(o).kind) == ic::Recv::Override
            {
                // A named getter that comes before the prototype chain:
                // once it has declined the key, the lookup is an ordinary
                // one and the caches apply.
                let key = self.key_const(fi, name);
                if let Some(desc) = (e.get_own)(self, o, &key, false)? {
                    if let Some(v) = desc.value {
                        self.set_acc(&v);
                        return Ok(false);
                    }
                    let recv = self.shapes.prims.val(&self.stack[at]);
                    return self.call_getter(desc.get.as_ref().and_then(Value::as_object), recv);
                }
                hit = self.site_load(fi, o, name, site, true);
            }
            hit
        } else if let Some(n) = self.ic_prim_length_raw(site, *recv) {
            if icstats::on() {
                icstats::count(C::LoadPrim);
            }
            self.acc = n;
            return Ok(false);
        } else {
            let hit = self.ic_prim_load_raw(site, *recv);
            if hit.is_some() && icstats::on() {
                icstats::count(C::LoadPrim);
            }
            if let Some(v) = hit
                && icstats::verify()
            {
                let recv = self.shapes.prims.val(&self.stack[at]);
                let key = self.key_const(fi, name);
                self.ic_verify_prim_load(&recv, &key, v);
            }
            hit.map(LoadHit::Raw)
        };
        match hit {
            Some(LoadHit::Raw(v)) => {
                self.acc = v;
                Ok(false)
            }
            Some(LoadHit::Getter(g)) => {
                let recv = self.shapes.prims.val(&self.stack[at]);
                self.call_getter(g, recv)
            }
            None => {
                let o = self.shapes.prims.val(&self.stack[at]);
                let v = self.get_named_slow(fi, &o, name, site)?;
                self.set_acc(&v);
                Ok(false)
            }
        }
    }

    /// `SetNamed` beyond the monomorphic own-data hit.
    #[inline(never)]
    pub(super) fn set_named_miss(
        &mut self,
        fi: usize,
        at: usize,
        name: u32,
        site: &InlineCache,
    ) -> JsResult<()> {
        let v = self.acc_val();
        if let Some(o) = self.stack[at].as_object() {
            if o.is_compact() {
                self.note_compact(fi);
            }
            let h = site.0[0].get();
            if ic::head_kind(h) == ic::kind::ARRAY_LENGTH && self.array_length_store(o) {
                return Ok(());
            }
            let (ob, guard) = self.recv_view(o);
            let head_ok = guard == ic::head_shape(h) && ic::store_ok(h, &ob);
            let pic = if head_ok {
                None
            } else {
                ic::pic_find(site, guard).filter(|&e| ic::store_ok(e, &ob))
            };
            drop(ob);
            let mut hit = StoreHit::Miss;
            if head_ok {
                if icstats::verify() && ic::head_kind(h) != ic::kind::EMPTY {
                    let key = self.key_const(fi, name);
                    self.ic_verify_store(site, o, &key, h);
                }
                hit = self.ic_store_hit(site, o, h, &v);
                if !matches!(hit, StoreHit::Miss) && icstats::on() {
                    icstats::count(store_counter(ic::head_kind(h)));
                }
            } else if let Some(e) = pic {
                let r = self.shapes.prims.raw_heap(&v);
                if self.obj_set_slot_raw(o, ic::head_slot(e), r) {
                    if icstats::on() {
                        icstats::count(C::StorePic);
                    }
                    return Ok(());
                }
            }
            if matches!(hit, StoreHit::Miss)
                && guard != crate::shape::DICT_GUARD
                && let Constant::String(nm) = &self.frames[fi].code.consts[name as usize]
            {
                let nm = nm.clone();
                hit = self.mega_store(site, o, guard, &nm, &v);
                if !matches!(hit, StoreHit::Miss) && icstats::on() {
                    icstats::count(C::StoreMega);
                }
            }
            match hit {
                StoreHit::Done => return Ok(()),
                StoreHit::Setter(s) => return self.call_setter(s, at, v),
                StoreHit::Miss => {}
            }
        }
        let o = self.shapes.prims.val(&self.stack[at]);
        self.set_named_slow(fi, &o, name, site, v)
    }

    /// `a.length = n` at a site that saw it before (`ARRAY_LENGTH` as a
    /// store kind), for an Array with a writable `length` and dense
    /// elements and a Number in the accumulator that is a valid length:
    /// what `ArraySetLength` does then (dense elements are all
    /// configurable, so a truncation removes every one). False: nothing
    /// done, the generic store decides.
    fn array_length_store(&mut self, o: ObjRef) -> bool {
        let Some(n) = self.acc.as_number() else {
            return false;
        };
        let len = n as u32;
        if f64::from(len) != n {
            return false;
        }
        {
            let ob = self.obj_for_kind(o);
            if !matches!(
                ob.kind,
                ObjectKind::Array {
                    length_writable: true,
                    ..
                }
            ) || ob.props.dense().is_none()
            {
                return false;
            }
        }
        if icstats::on() {
            icstats::count(C::StoreOwn);
        }
        let ob = self.obj_mut(o);
        ob.props.truncate_elements(len);
        if let ObjectKind::Array { length, .. } = &mut ob.kind {
            *length = len;
        }
        true
    }

    fn get_named_slow(
        &mut self,
        fi: usize,
        o: &Value,
        name: u32,
        site: &InlineCache,
    ) -> JsResult<Value> {
        let key = self.key_const(fi, name);
        let v = self.get_v(o, &key)?;
        let scratch = InlineCache::default();
        let filled = match o {
            Value::Object(obj) => self.ic_fill_load(&scratch, *obj, &key),
            _ => {
                self.ic_fill_prim_load(&scratch, o, &key);
                if ic::head_kind(scratch.0[0].get()) == ic::kind::EMPTY {
                    Err(C::LoadWhyPrim)
                } else {
                    Ok(())
                }
            }
        };
        if icstats::on() {
            match filled {
                Ok(()) => icstats::count(C::LoadSlowFilled),
                Err(why) => {
                    icstats::count(C::LoadSlowUncacheable);
                    icstats::slow(why, &key);
                }
            }
        }
        if ic::head_kind(scratch.0[0].get()) != ic::kind::EMPTY {
            ic::install(site, &scratch);
            if let (Value::Object(_), PropertyKey::String(n)) = (o, &key) {
                self.mega_put(n, false, &scratch);
            }
        }
        Ok(v)
    }

    fn set_named_slow(
        &mut self,
        fi: usize,
        o: &Value,
        name: u32,
        site: &InlineCache,
        v: Value,
    ) -> JsResult<()> {
        let key = self.key_const(fi, name);
        let strict = self.frames[fi].code.strict;
        let before = match o {
            Value::Object(obj) => self.obj(*obj).props.shape(),
            _ => None,
        };
        self.shapes.named_store.set(true);
        let r = self.set_v(o, key.clone(), v, strict);
        self.shapes.named_store.set(false);
        r?;
        let scratch = InlineCache::default();
        let filled = match o {
            // The setter (or a proxy trap) may have run anything: the
            // receiver is looked at as it is now.
            Value::Object(obj) if self.is_live_object(*obj) => {
                self.ic_fill_store(&scratch, *obj, &key, before)
            }
            _ => Err(C::StoreWhyPrim),
        };
        if icstats::on() {
            match filled {
                Ok(()) => icstats::count(C::StoreSlowFilled),
                Err(why) => {
                    icstats::count(C::StoreSlowUncacheable);
                    icstats::slow(why, &key);
                }
            }
        }
        if let Value::Object(obj) = o
            && filled.is_err()
            && matches!(&key, PropertyKey::String(n) if n.eq_str("length"))
            && self.is_live_object(*obj)
            && matches!(self.obj_for_kind(*obj).kind, ObjectKind::Array { .. })
        {
            // An Array's `length`: the site remembers that much, and
            // `array_length_store` answers the next ones.
            site.0[0].set(ic::array_length_head());
            return Ok(());
        }
        if let Value::Object(_) = o
            && ic::head_kind(scratch.0[0].get()) != ic::kind::EMPTY
        {
            ic::install(site, &scratch);
            if let PropertyKey::String(n) = &key {
                self.mega_put(n, true, &scratch);
            }
        }
        Ok(())
    }

    fn get_keyed(
        &mut self,
        o: &Value,
        k: &Value,
        site: &oxide_js_bytecode::code::KeyedCache,
    ) -> JsResult<Value> {
        if let (Value::Object(obj), Value::Number(n)) = (o, k)
            && *n >= 0.0
            && n.fract() == 0.0
            && *n < 4294967295.0
        {
            let ob = self.obj(*obj);
            if matches!(ob.kind, ObjectKind::Array { .. } | ObjectKind::Ordinary)
                && let Some(d) = ob.props.dense()
                && let Some(v) = d.get(*n as usize)
                && !v.is_empty()
            {
                return Ok(self.shapes.prims.val(v));
            }
        }
        // `s[i]` inside a primitive string: the one-unit string there.
        if let (Value::String(st), Value::Number(n)) = (o, k) {
            let i = *n as usize;
            if i as f64 == *n
                && *n >= 0.0
                && i < st.len()
                && let Some(&u) = st.units().get(i)
            {
                if icstats::on() {
                    icstats::count(C::KeyedGetIndexString);
                }
                return Ok(Value::String(JsStr::from_unit(u)));
            }
        }
        if o.is_nullish() {
            let ks = match k {
                Value::Symbol(_) => JsStr::from("symbol"),
                _ => self.to_string(k).unwrap_or_else(|_| JsStr::empty()),
            };
            return Err(self.type_error(&format!(
                "Cannot read properties of {} (reading '{}')",
                if o.is_undefined() {
                    "undefined"
                } else {
                    "null"
                },
                ks
            )));
        }
        if let (Value::Object(obj), Value::String(s)) = (o, k) {
            if let Some(r) = self.get_keyed_string(*obj, s, site) {
                return r;
            }
            if icstats::knobs().keyed
                && ic::plain_for_ic(&self.obj_for_kind(*obj).kind)
                && s.as_array_index().is_none()
            {
                return self.get_keyed_recording(*obj, s, site);
            }
        }
        let key = self.to_property_key(k)?;
        if icstats::on() {
            icstats::count(match (&key, o) {
                (PropertyKey::Index(_), Value::Object(r)) => match self.obj_for_kind(*r).kind {
                    ObjectKind::Arguments(_) => C::KeyedGetIndexArguments,
                    ObjectKind::Host(_) => C::KeyedGetIndexHost,
                    _ => C::KeyedGetIndex,
                },
                (PropertyKey::Index(_), Value::String(_)) => C::KeyedGetIndexString,
                (PropertyKey::Index(_), _) => C::KeyedGetIndex,
                (PropertyKey::String(_), _) => C::KeyedGetString,
                (PropertyKey::Symbol(_), _) => C::KeyedGetOther,
            });
        }
        self.get_v(o, &key)
    }

    /// `obj[s]` for the other kinds whose names resolve as at a property
    /// site (functions with their statics, maps, regular expressions...),
    /// after a miss: the resolution is recorded after the lookup, which
    /// creates what is made on demand.
    #[inline(never)]
    fn get_keyed_recording(
        &mut self,
        obj: ObjRef,
        s: &JsStr,
        site: &oxide_js_bytecode::code::KeyedCache,
    ) -> JsResult<Value> {
        if icstats::on() {
            icstats::count(C::KeyedGetString);
        }
        let v = self.get_v(&Value::Object(obj), &PropertyKey::String(s.clone()))?;
        if self.is_live_object(obj) {
            self.keyed_fill(site, obj, s);
        }
        Ok(v)
    }

    /// `o[s]` for a string key that names a property of an ordinary
    /// object or of its prototype chain of ordinary objects, by plain
    /// lookups: no key conversion, no descriptor, no dispatch on exotic
    /// kinds. `None` (nothing done) when the generic `[[Get]]` is needed:
    /// an array index, or an object on the way whose named properties are not ordinary (functions, whose
    /// `prototype`, `caller` and `arguments` are made on demand, proxies,
    /// exotic host objects, ...).
    fn get_keyed_string(
        &mut self,
        obj: ObjRef,
        s: &JsStr,
        site: &oxide_js_bytecode::code::KeyedCache,
    ) -> Option<JsResult<Value>> {
        if !icstats::knobs().keyed {
            return None;
        }
        // An array index is an element. (Other canonical numeric strings,
        // `-0`, `1.5`, are special only to typed arrays, which take the
        // generic path below wherever they are on the chain.)
        if s.as_array_index().is_some() {
            return None;
        }
        // The site's own-property entries and the keyed megamorphic cache
        // (`ic`): no key lookup.
        if !(matches!(self.obj_for_kind(obj).kind, ObjectKind::Array { .. }) && s.eq_str("length"))
            && let Some(hit) = self.keyed_site_load(site, obj, s)
        {
            return Some(self.keyed_hit(obj, s, hit));
        }
        let key = PropertyKey::String(s.clone());
        let mut cur = obj;
        // (A longer chain is the generic path's to report.)
        for _ in 0..64 {
            let ob = self.obj(cur);
            match &ob.kind {
                ObjectKind::Ordinary | ObjectKind::Error(_) | ObjectKind::Arguments(_) => {}
                ObjectKind::Array { .. } if !s.eq_str("length") => {}
                ObjectKind::Host(h) if h.class.exotic.is_none() => {}
                _ => return None,
            }
            if let Some((_, slot)) = ob.props.get_named_raw(&self.shapes, &key) {
                if icstats::on() {
                    icstats::count(C::KeyedGetStringFast);
                }
                // Cache the resolution before a getter can change anything.
                self.keyed_fill(site, obj, s);
                return Some(match slot {
                    crate::shape::RawSlot::Data(v) => Ok(self.shapes.prims.val(&v)),
                    crate::shape::RawSlot::Accessor(p) => match p.getter() {
                        Some(g) => self.call(&Value::Object(g), Value::Object(obj), &[]),
                        None => Ok(Value::Undefined),
                    },
                });
            }
            match ob.proto {
                Some(p) => cur = p,
                None => {
                    if icstats::on() {
                        icstats::count(C::KeyedGetStringFast);
                    }
                    self.keyed_fill(site, obj, s);
                    return Some(Ok(Value::Undefined));
                }
            }
        }
        None
    }

    /// The value of `obj[s]` from cache hit `hit`.
    fn keyed_hit(&mut self, obj: ObjRef, s: &JsStr, hit: LoadHit) -> JsResult<Value> {
        if icstats::verify() {
            self.ic_verify_load(obj, &PropertyKey::String(s.clone()), &hit);
        }
        match hit {
            LoadHit::Raw(v) => Ok(self.shapes.prims.val(&v)),
            LoadHit::Getter(Some(g)) => self.call(&Value::Object(g), Value::Object(obj), &[]),
            LoadHit::Getter(None) => Ok(Value::Undefined),
        }
    }

    /// `[[Set]]` of index `i` on Array `o` where it creates an element in
    /// the dense storage: a hole below the dense end, or the element at
    /// the dense end (below `length`, as in arrays made by `new Array(n)`,
    /// or at `length`, growing it). True if done; false when anything
    /// could observe the difference: a non-extensible array, a read-only
    /// `length`, or a prototype that is exotic or has elements of its own
    /// (an inherited index could be a setter or read-only).
    fn array_store_grow(&mut self, o: ObjRef, i: u32, v: &Value) -> bool {
        let ob = self.obj(o);
        let ObjectKind::Array {
            length,
            length_writable,
        } = ob.kind
        else {
            return false;
        };
        let Some(d) = ob.props.dense() else {
            return false;
        };
        let at = i as usize;
        let fill = at < d.len() && matches!(d[at], RawValue::Empty);
        let append = at == d.len() && (i < length || (i == length && length_writable));
        if !ob.extensible || !(fill || append) || i >= u32::MAX - 1 {
            return false;
        }
        let mut p = ob.proto;
        while let Some(po) = p {
            let pob = self.obj(po);
            if !matches!(pob.kind, ObjectKind::Ordinary | ObjectKind::Array { .. })
                || !pob.props.dense().is_some_and(|d| d.is_empty())
            {
                return false;
            }
            p = pob.proto;
        }
        let r = self.shapes.prims.raw_heap(v);
        let ob = self.obj_mut_storing(o, v);
        let Some(d) = ob.props.dense_mut() else {
            return false;
        };
        if fill {
            d[at] = r;
        } else {
            d.push(r);
            if let ObjectKind::Array { length, .. } = &mut ob.kind
                && i >= *length
            {
                *length = i + 1;
            }
        }
        true
    }

    fn set_keyed(&mut self, o: &Value, k: &Value, v: Value, strict: bool) -> JsResult<()> {
        if let (Value::Object(obj), Value::Number(n)) = (o, k)
            && *n >= 0.0
            && n.fract() == 0.0
            && *n < 4294967295.0
        {
            let i = *n as u32;
            let obj = *obj;
            let r = self.shapes.prims.raw_heap(&v);
            let ob = self.obj_mut_storing(obj, &v);
            if let ObjectKind::Array { length, .. } = ob.kind
                && i < length
                && ob.extensible
                && let Some(d) = ob.props.dense_mut()
                && let Some(slot) = d.get_mut(i as usize)
                && !slot.is_empty()
            {
                *slot = r;
                return Ok(());
            }
            if self.array_store_grow(obj, i, &v) {
                return Ok(());
            }
        }
        if o.is_nullish() {
            return Err(self.type_error(&format!(
                "Cannot set properties of {}",
                if o.is_undefined() {
                    "undefined"
                } else {
                    "null"
                }
            )));
        }
        if let (Value::Object(obj), Value::String(s)) = (o, k)
            && icstats::knobs().keyed
            && let Some(r) = self.set_keyed_string(*obj, s, &v, strict)
        {
            return r;
        }
        let key = self.to_property_key(k)?;
        if icstats::on() {
            icstats::count(match &key {
                PropertyKey::Index(_) => C::KeyedSetIndex,
                PropertyKey::String(_) => C::KeyedSetString,
                PropertyKey::Symbol(_) => C::KeyedSetOther,
            });
        }
        self.set_v(o, key, v, strict)
    }

    /// `o[s] = v` for a string key that is not an array index, through the
    /// megamorphic cache's store entries (the ones `SetNamed` uses: a
    /// string key is a property name), which the generic store fills
    /// after a miss. `None` (nothing done): an array index, an Array's
    /// `length`, or a receiver no cache entry can describe.
    /// `o[key] = v` for compiled code (`h_set_keyed_str`) when the
    /// megamorphic cache's store entries answer it (see
    /// `Vm::set_keyed_string`): an own data property written or a cached
    /// transition. False (nothing done) for anything else, including a
    /// setter. Runs no JavaScript and does not collect.
    pub fn jit_keyed_string_store(&mut self, recv: RawValue, key: RawValue, v: RawValue) -> bool {
        let (Some(obj), Raw::String(p)) = (recv.as_object(), key.unpack()) else {
            return false;
        };
        if !icstats::knobs().keyed {
            return false;
        }
        let s = self.shapes.prims.str(p);
        if s.as_array_index().is_some()
            || (s.len() == 6
                && s.eq_str("length")
                && matches!(self.obj_for_kind(obj).kind, ObjectKind::Array { .. }))
        {
            return false;
        }
        let s = s.clone();
        let guard = self.recv_view(obj).1;
        if guard & crate::shape::DICT_GUARD != 0 {
            // An own writable data property of an ordinary object (a map
            // of many keys).
            let ob = self.obj(obj);
            let key = crate::value::PropertyKey::String(s.clone());
            if matches!(ob.kind, ObjectKind::Ordinary)
                && let Some(i) = ob.props.dict_find(&key)
            {
                let v = self.shapes.prims.val(&v);
                let r = self.shapes.prims.raw_heap(&v);
                if self.obj_mut_storing(obj, &v).props.dict_set_writable(i, r) {
                    return true;
                }
            }
        }
        if guard == crate::shape::DICT_GUARD {
            return false;
        }
        let scratch = InlineCache::default();
        let v = self.shapes.prims.val(&v);
        let done = matches!(
            self.mega_store(&scratch, obj, guard, &s, &v),
            StoreHit::Done
        );
        if done && icstats::on() {
            icstats::count(C::KeyedSetMegaJit);
        }
        done
    }

    fn set_keyed_string(
        &mut self,
        obj: ObjRef,
        s: &JsStr,
        v: &Value,
        strict: bool,
    ) -> Option<JsResult<()>> {
        if s.as_array_index().is_some()
            || (s.len() == 6
                && s.eq_str("length")
                && matches!(self.obj_for_kind(obj).kind, ObjectKind::Array { .. }))
        {
            return None;
        }
        let guard = self.recv_view(obj).1;
        if guard == crate::shape::DICT_GUARD {
            return None;
        }
        let scratch = InlineCache::default();
        if let StoreHit::Done = self.mega_store(&scratch, obj, guard, s, v) {
            if icstats::on() {
                icstats::count(C::KeyedSetMega);
            }
            return Some(Ok(()));
        }
        // The generic store, then its resolution recorded (as
        // `set_named_slow`).
        let key = PropertyKey::String(s.clone());
        let before = self.obj(obj).props.shape();
        let o = Value::Object(obj);
        if let Err(e) = self.set_v(&o, key.clone(), v.clone(), strict) {
            return Some(Err(e));
        }
        if icstats::on() {
            icstats::count(C::KeyedSetString);
        }
        if self.is_live_object(obj)
            && self.ic_fill_store(&scratch, obj, &key, before).is_ok()
            && ic::head_kind(scratch.0[0].get()) != ic::kind::EMPTY
        {
            self.mega_put(s, true, &scratch);
        }
        Some(Ok(()))
    }
}

/// Records [`JitInfo::SEEN_NON_NUMBER`] for the operator instruction at `pc`
/// if an operand is not a Number (the optimizing JIT then does not
/// speculate on its operands).
#[inline]
pub(crate) fn note_non_number(code: &CodeBlock, pc: usize, l: &Value, r: &Value) {
    if !matches!(l, Value::Number(_)) || !matches!(r, Value::Number(_)) {
        code.jit.note(pc, JitInfo::SEEN | JitInfo::SEEN_NON_NUMBER);
    }
}

impl Vm {
    /// String ⊕ String / Number for the operators that need no conversion
    /// that could run JavaScript or throw: `+` (concatenation), the
    /// equality operators and relational comparisons of two strings.
    /// `None` for anything else (the generic path decodes the operands).
    /// Reads the operands in the primitive table without cloning them.
    #[inline]
    pub(crate) fn string_binary(
        &mut self,
        op: BinOp,
        l: RawValue,
        r: RawValue,
    ) -> Option<RawValue> {
        if !l.is_string() && !r.is_string() {
            return None;
        }
        match op {
            BinOp::Add => {
                let (ln, rn);
                let a = match l.unpack() {
                    Raw::String(p) => self.shapes.prims.str(p),
                    Raw::Number(n) => {
                        ln = crate::conv::number_to_jsstr(n);
                        &ln
                    }
                    _ => return None,
                };
                let b = match r.unpack() {
                    Raw::String(p) => self.shapes.prims.str(p),
                    Raw::Number(n) => {
                        rn = crate::conv::number_to_jsstr(n);
                        &rn
                    }
                    _ => return None,
                };
                if a.len() + b.len() > crate::MAX_STRING_LEN {
                    return None;
                }
                let s = a.concat(b);
                Some(RawValue::String(self.shapes.prims.string_owned(s)))
            }
            BinOp::StrictEq | BinOp::StrictNotEq | BinOp::Eq | BinOp::NotEq => {
                let (Raw::String(x), Raw::String(y)) = (l.unpack(), r.unpack()) else {
                    // Strict equality of a string and anything else.
                    return matches!(op, BinOp::StrictEq | BinOp::StrictNotEq)
                        .then_some(RawValue::Bool(op == BinOp::StrictNotEq));
                };
                let eq = x == y || self.shapes.prims.str(x) == self.shapes.prims.str(y);
                Some(RawValue::Bool(
                    eq == matches!(op, BinOp::StrictEq | BinOp::Eq),
                ))
            }
            BinOp::Lt | BinOp::Gt | BinOp::LtEq | BinOp::GtEq => {
                let (Raw::String(x), Raw::String(y)) = (l.unpack(), r.unpack()) else {
                    return None;
                };
                let o = self
                    .shapes
                    .prims
                    .str(x)
                    .units()
                    .cmp(self.shapes.prims.str(y).units());
                Some(RawValue::Bool(match op {
                    BinOp::Lt => o.is_lt(),
                    BinOp::Gt => o.is_gt(),
                    BinOp::LtEq => o.is_le(),
                    _ => o.is_ge(),
                }))
            }
            _ => None,
        }
    }
}

/// A unary operator on an int32 where the result needs no double (`None`
/// on overflow, for -0 and for the operators left to the double path).
#[inline(always)]
fn int_unary(op: UnOp, a: i32) -> Option<RawValue> {
    Some(match op {
        UnOp::Inc => RawValue::Int32(a.checked_add(1)?),
        UnOp::Dec => RawValue::Int32(a.checked_sub(1)?),
        // -0 and -i32::MIN are not int32s.
        UnOp::Neg if a != 0 => RawValue::Int32(a.checked_neg()?),
        UnOp::BitNot => RawValue::Int32(!a),
        UnOp::Plus | UnOp::ToNumeric | UnOp::ToPropertyKey => RawValue::Int32(a),
        _ => return None,
    })
}

/// Number ⊕ Number on raw operands (int32 words or doubles): two int32
/// words take integer arithmetic where the result is an int32 (not -0),
/// anything else [`number_binary`]. `None` if an operand is not a Number
/// or for the operators that need more than the numeric values.
#[inline(always)]
fn raw_binary(op: BinOp, l: RawValue, r: RawValue) -> Option<RawValue> {
    if let (Some(a), Some(b)) = (l.as_int32(), r.as_int32())
        && let Some(v) = int_binary(op, a, b)
    {
        return Some(v);
    }
    number_binary(op, l.as_number()?, r.as_number()?)
}

/// int32 ⊕ int32 where the result needs no double: `None` on overflow, for
/// a -0 result and for the operators left to [`number_binary`].
#[inline(always)]
fn int_binary(op: BinOp, a: i32, b: i32) -> Option<RawValue> {
    Some(match op {
        BinOp::Add => RawValue::Int32(a.checked_add(b)?),
        BinOp::Sub => RawValue::Int32(a.checked_sub(b)?),
        BinOp::Mul => {
            let p = a.checked_mul(b)?;
            // 0 with a negative operand is -0.
            if p == 0 && (a | b) < 0 {
                return None;
            }
            RawValue::Int32(p)
        }
        // A non-negative dividend: no -0, no overflow.
        BinOp::Rem if a >= 0 && b > 0 => RawValue::Int32(a % b),
        BinOp::Lt => RawValue::Bool(a < b),
        BinOp::Gt => RawValue::Bool(a > b),
        BinOp::LtEq => RawValue::Bool(a <= b),
        BinOp::GtEq => RawValue::Bool(a >= b),
        BinOp::StrictEq | BinOp::Eq => RawValue::Bool(a == b),
        BinOp::StrictNotEq | BinOp::NotEq => RawValue::Bool(a != b),
        BinOp::BitAnd => RawValue::Int32(a & b),
        BinOp::BitOr => RawValue::Int32(a | b),
        BinOp::BitXor => RawValue::Int32(a ^ b),
        BinOp::Shl => RawValue::Int32(a.wrapping_shl(b as u32 & 31)),
        BinOp::Shr => RawValue::Int32(a >> (b as u32 & 31)),
        BinOp::UShr => RawValue::uint((a as u32) >> (b as u32 & 31)),
        _ => return None,
    })
}

/// Number ⊕ Number for the operators that need no conversion beyond the
/// numeric values (`None` for the others). Arithmetic gives doubles, the
/// bitwise operators int32 words ([`RawValue::int`]).
#[inline(always)]
fn number_binary(op: BinOp, x: f64, y: f64) -> Option<RawValue> {
    use crate::conv::{f64_to_int32, f64_to_uint32};
    Some(match op {
        BinOp::Add => RawValue::Number(x + y),
        BinOp::Sub => RawValue::Number(x - y),
        BinOp::Mul => RawValue::Number(x * y),
        BinOp::Div => RawValue::Number(x / y),
        BinOp::Rem => RawValue::Number(crate::conv::js_rem(x, y)),
        BinOp::Lt => RawValue::Bool(x < y),
        BinOp::Gt => RawValue::Bool(x > y),
        BinOp::LtEq => RawValue::Bool(x <= y),
        BinOp::GtEq => RawValue::Bool(x >= y),
        BinOp::StrictEq | BinOp::Eq => RawValue::Bool(x == y),
        BinOp::StrictNotEq | BinOp::NotEq => RawValue::Bool(x != y),
        BinOp::BitAnd => RawValue::int(f64_to_int32(x) & f64_to_int32(y)),
        BinOp::BitOr => RawValue::int(f64_to_int32(x) | f64_to_int32(y)),
        BinOp::BitXor => RawValue::int(f64_to_int32(x) ^ f64_to_int32(y)),
        BinOp::Shl => RawValue::int(f64_to_int32(x).wrapping_shl(f64_to_uint32(y) & 31)),
        BinOp::Shr => RawValue::int(f64_to_int32(x) >> (f64_to_uint32(y) & 31)),
        BinOp::UShr => RawValue::uint(f64_to_uint32(x) >> (f64_to_uint32(y) & 31)),
        BinOp::Exp | BinOp::InstanceOf | BinOp::In => return None,
    })
}
