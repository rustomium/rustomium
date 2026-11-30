//! Generic instruction execution for compiled code ([`Vm::jit_exec`]).
//!
//! Compiled code executes simple instructions inline and calls back here
//! for everything else: one instruction of the top frame, with the same
//! semantics (and the same inline-cache fast paths) as the interpreter
//! loop.

use oxide_js_bytecode::code::{BinOp, InlineCache, Insn};

use super::{Flow, Outcome, number_binary};
use crate::ic;
use oxide_js_bytecode::code::CodeKind;

use crate::jit::{ENTER_BASE, EXIT_FRAMES, EXIT_THROW, JitCallOp, RETURN_BIT};
use crate::object::ObjectKind;
use crate::value::Value;
use crate::vm::{JsResult, Vm};

/// Native stack (bytes above the VM's base) that direct calls between
/// compiled functions may use before falling back to the interpreter.
pub(crate) const DIRECT_CALL_STACK: usize = 512 * 1024;

impl Vm {
    /// Executes instruction `pc` of the top frame for compiled code.
    /// Returns the pc of the next instruction (`pc + 1` unless it jumped),
    /// [`ENTER_BASE`] minus a function index or [`EXIT_FRAMES`] if it
    /// pushed a frame (a call, see `jit_callee`), or [`EXIT_THROW`] if it
    /// threw (the frame's pc is then past the instruction, as in the
    /// interpreter, so the exception unwinds from it).
    pub fn jit_exec(&mut self, pc: u32) -> i64 {
        let fi = self.frames.len() - 1;
        let rb = self.frames[fi].regs;
        let pc = pc as usize;
        let Some(&insn) = self.frames[fi].code.insns.get(pc) else {
            let e = self.type_error("internal error: JIT pc out of range");
            return self.jit_throw(e);
        };
        self.frames[fi].pc = pc + 1;
        match self.jit_exec_insn(fi, rb, insn) {
            Ok(Flow::Next) => self.frames[fi].pc as i64,
            Ok(Flow::Call) => self.jit_callee(),
            Ok(Flow::Yield(..) | Flow::Await(_) | Flow::GeneratorStart) => {
                // Compiled code leaves at suspensions instead.
                let e = self.type_error("internal error: suspension in compiled code");
                self.jit_throw(e)
            }
            Err(e) => {
                self.jit_pending = Some(e);
                EXIT_THROW
            }
        }
    }

    /// Operator feedback for the instruction frame `fi` is executing (its
    /// pc is already past it), see [`super::note_non_number`].
    fn note_operands(&self, fi: usize, l: &Value, r: &Value) {
        let f = &self.frames[fi];
        super::note_non_number(&f.code, f.pc.wrapping_sub(1), l, r);
    }

    /// The code block of the top frame (for a JIT tiering it up).
    pub fn jit_top_code(&self) -> Option<std::rc::Rc<oxide_js_bytecode::code::CodeBlock>> {
        self.frames.last().map(|f| f.code.clone())
    }

    fn jit_exec_insn(&mut self, fi: usize, rb: usize, insn: Insn) -> JsResult<Flow> {
        match insn {
            Insn::LdaUndefined => self.acc = Value::Undefined,
            Insn::LdaNull => self.acc = Value::Null,
            Insn::LdaTrue => self.acc = Value::Bool(true),
            Insn::LdaFalse => self.acc = Value::Bool(false),
            Insn::LdaHole => self.acc = Value::Empty,
            Insn::LdaInt(i) => self.acc = Value::Number(f64::from(i)),
            Insn::LdaConst(i) => {
                let v = self.load_const(fi, i);
                self.acc = v;
            }
            Insn::Ldar(r) => self.acc = self.stack[rb + r as usize].clone(),
            Insn::Star(r) => self.stack[rb + r as usize] = self.acc.clone(),
            Insn::Mov { src, dst } => {
                let v = self.stack[rb + src as usize].clone();
                self.stack[rb + dst as usize] = v;
            }
            Insn::LdaArg(i) => {
                let f = &self.frames[fi];
                self.acc = if i < f.argc {
                    self.stack[f.base + i as usize].clone()
                } else {
                    Value::Undefined
                };
            }
            Insn::LdaThisArg => self.acc = self.frames[fi].this.clone(),
            Insn::LdaEnv { depth, slot } => {
                let e = self.env_at(fi, depth);
                self.acc = self.env_slot_get(e, slot);
            }
            Insn::StaEnv { depth, slot } => {
                let e = self.env_at(fi, depth);
                let v = self.acc.clone();
                self.env_slot_set(e, slot, v);
            }
            Insn::Jump(t) => self.frames[fi].pc = t as usize,
            Insn::JumpIfTrue(t) => {
                if self.truthy(&self.acc) {
                    self.frames[fi].pc = t as usize;
                }
            }
            Insn::JumpIfFalse(t) => {
                if !self.truthy(&self.acc) {
                    self.frames[fi].pc = t as usize;
                }
            }
            Insn::JumpIfNullish(t) => {
                if self.acc.is_nullish() {
                    self.frames[fi].pc = t as usize;
                }
            }
            Insn::JumpIfNotNullish(t) => {
                if !self.acc.is_nullish() {
                    self.frames[fi].pc = t as usize;
                }
            }
            Insn::JumpIfUndefined(t) => {
                if self.acc.is_undefined() {
                    self.frames[fi].pc = t as usize;
                }
            }
            Insn::JumpIfNotUndefined(t) => {
                if !self.acc.is_undefined() {
                    self.frames[fi].pc = t as usize;
                }
            }
            Insn::JumpIfIntEq { reg, value, target } => {
                if matches!(self.stack[rb + reg as usize], Value::Number(n) if n == f64::from(value))
                {
                    self.frames[fi].pc = target as usize;
                }
            }
            Insn::Binary { op, lhs } => {
                let l = self.stack[rb + lhs as usize].clone();
                let r = self.acc.clone();
                self.note_operands(fi, &l, &r);
                self.acc = self.jit_binary(op, &l, &r)?;
            }
            Insn::BinaryReg { op, lhs, rhs } => {
                let l = self.stack[rb + lhs as usize].clone();
                let r = self.stack[rb + rhs as usize].clone();
                self.note_operands(fi, &l, &r);
                self.acc = self.jit_binary(op, &l, &r)?;
            }
            Insn::BinaryInt { op, lhs, imm } => {
                let l = self.stack[rb + lhs as usize].clone();
                self.note_operands(fi, &l, &Value::Number(0.0));
                self.acc = self.jit_binary(op, &l, &Value::Number(f64::from(imm)))?;
            }
            Insn::Unary(op) => {
                let v = self.acc.clone();
                self.note_operands(fi, &v, &Value::Number(0.0));
                let r = self.unary_op(op, &v)?;
                self.acc = r;
            }
            Insn::GetNamed { obj, name, ic } => {
                let code = self.frames[fi].code.clone();
                return self.jit_get_named_in(fi, rb, obj, name, &code.ics[ic as usize]);
            }
            Insn::SetNamed { obj, name, ic } => {
                let code = self.frames[fi].code.clone();
                return self.jit_set_named_in(fi, rb, obj, name, &code.ics[ic as usize]);
            }
            Insn::LdaGlobal { name, ic } => {
                let code = self.frames[fi].code.clone();
                return self.jit_lda_global_in(fi, name, &code.ics[ic as usize]);
            }
            Insn::StaGlobal { name, ic } => {
                let code = self.frames[fi].code.clone();
                return self.jit_sta_global_in(fi, name, &code.ics[ic as usize]);
            }
            // Object literals (no detour through `step`).
            Insn::CreateObject => {
                let o = self.new_object();
                self.acc = Value::Object(o);
            }
            Insn::DefineNamed { obj, ic, .. } => {
                if let Value::Object(o) = self.stack[rb + obj as usize] {
                    let code = self.frames[fi].code.clone();
                    let v = self.acc.clone();
                    if self.ic_define(&code.ics[ic as usize], o, &v) {
                        return Ok(Flow::Next);
                    }
                }
                return self.step(fi, rb, insn);
            }
            Insn::GetKeyed { obj } => return self.jit_get_keyed_in(rb, obj),
            Insn::SetKeyed { obj, key } => return self.jit_set_keyed_in(fi, rb, obj, key),
            Insn::Call {
                callee,
                this,
                args,
                argc,
            } => {
                if self.op_call(rb, callee, this, args, argc)? {
                    return Ok(Flow::Call);
                }
            }
            Insn::Return | Insn::GeneratorStart | Insn::Yield | Insn::YieldRaw | Insn::Await => {
                // Compiled code leaves to the interpreter for these.
                return Err(self.type_error("internal error: instruction not supported by the JIT"));
            }
            other => return self.step(fi, rb, other),
        }
        Ok(Flow::Next)
    }

    /// `Call` at `pc` of the top frame, for compiled code: like
    /// [`Vm::jit_exec`] (a compiled callee is run directly by the backend,
    /// see [`ENTER_BASE`]).
    pub fn jit_call(&mut self, pc: u32) -> i64 {
        let fi = self.frames.len() - 1;
        let rb = self.frames[fi].regs;
        let Some(&Insn::Call {
            callee,
            this,
            args,
            argc,
        }) = self.frames[fi].code.insns.get(pc as usize)
        else {
            return self.jit_exec(pc);
        };
        self.frames[fi].pc = pc as usize + 1;
        match self.op_call(rb, callee, this, args, argc) {
            Ok(false) => i64::from(pc) + 1,
            Ok(true) => self.jit_callee(),
            Err(e) => self.jit_throw(e),
        }
    }

    /// `Call` for compiled code, with the operands of the instruction
    /// (see [`JitCallOp`]). A callee the running backend compiled gets a
    /// lean frame push (no instruction decoding, no state checks beyond
    /// the code block's JIT state) and [`ENTER_BASE`] minus its function
    /// index is returned: the backend runs its code directly and finishes
    /// the call with [`Vm::jit_pop_return`] (or [`Vm::jit_return`]). Every
    /// other callee takes the generic path of [`Vm::jit_call`].
    pub fn jit_call_op(&mut self, op: &JitCallOp) -> i64 {
        let fi = self.frames.len() - 1;
        let rb = self.frames[fi].regs;
        self.frames[fi].pc = op.pc as usize + 1;
        if let Some(r) = self.jit_push_compiled(rb, op) {
            return r;
        }
        match self.op_call(rb, op.callee, op.this, op.args, op.argc) {
            Ok(false) => i64::from(op.pc) + 1,
            Ok(true) => self.jit_callee(),
            Err(e) => self.jit_throw(e),
        }
    }

    /// The fast path of [`Vm::jit_call_op`]: pushes the frame of a callee
    /// compiled by the running backend and returns its exit code, or
    /// `None` (nothing done) when anything is unusual: not such a callee, a
    /// lazily compiled or class constructor one, a sloppy callee with a
    /// primitive `this`, the frame or native stack limits.
    #[inline]
    fn jit_push_compiled(&mut self, rb: usize, op: &JitCallOp) -> Option<i64> {
        let Value::Object(o) = self.stack[rb + op.callee as usize] else {
            return None;
        };
        let ObjectKind::Function(fd) = &self.obj(o).kind else {
            return None;
        };
        let code = &fd.code;
        let state = code.jit.state.get();
        if state == 0
            || (state >> 32) as u32 != self.jit_running
            || code.lazy.is_some()
            || code.is_generator
            || code.is_async
            || matches!(
                code.kind,
                CodeKind::ClassConstructor | CodeKind::DerivedConstructor
            )
            || self.frames.len() >= self.max_frames
        {
            return None;
        }
        // Native recursion is bounded (see `jit_callee`).
        let budget = (self.stack_limit / 4).min(DIRECT_CALL_STACK);
        if crate::vm::stack_position().abs_diff(self.stack_base) > budget {
            return None;
        }
        // OrdinaryCallBindThis without conversions.
        let this = match &self.stack[rb + op.this as usize] {
            t if code.kind == CodeKind::Arrow || code.strict => t.clone(),
            Value::Object(t) => Value::Object(*t),
            Value::Undefined | Value::Null => {
                Value::Object(self.realms[fd.realm as usize].global_this)
            }
            _ => return None,
        };
        self.jit_push_frame(rb, op, o, this);
        // Recursion without loops never reaches a back-edge safepoint: check
        // the budget at calls too.
        if self.jit_budget <= 0
            && let Err(e) = self.jit_charge()
        {
            return Some(self.jit_throw(e));
        }
        Some(ENTER_BASE - i64::from(state as u32))
    }

    /// Pushes the frame of a call of bytecode function `o` (the value of
    /// `op.callee`) with the bound `this`, as a call does.
    #[inline]
    fn jit_push_frame(&mut self, rb: usize, op: &JitCallOp, o: crate::value::ObjRef, this: Value) {
        let ObjectKind::Function(fd) = &self.obj(o).kind else {
            return;
        };
        let code = fd.code.clone();
        let (env, realm, sm) = (fd.env, fd.realm, fd.script_or_module);
        let num_regs = code.num_regs as usize;
        let argc = op.argc as usize;
        let start = rb + op.args as usize;
        let base = self.stack.len();
        self.stack.reserve(argc + num_regs);
        self.stack.extend_from_within(start..start + argc);
        let regs = base + argc;
        self.stack.resize(regs + num_regs, Value::Undefined);
        self.realm = realm;
        self.frames.push(super::ActiveFrame {
            code,
            pc: 0,
            base,
            argc: op.argc,
            regs,
            env,
            env_depth: 0,
            this,
            new_target: Value::Undefined,
            func: Some(o),
            realm,
            construct: false,
            resume_return: false,
            script_or_module: sm,
        });
    }

    /// `Array.prototype.push(v)` with `this` for optimized code, when it is
    /// a plain append: `this` is an extensible Array with dense elements
    /// (no holes past them) and a writable `length`, and nothing on its
    /// prototype chain can have indexed properties. Returns the new length,
    /// or -1 (nothing done: the call runs as a call).
    pub fn jit_array_push(&mut self, this: &Value, v: &Value) -> i64 {
        let Value::Object(o) = *this else {
            return -1;
        };
        let mut cur = self.obj(o).proto;
        let mut depth = 0;
        while let Some(c) = cur {
            depth += 1;
            let ob = self.obj(c);
            if depth > 100
                || !matches!(ob.kind, ObjectKind::Ordinary | ObjectKind::Array { .. })
                || !ob.props.dense().is_some_and(Vec::is_empty)
            {
                return -1;
            }
            cur = ob.proto;
        }
        let ob = self.obj(o);
        let ObjectKind::Array {
            length,
            length_writable: true,
        } = ob.kind
        else {
            return -1;
        };
        if !ob.extensible
            || length >= i32::MAX as u32
            || ob.props.dense().is_none_or(|d| d.len() != length as usize)
        {
            return -1;
        }
        let ob = self.obj_mut_storing(o, v);
        let Some(d) = ob.props.dense_mut() else {
            return -1;
        };
        d.push(v.clone());
        let n = d.len() as u32;
        if let ObjectKind::Array { length, .. } = &mut ob.kind {
            *length = n;
        }
        i64::from(n)
    }

    /// Materializes the frame of a call that optimized code ran inline
    /// (the callee's body was compiled into the caller's code) and that
    /// must continue in the interpreter: pushes the frame of the call at
    /// `op` of the top frame (whose callee compiled code checked: a plain
    /// bytecode function, `this` binding without conversion, frame and
    /// native stack limits) and sets the callee's registers that alias the
    /// call's values: `aliases` holds pairs `(register, what)`, `what` 0 for
    /// `this`, 1 for the function, `2 + i` for argument `i`. Returns the
    /// number of frames (the callee's frame is the top one), or a negative
    /// exit code.
    pub fn jit_push_inlined(&mut self, op: &JitCallOp, aliases: &[u32]) -> i64 {
        let fi = self.frames.len() - 1;
        let rb = self.frames[fi].regs;
        let callee = self.stack[rb + op.callee as usize].clone();
        let Value::Object(o) = callee else {
            let e = self.type_error("internal error: inlined callee is not a function");
            return self.jit_throw(e);
        };
        let ObjectKind::Function(fd) = &self.obj(o).kind else {
            let e = self.type_error("internal error: inlined callee is not a function");
            return self.jit_throw(e);
        };
        let this = match &self.stack[rb + op.this as usize] {
            t if fd.code.kind == CodeKind::Arrow || fd.code.strict => t.clone(),
            Value::Object(t) => Value::Object(*t),
            Value::Undefined | Value::Null => {
                Value::Object(self.realms[fd.realm as usize].global_this)
            }
            t => t.clone(),
        };
        self.frames[fi].pc = op.pc as usize + 1;
        self.jit_push_frame(rb, op, o, this);
        let top = &self.frames[self.frames.len() - 1];
        let (regs, base, argc) = (top.regs, top.base, top.argc);
        let this = top.this.clone();
        for p in aliases.as_chunks::<2>().0 {
            let v = match p[1] {
                0 => this.clone(),
                1 => Value::Object(o),
                i if i - 2 < argc => self.stack[base + (i - 2) as usize].clone(),
                _ => Value::Undefined,
            };
            self.stack[regs + p[0] as usize] = v;
        }
        self.frames.len() as i64
    }

    /// Finishes a direct call whose callee's compiled code returned (exit
    /// code with [`RETURN_BIT`]): pops the callee's frame (the top one) and
    /// leaves the result in the accumulator.
    pub fn jit_pop_return(&mut self) {
        let v = std::mem::take(&mut self.acc);
        let Some(f) = self.frames.pop() else {
            return;
        };
        self.stack.truncate(f.base);
        self.acc = if f.construct && !v.is_object() {
            f.this
        } else {
            v
        };
        if let Some(caller) = self.frames.last() {
            self.realm = caller.realm;
        }
    }

    /// Runs the top frame (just pushed by a call of compiled code whose
    /// callee's machine code is not ready) in a nested interpreter loop;
    /// see `jit_interpret_nested`.
    pub fn jit_run_top_nested(&mut self) -> i64 {
        self.jit_interpret_nested(self.frames.len() - 1)
    }

    /// After an instruction of compiled code pushed a frame (a call): asks
    /// the backend to run the callee's compiled code directly, nested in
    /// the caller's native call ([`ENTER_BASE`] minus the function index),
    /// or returns [`EXIT_FRAMES`] (the interpreter continues with the
    /// callee) when the callee is not compiled (yet), the native stack is
    /// deep or another backend is running.
    fn jit_callee(&mut self) -> i64 {
        // Native recursion is bounded (independently of the thread's stack
        // size, which the VM does not know): deep call chains continue
        // through the interpreter loop, which does not recurse.
        let budget = (self.stack_limit / 4).min(DIRECT_CALL_STACK);
        if crate::vm::stack_position().abs_diff(self.stack_base) > budget {
            return EXIT_FRAMES;
        }
        let Some(top) = self.frames.last() else {
            return EXIT_FRAMES;
        };
        // Compiled by the running backend (the common case), without
        // touching reference counts; otherwise count the call and maybe
        // compile.
        let state = top.code.jit.state.get();
        let f = if state != 0 && (state >> 32) as u32 == self.jit_running {
            let f = state as u32;
            let ready = match &self.jit {
                Some(b) => Self::jit_ready(b, &top.code, f),
                None => false,
            };
            if !ready {
                return self.jit_interpret_nested(self.frames.len() - 1);
            }
            f
        } else {
            let code = top.code.clone();
            match self.jit_function(&code, true) {
                Some((backend, f)) if backend.id() == self.jit_running => f,
                Some(_) => return EXIT_FRAMES,
                None => return self.jit_interpret_nested(self.frames.len() - 1),
            }
        };
        // Recursion without loops never reaches a back-edge safepoint: check
        // the budget at calls too.
        if self.jit_budget <= 0
            && let Err(e) = self.jit_charge()
        {
            return self.jit_throw(e);
        }
        ENTER_BASE - i64::from(f)
    }

    /// Runs frame `entry` (and the frames above it) for compiled code in a
    /// nested interpreter loop until it returns: an uncompiled callee just
    /// pushed, or a compiled callee that left its compiled code. The caller's
    /// compiled code continues without leaving and re-entering (callers
    /// check the native stack first, see `jit_callee`). Returns the
    /// caller's next pc with the result in the accumulator, or
    /// [`EXIT_THROW`] (the callee's frames are then unwound and the
    /// exception propagates from the caller's call instruction).
    fn jit_interpret_nested(&mut self, entry: usize) -> i64 {
        let roots_mark = self.roots_mark();
        let r = self.interpret(entry, None, roots_mark);
        self.frames.truncate(entry);
        self.roots_truncate(roots_mark);
        let Some(caller) = self.frames.last() else {
            let e = self.type_error("internal error: lost JIT caller frame");
            return self.jit_throw(e);
        };
        self.realm = caller.realm;
        let next = caller.pc as i64;
        match r {
            Ok(Outcome::Return(v)) => {
                self.acc = v;
                next
            }
            Ok(_) => {
                // Plain functions never suspend (`runs_inline`).
                let e = self.type_error("internal error: suspension in a nested call");
                self.jit_throw(e)
            }
            Err(t) => self.jit_throw(t),
        }
    }

    /// Number of frames on the frame stack (the backend records it before
    /// running a callee directly, see [`Vm::jit_return`]).
    pub fn jit_depth(&self) -> usize {
        self.frames.len()
    }

    /// Finishes a direct call: the callee's compiled code (whose frame was
    /// the top one, `depth` frames deep) returned `r`, and the call
    /// instruction was at `pc` of the caller. If the callee reached its
    /// `Return` (or its end), pops its frame, leaves the result in the
    /// accumulator and returns `pc + 1` (compiled code reports a return
    /// with [`RETURN_BIT`]); otherwise returns the exit code
    /// for the caller's compiled code ([`EXIT_FRAMES`] when the callee or
    /// a frame it pushed continues in the interpreter).
    pub fn jit_return(&mut self, depth: usize, pc: u32, r: i64) -> i64 {
        if r == EXIT_FRAMES && self.frames.len() >= depth {
            // The callee (or a frame it pushed) continues in the
            // interpreter: finish it nested, the caller stays compiled.
            return self.jit_interpret_nested(depth - 1);
        }
        if r < 0 {
            return r;
        }
        if self.frames.len() != depth {
            return EXIT_FRAMES;
        }
        if r & RETURN_BIT != 0 {
            self.jit_pop_return();
            return i64::from(pc) + 1;
        }
        // The callee continues in the interpreter at `r`.
        let fi = depth - 1;
        self.frames[fi].pc = r as usize;
        self.jit_interpret_nested(fi)
    }

    /// Finishes a property or global instruction at `pc` (see [`Vm::jit_exec`]).
    fn jit_flow(&mut self, pc: u32, r: JsResult<Flow>) -> i64 {
        match r {
            Ok(Flow::Call) => self.jit_callee(),
            Ok(_) => i64::from(pc) + 1,
            Err(e) => self.jit_throw(e),
        }
    }

    /// `GetNamed { obj, name }` at `pc` of the top frame with inline-cache
    /// site `site` (the instruction's own site), for compiled code: like
    /// [`Vm::jit_exec`] without decoding the instruction.
    pub fn jit_get_named(&mut self, pc: u32, obj: u32, name: u32, site: &InlineCache) -> i64 {
        let fi = self.frames.len() - 1;
        let rb = self.frames[fi].regs;
        self.frames[fi].pc = pc as usize + 1;
        let r = self.jit_get_named_in(fi, rb, obj, name, site);
        self.jit_flow(pc, r)
    }

    /// `SetNamed` (see [`Vm::jit_get_named`]).
    pub fn jit_set_named(&mut self, pc: u32, obj: u32, name: u32, site: &InlineCache) -> i64 {
        let fi = self.frames.len() - 1;
        let rb = self.frames[fi].regs;
        self.frames[fi].pc = pc as usize + 1;
        let r = self.jit_set_named_in(fi, rb, obj, name, site);
        self.jit_flow(pc, r)
    }

    /// `LdaGlobal` (see [`Vm::jit_get_named`]).
    pub fn jit_lda_global(&mut self, pc: u32, name: u32, site: &InlineCache) -> i64 {
        let fi = self.frames.len() - 1;
        self.frames[fi].pc = pc as usize + 1;
        let r = self.jit_lda_global_in(fi, name, site);
        self.jit_flow(pc, r)
    }

    /// `StaGlobal` (see [`Vm::jit_get_named`]).
    pub fn jit_sta_global(&mut self, pc: u32, name: u32, site: &InlineCache) -> i64 {
        let fi = self.frames.len() - 1;
        self.frames[fi].pc = pc as usize + 1;
        let r = self.jit_sta_global_in(fi, name, site);
        self.jit_flow(pc, r)
    }

    /// `GetKeyed { obj }` at `pc` of the top frame (see
    /// [`Vm::jit_get_named`]).
    pub fn jit_get_keyed(&mut self, pc: u32, obj: u32) -> i64 {
        let fi = self.frames.len() - 1;
        let rb = self.frames[fi].regs;
        self.frames[fi].pc = pc as usize + 1;
        let r = self.jit_get_keyed_in(rb, obj);
        self.jit_flow(pc, r)
    }

    /// `SetKeyed { obj, key }` (see [`Vm::jit_get_named`]).
    pub fn jit_set_keyed(&mut self, pc: u32, obj: u32, key: u32) -> i64 {
        let fi = self.frames.len() - 1;
        let rb = self.frames[fi].regs;
        self.frames[fi].pc = pc as usize + 1;
        let r = self.jit_set_keyed_in(fi, rb, obj, key);
        self.jit_flow(pc, r)
    }

    /// The binary operator instruction at `pc` of the top frame when no
    /// operand is an object or a symbol (so no JavaScript runs and it
    /// cannot throw except for BigInt mixing): returns whether the result
    /// is in the accumulator (false: [`Vm::jit_exec`] runs it).
    pub fn jit_binary_prim(&mut self, pc: u32) -> bool {
        let Some(f) = self.frames.last() else {
            return false;
        };
        let rb = f.regs;
        let (op, l, r) = match f.code.insns.get(pc as usize) {
            Some(&Insn::Binary { op, lhs }) => (op, &self.stack[rb + lhs as usize], &self.acc),
            Some(&Insn::BinaryReg { op, lhs, rhs }) => (
                op,
                &self.stack[rb + lhs as usize],
                &self.stack[rb + rhs as usize],
            ),
            _ => return false,
        };
        super::note_non_number(&f.code, pc as usize, l, r);
        let complex = |v: &Value| matches!(v, Value::Object(_) | Value::Symbol(_) | Value::Empty);
        if complex(l) || complex(r) || matches!(op, BinOp::In | BinOp::InstanceOf) {
            return false;
        }
        let (l, r) = (l.clone(), r.clone());
        match self.binary_op(op, &l, &r) {
            Ok(v) => {
                self.acc = v;
                true
            }
            Err(_) => false,
        }
    }

    /// `GetNamed` on a primitive receiver through a hit of its site only
    /// (a string's `length`, a method of a primitive's prototype): returns
    /// whether the value is now in the accumulator.
    pub fn jit_prim_hit(&mut self, site: &InlineCache, recv: &Value) -> bool {
        match self.ic_prim_load(site, recv) {
            Some(v) => {
                self.acc = v;
                true
            }
            None => false,
        }
    }

    /// `LdaGlobal` through a hit of its site only (no lookup, no call):
    /// returns whether the value is now in the accumulator.
    pub fn jit_lda_global_hit(&mut self, site: &InlineCache) -> bool {
        let Some(f) = self.frames.last() else {
            return false;
        };
        match self.ic_global_load(site, f.realm) {
            Some(v) => {
                self.acc = v;
                true
            }
            None => false,
        }
    }

    /// `StaGlobal` through a hit of its site only: returns whether the
    /// accumulator was stored.
    pub fn jit_sta_global_hit(&mut self, site: &InlineCache) -> bool {
        let Some(f) = self.frames.last() else {
            return false;
        };
        let realm = f.realm;
        let v = self.acc.clone();
        self.ic_global_store(site, realm, &v)
    }

    /// `LdaEnv { depth, slot }` of the top frame (cannot throw).
    pub fn jit_lda_env(&mut self, depth: u32, slot: u32) {
        let fi = self.frames.len() - 1;
        let e = self.env_at(fi, depth);
        self.acc = self.env_slot_get(e, slot);
    }

    /// `StaEnv { depth, slot }` of the top frame (cannot throw).
    pub fn jit_sta_env(&mut self, depth: u32, slot: u32) {
        let fi = self.frames.len() - 1;
        let e = self.env_at(fi, depth);
        let v = self.acc.clone();
        self.env_slot_set(e, slot, v);
    }

    fn jit_get_keyed_in(&mut self, rb: usize, obj: u32) -> JsResult<Flow> {
        if let (Value::Object(o), Value::Number(n)) = (&self.stack[rb + obj as usize], &self.acc) {
            let i = *n as usize;
            if i as f64 == *n {
                let ob = self.obj(*o);
                if matches!(ob.kind, ObjectKind::Array { .. } | ObjectKind::Ordinary) {
                    if let Some(d) = ob.props.dense()
                        && let Some(v) = d.get(i)
                        && !matches!(v, Value::Empty)
                    {
                        self.acc = v.clone();
                        return Ok(Flow::Next);
                    }
                } else if let Some(v) = self.typed_get_fast(ob, i) {
                    self.acc = v;
                    return Ok(Flow::Next);
                }
            }
        }
        let o = self.stack[rb + obj as usize].clone();
        let k = self.acc.clone();
        let v = self.get_keyed(&o, &k)?;
        self.acc = v;
        Ok(Flow::Next)
    }

    fn jit_set_keyed_in(&mut self, fi: usize, rb: usize, obj: u32, key: u32) -> JsResult<Flow> {
        if let (Value::Object(o), Value::Number(n)) = (
            &self.stack[rb + obj as usize],
            &self.stack[rb + key as usize],
        ) {
            let o = *o;
            let n = *n;
            let i = n as usize;
            if i as f64 == n {
                if let Value::Number(x) = self.acc
                    && self.typed_set_fast(o, i, x)
                {
                    return Ok(Flow::Next);
                }
                let v = self.acc.clone();
                let ob = self.obj_mut(o);
                if let ObjectKind::Array { length, .. } = ob.kind
                    && i < length as usize
                    && ob.extensible
                    && let Some(d) = ob.props.dense_mut()
                    && let Some(slot) = d.get_mut(i)
                    && !matches!(slot, Value::Empty)
                {
                    *slot = v;
                    return Ok(Flow::Next);
                }
            }
        }
        let o = self.stack[rb + obj as usize].clone();
        let k = self.stack[rb + key as usize].clone();
        let v = self.acc.clone();
        let strict = self.frames[fi].code.strict;
        self.set_keyed(&o, &k, v, strict)?;
        Ok(Flow::Next)
    }

    fn jit_get_named_in(
        &mut self,
        fi: usize,
        rb: usize,
        obj: u32,
        name: u32,
        site: &InlineCache,
    ) -> JsResult<Flow> {
        if let Value::Object(o) = &self.stack[rb + obj as usize] {
            let h = site.0[0].get();
            let ob = self.obj(*o);
            if ob.props.shape() == Some(ic::head_shape(h))
                && ic::head_kind(h) == ic::kind::OWN_DATA
                && ic::receiver_ok(h, ob)
                && let Some(v) = ob.props.slot_value(ic::head_slot(h))
            {
                self.acc = v.clone();
                return Ok(Flow::Next);
            }
        }
        if self.get_named_miss(fi, rb + obj as usize, name, site)? {
            return Ok(Flow::Call);
        }
        Ok(Flow::Next)
    }

    fn jit_set_named_in(
        &mut self,
        fi: usize,
        rb: usize,
        obj: u32,
        name: u32,
        site: &InlineCache,
    ) -> JsResult<Flow> {
        if let Value::Object(o) = &self.stack[rb + obj as usize] {
            let o = *o;
            let h = site.0[0].get();
            let ob = self.obj(o);
            if ob.props.shape() == Some(ic::head_shape(h))
                && ic::head_kind(h) == ic::kind::OWN_DATA
                && ic::receiver_ok(h, ob)
            {
                let v = self.acc.clone();
                if self.obj_mut(o).props.set_slot_value(ic::head_slot(h), v) {
                    return Ok(Flow::Next);
                }
            }
        }
        self.set_named_miss(fi, rb + obj as usize, name, site)?;
        Ok(Flow::Next)
    }

    fn jit_lda_global_in(&mut self, fi: usize, name: u32, site: &InlineCache) -> JsResult<Flow> {
        let realm = self.frames[fi].realm;
        if let Some(v) = self.ic_global_load(site, realm) {
            self.acc = v;
            return Ok(Flow::Next);
        }
        let n = self.const_str(fi, name);
        let v = self.global_get(fi, &n, false)?;
        self.acc = v;
        self.ic_fill_global(site, realm, &n, false);
        Ok(Flow::Next)
    }

    fn jit_sta_global_in(&mut self, fi: usize, name: u32, site: &InlineCache) -> JsResult<Flow> {
        let realm = self.frames[fi].realm;
        let v = self.acc.clone();
        if self.ic_global_store(site, realm, &v) {
            return Ok(Flow::Next);
        }
        let n = self.const_str(fi, name);
        let strict = self.frames[fi].code.strict;
        self.global_set(fi, &n, v, strict)?;
        self.ic_fill_global(site, realm, &n, true);
        Ok(Flow::Next)
    }

    fn jit_binary(&mut self, op: BinOp, l: &Value, r: &Value) -> JsResult<Value> {
        if let (Value::Number(x), Value::Number(y)) = (l, r)
            && let Some(v) = number_binary(op, *x, *y)
        {
            return Ok(v);
        }
        self.binary_op(op, l, r)
    }
}
