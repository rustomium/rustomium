//! Generic instruction execution for compiled code ([`Vm::jit_exec`]).
//!
//! Compiled code executes simple instructions inline and calls back here
//! for everything else: one instruction of the top frame, with the same
//! semantics (and the same inline-cache fast paths) as the interpreter
//! loop.

use crate::value::Raw;
use oxide_js_bytecode::code::{BinOp, Constant, InlineCache, Insn, JitInfo, KeyedCache, UnOp};

use super::{Flow, Outcome, number_binary};
use crate::ic;
use oxide_js_bytecode::code::CodeKind;

use crate::icstats::{self, C};
use crate::jit::{
    CALL_NATIVE, CALL_NOT_NATIVE, ENTER_BASE, EXEC_NOT_LIGHT, EXIT_FRAMES, EXIT_THROW, JitCallOp,
    RETURN_BIT,
};
use crate::object::{NativeSpecial, ObjectKind, PureNative};
use crate::value::{PropertyKey, RawValue, Value};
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

    /// Runs [`crate::jit::light_op`] operation `op` (operands `x`, `y`) of
    /// instruction `pc` of the top frame: what [`Vm::jit_exec`] does for
    /// that instruction, without decoding it. Returns `pc + 1`, or
    /// [`EXIT_THROW`] (a malformed constant).
    pub fn jit_light_op(&mut self, pc: u32, op: u32, x: u32, y: u64) -> i64 {
        use crate::jit::light_op as k;
        let fi = self.frames.len() - 1;
        // As `jit_exec` leaves it (paths that unwind from compiled code
        // read it).
        self.frames[fi].pc = pc as usize + 1;
        match op {
            k::ARRAY_PUSH => {
                let rb = self.frames[fi].regs;
                if let Some(a) = self.stack[rb + x as usize].as_object() {
                    let v = self.acc_val();
                    self.array_push_raw(a, v);
                }
            }
            k::PUSH_ENV => {
                let f = &self.frames[fi];
                let Some(Constant::Scope(info)) = f.code.consts.get(x as usize) else {
                    return self.jit_light_fail("bad scope constant");
                };
                let (info, parent) = (info.clone(), f.env);
                let e = self.new_decl_env(Some(parent), info);
                let f = &mut self.frames[fi];
                f.env = e;
                f.env_depth += 1;
            }
            k::POP_ENV => {
                let e = self.frames[fi].env;
                let parent = self.env(e).parent.unwrap_or(e);
                let f = &mut self.frames[fi];
                f.env = parent;
                f.env_depth = f.env_depth.saturating_sub(1);
            }
            _ => match self.light_value(fi, op, x, y) {
                Ok(v) => self.acc = v,
                Err(what) => return self.jit_light_fail(what),
            },
        }
        i64::from(pc) + 1
    }

    /// [`Vm::jit_light_op`] of an operation with a value (an allocation or
    /// a frame read) for optimized code: the value, the accumulator
    /// untouched; the hole if the operation cannot run (the instruction
    /// then runs in the VM, which throws).
    pub fn jit_light_value(&mut self, pc: u32, op: u32, x: u32, y: u64) -> RawValue {
        let fi = self.frames.len() - 1;
        self.frames[fi].pc = pc as usize + 1;
        self.light_value(fi, op, x, y).unwrap_or(RawValue::Empty)
    }

    /// The value of light operation `op` of frame `fi`.
    #[inline]
    fn light_value(
        &mut self,
        fi: usize,
        op: u32,
        x: u32,
        y: u64,
    ) -> Result<RawValue, &'static str> {
        use crate::jit::light_op as k;
        Ok(match op {
            k::CREATE_OBJECT => RawValue::Object(self.new_literal_object(fi, x, y as u32)),
            k::CREATE_CLOSURE => {
                let f = &self.frames[fi];
                let Some(Constant::Function(code)) = f.code.consts.get(x as usize) else {
                    return Err("bad function constant");
                };
                let (code, env, sm) = (code.clone(), f.env, f.script_or_module);
                RawValue::Object(self.create_closure(code, env, sm))
            }
            k::CREATE_ARRAY => RawValue::Object(self.new_array(Vec::new())),
            k::LDA_FUNC => self.frames[fi]
                .func
                .map_or(RawValue::Undefined, RawValue::Object),
            k::LDA_ARGC => RawValue::Number(f64::from(self.frames[fi].argc)),
            k::LDA_NEW_TARGET => self.frames[fi].new_target,
            _ => return Err("unknown light operation"),
        })
    }

    /// [`Vm::jit_light_op`] could not run its instruction: throws an
    /// internal error from it (as [`Vm::jit_exec`] would).
    #[cold]
    #[inline(never)]
    fn jit_light_fail(&mut self, what: &str) -> i64 {
        let e = self.type_error(what);
        self.jit_throw(e)
    }

    /// Operator feedback for the instruction frame `fi` is executing (its
    /// pc is already past it), see [`super::note_non_number`].
    fn note_operands(&self, fi: usize, l: &Value, r: &Value) {
        let f = &self.frames[fi];
        super::note_non_number(&f.code, f.pc.wrapping_sub(1), l, r);
    }

    /// The realm of the top frame (0 without frames).
    pub fn jit_top_realm(&self) -> u32 {
        self.frames.last().map_or(0, |f| f.realm)
    }

    /// Whether realm `id` was detached by the host
    /// ([`Vm::detach_realm`]) or freed: code that ran in it runs again
    /// only if another realm shares it (cached code).
    pub fn jit_realm_detached(&self, id: u32) -> bool {
        self.realms
            .get(id as usize)
            .is_none_or(|r| r.detached || r.dead)
    }

    /// Which of the top frame's first 64 arguments are not Numbers now (bit
    /// `i`: argument `i`; an argument the caller left out counts), for a
    /// JIT tiering the frame's code up.
    pub fn jit_top_args_not_numbers(&self) -> u64 {
        let Some(f) = self.frames.last() else {
            return 0;
        };
        let mut m = !0u64;
        for i in 0..f.argc.min(64) {
            if self
                .stack
                .get(f.base + i as usize)
                .is_some_and(RawValue::is_number)
            {
                m &= !(1 << i);
            }
        }
        m
    }

    /// The code block of the top frame (for a JIT tiering it up).
    pub fn jit_top_code(&self) -> Option<std::rc::Rc<oxide_js_bytecode::code::CodeBlock>> {
        self.frames.last().map(|f| f.code.clone())
    }

    /// Whether the top frame was pushed by a call through a function other
    /// than its own (`f.call(...)`, a bound function, `Reflect.apply`): the
    /// frame below's register `reg` (the call's callee) holds something
    /// other than a function with the top frame's code.
    pub fn jit_called_through(&self, reg: u32) -> bool {
        let n = self.frames.len();
        if n < 2 {
            return false;
        }
        let below = &self.frames[n - 2];
        let Some(o) = self
            .stack
            .get(below.regs + reg as usize)
            .and_then(RawValue::as_object)
        else {
            return true;
        };
        match &self.obj_for_kind(o).kind {
            ObjectKind::Function(fd) => !std::rc::Rc::ptr_eq(&fd.code, &self.frames[n - 1].code),
            _ => true,
        }
    }

    /// The JIT state word (`JitInfo::state`) of the function in the top
    /// frame's register `reg`, if it is a bytecode function whose calls
    /// compiled code may push itself once it has compiled code (not lazily
    /// compiled, a generator, async or a class constructor): the optimizing
    /// tier waits for the frame templates of such callees
    /// (`docs/design-jsir.md` §14.32).
    pub fn jit_callee_state(&self, reg: u32) -> Option<u64> {
        let top = self.frames.last()?;
        let o = self.stack.get(top.regs + reg as usize)?.as_object()?;
        let ObjectKind::Function(fd) = &self.obj_for_kind(o).kind else {
            return None;
        };
        let code = &fd.code;
        if code.lazy.is_some()
            || code.is_generator
            || code.is_async
            || matches!(
                code.kind,
                CodeKind::ClassConstructor | CodeKind::DerivedConstructor
            )
        {
            return None;
        }
        Some(code.jit.state.get())
    }

    /// What the callee in register `reg` of the top frame is, for the
    /// JIT's statistics (`OXJS_JIT_STATS`): `native <name>`, `bytecode`,
    /// `bound`, `proxy` or `other`.
    pub fn jit_callee_desc(&self, reg: u32) -> String {
        let Some(o) = self
            .frames
            .last()
            .and_then(|top| self.stack.get(top.regs + reg as usize))
            .and_then(|v| v.as_object())
        else {
            return "not an object".into();
        };
        match &self.obj_for_kind(o).kind {
            ObjectKind::Function(_) => "bytecode".into(),
            ObjectKind::Native(n) => {
                let name = match self
                    .ordinary_get_own(o, &crate::value::PropertyKey::from_static("name"))
                    .and_then(|d| d.value)
                {
                    Some(Value::String(s)) => s.to_rust_string(),
                    _ => "?".into(),
                };
                match n.special {
                    crate::object::NativeSpecial::None => format!("native {name}"),
                    s => format!("native {name} ({s:?})"),
                }
            }
            ObjectKind::Bound(_) => "bound".into(),
            ObjectKind::Proxy(_) => "proxy".into(),
            _ => "other".into(),
        }
    }

    fn jit_exec_insn(&mut self, fi: usize, rb: usize, insn: Insn) -> JsResult<Flow> {
        match insn {
            Insn::LdaUndefined => self.acc = RawValue::Undefined,
            Insn::LdaNull => self.acc = RawValue::Null,
            Insn::LdaTrue => self.acc = RawValue::Bool(true),
            Insn::LdaFalse => self.acc = RawValue::Bool(false),
            Insn::LdaHole => self.acc = RawValue::Empty,
            Insn::LdaInt(i) => self.acc = RawValue::int(i),
            Insn::LdaConst(i) => {
                let v = self.load_const(fi, i);
                self.set_acc(&v);
            }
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
            Insn::Jump(t) => self.frames[fi].pc = t as usize,
            Insn::JumpIfTrue(t) => {
                if self.truthy_raw(&self.acc) {
                    self.frames[fi].pc = t as usize;
                }
            }
            Insn::JumpIfFalse(t) => {
                if !self.truthy_raw(&self.acc) {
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
                if self.stack[rb + reg as usize].as_number() == Some(f64::from(value)) {
                    self.frames[fi].pc = target as usize;
                }
            }
            Insn::Binary { op, lhs } => {
                let l = self.shapes.prims.val(&self.stack[rb + lhs as usize]);
                let r = self.acc_val();
                self.note_operands(fi, &l, &r);
                let v = self.jit_binary(op, &l, &r)?;
                self.set_acc(&v);
            }
            Insn::BinaryReg { op, lhs, rhs } => {
                let l = self.shapes.prims.val(&self.stack[rb + lhs as usize]);
                let r = self.shapes.prims.val(&self.stack[rb + rhs as usize]);
                self.note_operands(fi, &l, &r);
                let v = self.jit_binary(op, &l, &r)?;
                self.set_acc(&v);
            }
            Insn::BinaryInt { op, lhs, imm } => {
                let l = self.shapes.prims.val(&self.stack[rb + lhs as usize]);
                self.note_operands(fi, &l, &Value::Number(0.0));
                let v = self.jit_binary(op, &l, &Value::Number(f64::from(imm)))?;
                self.set_acc(&v);
            }
            Insn::Unary(UnOp::TypeOf) => {
                if !self.acc.is_number() {
                    let f = &self.frames[fi];
                    f.code.jit.note(
                        f.pc.wrapping_sub(1),
                        JitInfo::SEEN | JitInfo::SEEN_NON_NUMBER,
                    );
                }
                self.acc = self.type_of_raw(self.acc);
            }
            Insn::Unary(op) => {
                let v = self.acc_val();
                self.note_operands(fi, &v, &Value::Number(0.0));
                let r = self.unary_op(op, &v)?;
                self.set_acc(&r);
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
            Insn::CreateObject { site, props } => {
                let o = self.new_literal_object(fi, site, props);
                self.acc = RawValue::Object(o);
            }
            Insn::DefineNamed { obj, ic, .. } => {
                if let Some(o) = self.stack[rb + obj as usize].as_object() {
                    let code = self.frames[fi].code.clone();
                    let v = self.acc_val();
                    if self.ic_define(&code.ics[ic as usize], o, &v) {
                        return Ok(Flow::Next);
                    }
                }
                return self.step(fi, rb, insn);
            }
            Insn::GetKeyed { obj, ic } => {
                let code = self.frames[fi].code.clone();
                return self.jit_get_keyed_in(fi, rb, obj, &code.keyed[ic as usize]);
            }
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
            Ok(false) => {
                self.jit_sweep_soon();
                i64::from(pc) + 1
            }
            Ok(true) => self.jit_callee(),
            Err(e) => self.jit_throw(e),
        }
    }

    /// After a call of a built-in that entered large strings: compiled code
    /// takes a safepoint (and sweeps the primitive table) at its next
    /// back-edge or call instead of at the end of its quantum. The quantum
    /// shrinks with the budget, so the safepoint charges only the
    /// instructions run.
    #[inline]
    fn jit_sweep_soon(&mut self) {
        if self.shapes.prims.sweep_wanted() && self.jit_budget > 0 {
            self.jit_quantum -= self.jit_budget;
            self.jit_budget = 0;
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
            Ok(false) => {
                self.jit_sweep_soon();
                i64::from(op.pc) + 1
            }
            Ok(true) => self.jit_callee(),
            Err(e) => self.jit_throw(e),
        }
    }

    /// A `Call` of compiled code whose callee is a built-in that needs no
    /// native activation: `hasOwnProperty` (called directly or through
    /// `Function.prototype.call`) answered by `Vm::has_own_fast`, and the
    /// [`PureNative`]s whose arguments need no conversion. Returns the
    /// next pc with the result in the accumulator, or (nothing done)
    /// [`CALL_NATIVE`] for a built-in [`Vm::jit_call_native`] calls and
    /// [`CALL_NOT_NATIVE`] for any other callee (the generic path).
    ///
    /// Never calls into JavaScript, collects garbage or resizes the stacks,
    /// so compiled code's frame pointers and step budget stay valid. The
    /// frame's pc is not updated (nothing can observe it).
    pub fn jit_call_pure(&mut self, op: &JitCallOp) -> i64 {
        let fi = self.frames.len() - 1;
        let rb = self.frames[fi].regs;
        let Some(o) = self.stack[rb + op.callee as usize].as_object() else {
            return CALL_NOT_NATIVE;
        };
        let ObjectKind::Native(n) = &self.obj_for_kind(o).kind else {
            return CALL_NOT_NATIVE;
        };
        let special = n.special;
        let next = i64::from(op.pc) + 1;
        let args = rb + op.args as usize;
        let argc = op.argc as usize;
        let arg = |vm: &Vm, i: usize| {
            if i < argc {
                vm.stack[args + i]
            } else {
                RawValue::Undefined
            }
        };
        // What `jit_call_native` does with a built-in this path leaves.
        let native = if argc <= super::NATIVE_INLINE_ARGS && icstats::knobs().native_call {
            CALL_NATIVE
        } else {
            CALL_NOT_NATIVE
        };
        let r = match special {
            NativeSpecial::None => return native,
            NativeSpecial::LazyProperty | NativeSpecial::FunctionApply => return CALL_NOT_NATIVE,
            NativeSpecial::HasOwnProperty => {
                if argc == 0 || !icstats::knobs().native_call {
                    return CALL_NOT_NATIVE;
                }
                let this = self.stack[rb + op.this as usize];
                match self.has_own_fast(this, arg(self, 0)) {
                    Some(b) => RawValue::Bool(b),
                    None => return CALL_NOT_NATIVE,
                }
            }
            NativeSpecial::FunctionCall => {
                // `hasOwnProperty.call(o, k)`.
                let target = self.stack[rb + op.this as usize].as_object();
                let own = target.is_some_and(|t| {
                    matches!(&self.obj_for_kind(t).kind,
                        ObjectKind::Native(m) if m.special == NativeSpecial::HasOwnProperty)
                });
                if !own || argc < 2 || !icstats::knobs().native_call {
                    return CALL_NOT_NATIVE;
                }
                match self.has_own_fast(arg(self, 0), arg(self, 1)) {
                    Some(b) => RawValue::Bool(b),
                    None => return CALL_NOT_NATIVE,
                }
            }
            NativeSpecial::Pure(p) => {
                let (this, a, b) = (
                    self.stack[rb + op.this as usize],
                    arg(self, 0),
                    arg(self, 1),
                );
                match self.pure_native(p, this, a, b, argc) {
                    Some(r) => r,
                    None => return native,
                }
            }
        };
        self.acc = r;
        next
    }

    /// A `Call` of compiled code whose callee compiled code identified as
    /// built-in `which` ([`crate::jit::intrinsic`]) by its native behaviour
    /// (for `CALL_HAS_OWN`, also the target in the `this` register): the
    /// built-in's effect without a native activation when that is
    /// unobservable (as [`Vm::jit_call_pure`]: an append to a plain dense
    /// Array, an own-property test, a `Map` lookup, `Object.is`,
    /// `Array.isArray`). Returns the next pc with the result in the
    /// accumulator, or [`CALL_NOT_NATIVE`] (nothing done: the generic call
    /// path runs the call, and throws what the built-in throws).
    ///
    /// Never calls into JavaScript, collects garbage or resizes the
    /// stacks; the frame's pc is not updated (nothing can observe it).
    pub fn jit_call_intrinsic(&mut self, op: &JitCallOp, which: u32) -> i64 {
        use crate::jit::intrinsic as i;
        if !icstats::knobs().native_call {
            return CALL_NOT_NATIVE;
        }
        let fi = self.frames.len() - 1;
        let rb = self.frames[fi].regs;
        let args = rb + op.args as usize;
        let argc = op.argc as usize;
        let arg = |vm: &Vm, i: usize| {
            if i < argc {
                vm.stack[args + i]
            } else {
                RawValue::Undefined
            }
        };
        let this = self.stack[rb + op.this as usize];
        let r = match which {
            i::ARRAY_PUSH => {
                if argc != 1 {
                    return CALL_NOT_NATIVE;
                }
                let (t, v) = (
                    self.shapes.prims.val(&this),
                    self.shapes.prims.val(&arg(self, 0)),
                );
                let n = self.jit_array_push(&t, &v);
                if n < 0 {
                    return CALL_NOT_NATIVE;
                }
                RawValue::uint(n as u32)
            }
            i::HAS_OWN => {
                if argc == 0 {
                    return CALL_NOT_NATIVE;
                }
                match self.has_own_fast(this, arg(self, 0)) {
                    Some(b) => RawValue::Bool(b),
                    None => return CALL_NOT_NATIVE,
                }
            }
            i::CALL_HAS_OWN => {
                // The target's behaviour was compared; its kind is checked
                // again here (it is what the generic path dispatches on).
                let own = this.as_object().is_some_and(|t| {
                    matches!(&self.obj_for_kind(t).kind,
                        ObjectKind::Native(m) if m.special == NativeSpecial::HasOwnProperty)
                });
                if !own || argc < 2 {
                    return CALL_NOT_NATIVE;
                }
                match self.has_own_fast(arg(self, 0), arg(self, 1)) {
                    Some(b) => RawValue::Bool(b),
                    None => return CALL_NOT_NATIVE,
                }
            }
            i::MAP_GET => {
                let Some(o) = this.as_object() else {
                    return CALL_NOT_NATIVE;
                };
                let key = self.shapes.prims.val(&arg(self, 0));
                let v = match &self.obj_for_kind(o).kind {
                    ObjectKind::Map(d) => d.get(&key).cloned().unwrap_or_default(),
                    _ => return CALL_NOT_NATIVE,
                };
                self.set_acc(&v);
                if crate::icstats::on() {
                    icstats::count(C::CallIntrinsic);
                }
                return i64::from(op.pc) + 1;
            }
            i::OBJECT_IS => {
                let (a, b) = (arg(self, 0), arg(self, 1));
                match self.pure_native(PureNative::ObjectIs, RawValue::Undefined, a, b, 2) {
                    Some(r) => r,
                    None => return CALL_NOT_NATIVE,
                }
            }
            i::ARRAY_IS_ARRAY => {
                let (a, u) = (arg(self, 0), RawValue::Undefined);
                match self.pure_native(PureNative::ArrayIsArray, u, a, u, 1) {
                    Some(r) => r,
                    None => return CALL_NOT_NATIVE,
                }
            }
            _ => return CALL_NOT_NATIVE,
        };
        if crate::icstats::on() {
            icstats::count(C::CallIntrinsic);
        }
        self.acc = r;
        i64::from(op.pc) + 1
    }

    /// ToNumber of a primitive that converts without a call or an
    /// exception (not a Symbol, a BigInt or an object).
    #[inline]
    fn pure_to_number(&self, v: RawValue) -> Option<f64> {
        Some(match v.unpack() {
            Raw::Number(n) => n,
            Raw::Undefined => f64::NAN,
            Raw::Null => 0.0,
            Raw::Bool(b) => f64::from(u8::from(b)),
            Raw::String(p) => crate::conv::string_to_number(self.shapes.prims.str(p)),
            _ => return None,
        })
    }

    /// The result of built-in `p` called on `this` with `argc` arguments,
    /// the first two `a` and `b` (raw, `undefined` when absent), if
    /// computing it needs no observable conversion and no JavaScript: the
    /// receiver and the arguments are primitives of the kinds the built-in
    /// takes as they are. `None`: call the built-in (which also produces
    /// its exceptions). Results that are strings are entered in the
    /// primitive table; nothing else is allocated.
    pub(crate) fn pure_native(
        &mut self,
        p: PureNative,
        this: RawValue,
        a: RawValue,
        b: RawValue,
        argc: usize,
    ) -> Option<RawValue> {
        Some(match p {
            PureNative::ObjectIs => {
                let same = match (a.unpack(), b.unpack()) {
                    (Raw::Number(x), Raw::Number(y)) => {
                        (x.is_nan() && y.is_nan())
                            || (x == y && x.is_sign_negative() == y.is_sign_negative())
                    }
                    (Raw::Undefined, Raw::Undefined) | (Raw::Null, Raw::Null) => true,
                    (Raw::Bool(x), Raw::Bool(y)) => x == y,
                    (Raw::Object(x), Raw::Object(y)) => x == y,
                    (Raw::String(_), Raw::String(_))
                    | (Raw::Symbol(_), Raw::Symbol(_))
                    | (Raw::BigInt(_), Raw::BigInt(_)) => crate::conv::same_value(
                        &self.shapes.prims.val(&a),
                        &self.shapes.prims.val(&b),
                    ),
                    _ => false,
                };
                RawValue::Bool(same)
            }
            PureNative::ArrayIsArray => match a.as_object() {
                Some(o) => match &self.obj_for_kind(o).kind {
                    ObjectKind::Array { .. } => RawValue::Bool(true),
                    // IsArray looks through proxies (and throws for a
                    // revoked one).
                    ObjectKind::Proxy(_) => return None,
                    _ => RawValue::Bool(false),
                },
                None => RawValue::Bool(false),
            },
            PureNative::MathRound => {
                let n = a.as_number()?;
                let f = n.floor();
                // Ties toward +Infinity; -0 for results of 0 from below
                // (`floor(n + 0.5)` is wrong for odd integers beyond 2^52).
                let r = if n - f >= 0.5 { f + 1.0 } else { f };
                RawValue::Number(if r == 0.0 && n.is_sign_negative() {
                    -0.0
                } else {
                    r
                })
            }
            PureNative::IsNaN => RawValue::Bool(self.pure_to_number(a)?.is_nan()),
            PureNative::IsFinite => RawValue::Bool(self.pure_to_number(a)?.is_finite()),
            PureNative::MathUnary(f) => RawValue::Number((f.0)(a.as_number()?)),
            PureNative::MathImul => {
                let (x, y) = (a.as_number()?, b.as_number()?);
                RawValue::int(
                    crate::conv::f64_to_int32(x).wrapping_mul(crate::conv::f64_to_int32(y)),
                )
            }
            PureNative::MathMin | PureNative::MathMax => {
                if argc != 2 {
                    return None;
                }
                let (x, y) = (a.as_number()?, b.as_number()?);
                let r = if x.is_nan() || y.is_nan() {
                    f64::NAN
                } else if p == PureNative::MathMax {
                    // +0 is larger than -0.
                    if x > y || (x == y && y.is_sign_negative()) {
                        x
                    } else {
                        y
                    }
                } else if x < y || (x == y && x.is_sign_negative()) {
                    x
                } else {
                    y
                };
                RawValue::Number(r)
            }
            PureNative::NumberIsFinite => RawValue::Bool(a.as_number().is_some_and(f64::is_finite)),
            PureNative::NumberIsNaN => RawValue::Bool(a.as_number().is_some_and(f64::is_nan)),
            PureNative::NumberIsInteger => RawValue::Bool(
                a.as_number()
                    .is_some_and(|n| n.is_finite() && n.trunc() == n),
            ),
            PureNative::NumberIsSafeInteger => RawValue::Bool(a.as_number().is_some_and(|n| {
                n.is_finite() && n.trunc() == n && n.abs() <= 9_007_199_254_740_991.0
            })),
            PureNative::NumberCall => {
                if argc == 0 {
                    RawValue::int(0)
                } else if a.is_number() {
                    a
                } else {
                    RawValue::Number(self.pure_to_number(a)?)
                }
            }
            PureNative::StringCall => {
                if argc == 0 || !a.is_string() {
                    return None;
                }
                a
            }
            PureNative::StringCharCodeAt => {
                let Raw::String(s) = this.unpack() else {
                    return None;
                };
                let i = crate::conv::f64_to_integer(self.pure_to_number(a)?);
                let s = self.shapes.prims.str(s);
                if i < 0.0 || i >= s.len() as f64 {
                    RawValue::Number(f64::NAN)
                } else {
                    RawValue::int(i32::from(s.units()[i as usize]))
                }
            }
            PureNative::StringIncludes | PureNative::StringIndexOf => {
                let (Raw::String(s), Raw::String(q)) = (this.unpack(), a.unpack()) else {
                    return None;
                };
                let from = crate::conv::f64_to_integer(self.pure_to_number(b)?);
                let (s, q) = (self.shapes.prims.str(s), self.shapes.prims.str(q));
                let from = from.clamp(0.0, s.len() as f64) as usize;
                let at = crate::conv::string_index_of(s.units(), q.units(), from);
                if p == PureNative::StringIncludes {
                    RawValue::Bool(at.is_some())
                } else {
                    at.map_or(RawValue::int(-1), |i| {
                        u32::try_from(i).map_or(RawValue::Number(i as f64), RawValue::uint)
                    })
                }
            }
            PureNative::StringFromCharCode => {
                if argc != 1 {
                    return None;
                }
                let u = crate::conv::f64_to_uint32(a.as_number()?) as u16;
                let s = Value::String(crate::value::JsStr::from_unit(u));
                self.shapes.prims.raw(&s)
            }
            PureNative::NumberToString => {
                let x = this.as_number()?;
                if !a.is_undefined() {
                    return None;
                }
                let s = Value::String(crate::conv::number_to_jsstr(x));
                self.shapes.prims.raw(&s)
            }
        })
    }

    /// `ForInNext` at `pc` of the top frame for compiled code while the
    /// loop is on its fast path and the object still has the shape the
    /// loop started with: the next key into the accumulator, or the jump
    /// to the loop's end; returns the next pc. [`EXEC_NOT_LIGHT`] (nothing
    /// done) otherwise. Never calls into JavaScript, collects garbage or
    /// resizes the stacks.
    pub fn jit_for_in_next_light(&mut self, pc: u32) -> i64 {
        let fi = self.frames.len() - 1;
        let rb = self.frames[fi].regs;
        let Some(&Insn::ForInNext { iter, done }) = self.frames[fi].code.insns.get(pc as usize)
        else {
            return EXEC_NOT_LIGHT;
        };
        let at = rb + iter as usize;
        let (Some(pos), Some(o)) = (self.stack[at + 1].as_number(), self.stack[at].as_object())
        else {
            return EXEC_NOT_LIGHT;
        };
        let shape = ((pos as u64) >> crate::iter::FOR_IN_POS) as crate::shape::ShapeId;
        if self.obj(o).props.shape() != Some(shape) {
            return EXEC_NOT_LIGHT;
        }
        // The same shape: no lookup, nothing can throw.
        let Ok((key, pos)) = self.for_in_fast_next(o, pos) else {
            return EXEC_NOT_LIGHT;
        };
        self.stack[at + 1] = RawValue::Number(pos);
        let next = match key {
            Some(k) => {
                self.set_acc(&k);
                pc as usize + 1
            }
            None => done as usize,
        };
        self.frames[fi].pc = next;
        next as i64
    }

    /// `GetIterator`, `IterStep`, `IterClose` or `IterCloseQuiet` at `pc`
    /// of the top frame for compiled code when it starts, advances or ends
    /// a lazy array iteration ([`Vm::lazy_array_iterator`]) without a
    /// property read: returns the next pc. [`EXEC_NOT_LIGHT`] (nothing
    /// done) otherwise. Never calls into JavaScript, allocates or resizes
    /// the stacks.
    pub fn jit_iter_light(&mut self, pc: u32) -> i64 {
        let fi = self.frames.len() - 1;
        let rb = self.frames[fi].regs;
        let next = pc as usize + 1;
        match self.frames[fi].code.insns.get(pc as usize) {
            Some(&Insn::GetIterator {
                dst,
                is_async: false,
                lazy: true,
            }) => {
                if !self.lazy_array_iterator(self.acc) {
                    return EXEC_NOT_LIGHT;
                }
                self.stack[rb + dst as usize] = RawValue::Number(0.0);
                self.stack[rb + dst as usize + 1] = self.acc;
            }
            Some(&Insn::IterStep { iter, done }) => {
                let at = rb + iter as usize;
                let (Some(index), Some(a)) =
                    (self.stack[at].as_number(), self.stack[at + 1].as_object())
                else {
                    return EXEC_NOT_LIGHT;
                };
                match self.lazy_iter_step_dense(a, index) {
                    Some(Some(v)) => {
                        self.stack[at] = RawValue::Number(index + 1.0);
                        self.acc = v;
                    }
                    Some(None) => {
                        self.stack[at] = RawValue::Number(crate::iter::LAZY_ITER_DONE);
                        self.frames[fi].pc = done as usize;
                        return i64::from(done);
                    }
                    None => return EXEC_NOT_LIGHT,
                }
            }
            Some(&Insn::IterClose { iter } | &Insn::IterCloseQuiet { iter }) => {
                if !self.stack[rb + iter as usize].is_number()
                    || !self.array_iterator_has_no_return()
                {
                    return EXEC_NOT_LIGHT;
                }
            }
            _ => return EXEC_NOT_LIGHT,
        }
        self.frames[fi].pc = next;
        next as i64
    }

    /// A `Call` of compiled code whose callee is an ordinary built-in
    /// (no [`NativeSpecial`] behaviour) with few arguments: calls it with
    /// the arguments read from the caller's registers (which root them),
    /// the result in the accumulator; returns the next pc or an exit code.
    /// [`CALL_NOT_NATIVE`] (nothing done) for any other callee.
    pub fn jit_call_native(&mut self, op: &JitCallOp) -> i64 {
        let fi = self.frames.len() - 1;
        let rb = self.frames[fi].regs;
        let argc = op.argc as usize;
        let Some(o) = self.stack[rb + op.callee as usize].as_object() else {
            return CALL_NOT_NATIVE;
        };
        let ObjectKind::Native(n) = &self.obj_for_kind(o).kind else {
            return CALL_NOT_NATIVE;
        };
        if !matches!(n.special, NativeSpecial::None | NativeSpecial::Pure(_))
            || argc > super::NATIVE_INLINE_ARGS
            || !icstats::knobs().native_call
        {
            return CALL_NOT_NATIVE;
        }
        let (f, realm) = (n.f, n.realm);
        if icstats::on() {
            icstats::count(C::CallNativeFast);
        }
        self.frames[fi].pc = op.pc as usize + 1;
        let start = rb + op.args as usize;
        let prims = &self.shapes.prims;
        let t = prims.val(&self.stack[rb + op.this as usize]);
        // (An array of just the arguments: most calls have one or none, and
        // a longer one is written and dropped on every call.)
        let arg = |i: usize| prims.val(&self.stack[start + i]);
        let r = match argc {
            0 => self.call_native_rooted(o, f, realm, t, &[]),
            1 => {
                let args = [arg(0)];
                self.call_native_rooted(o, f, realm, t, &args)
            }
            2 => {
                let args = [arg(0), arg(1)];
                self.call_native_rooted(o, f, realm, t, &args)
            }
            _ => {
                let args: [Value; super::NATIVE_INLINE_ARGS] =
                    std::array::from_fn(|i| if i < argc { arg(i) } else { Value::Undefined });
                self.call_native_rooted(o, f, realm, t, &args[..argc])
            }
        };
        match r {
            Ok(v) => {
                self.set_acc(&v);
                self.jit_sweep_soon();
                i64::from(op.pc) + 1
            }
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
        let o = self.stack[rb + op.callee as usize].as_object()?;
        let ObjectKind::Function(fd) = &self.obj_for_kind(o).kind else {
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
        let t = self.stack[rb + op.this as usize];
        let this = match t.unpack() {
            _ if code.kind == CodeKind::Arrow || code.strict => t,
            Raw::Object(_) => t,
            Raw::Undefined | Raw::Null => {
                RawValue::Object(self.realms[fd.realm as usize].global_this)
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
    fn jit_push_frame(
        &mut self,
        rb: usize,
        op: &JitCallOp,
        o: crate::value::ObjRef,
        this: RawValue,
    ) {
        let ObjectKind::Function(fd) = &self.obj_for_kind(o).kind else {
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
        self.stack.resize(regs + num_regs, RawValue::Undefined);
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
            new_target: RawValue::Undefined,
            func: Some(o),
            realm,
            construct: false,
            resume_return: false,
            script_or_module: sm,
            virt: 0,
            result: RawValue::Empty,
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
        let r = self.shapes.prims.raw_heap(v);
        let ob = self.obj_mut_storing(o, v);
        let Some(d) = ob.props.dense_mut() else {
            return -1;
        };
        d.push(r);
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
        let Some(o) = self.stack[rb + op.callee as usize].as_object() else {
            let e = self.type_error("internal error: inlined callee is not a function");
            return self.jit_throw(e);
        };
        let ObjectKind::Function(fd) = &self.obj_for_kind(o).kind else {
            let e = self.type_error("internal error: inlined callee is not a function");
            return self.jit_throw(e);
        };
        let t = self.stack[rb + op.this as usize];
        let this = match t.unpack() {
            _ if fd.code.kind == CodeKind::Arrow || fd.code.strict => t,
            Raw::Undefined | Raw::Null => {
                RawValue::Object(self.realms[fd.realm as usize].global_this)
            }
            _ => t,
        };
        self.frames[fi].pc = op.pc as usize + 1;
        self.jit_push_frame(rb, op, o, this);
        let top = &self.frames[self.frames.len() - 1];
        let (regs, base, argc) = (top.regs, top.base, top.argc);
        let this = top.this;
        for p in aliases.as_chunks::<2>().0 {
            let v = match p[1] {
                0 => this,
                1 => RawValue::Object(o),
                i if i - 2 < argc => self.stack[base + (i - 2) as usize],
                _ => RawValue::Undefined,
            };
            self.stack[regs + p[0] as usize] = v;
        }
        self.frames.len() as i64
    }

    /// Pushes the frame of a call optimized code ran inline that no call
    /// site describes (design-jsir.md §14.26: a getter or setter, a
    /// function called through `apply` or `call`): bytecode function
    /// `func` with `this` (bound as a call binds it) and `args`; the top
    /// frame continues after its instruction `call_pc` once the frame
    /// returns. `result`: what the return gives the caller instead of the
    /// returned value (a setter's stored value; `RawValue::Empty`: none).
    /// Returns the number of frames, or an exit code.
    pub fn jit_push_inlined_values(
        &mut self,
        func: RawValue,
        this: RawValue,
        args: &[RawValue],
        call_pc: u32,
        result: RawValue,
    ) -> i64 {
        let Some(o) = func.as_object() else {
            let e = self.type_error("internal error: inlined callee is not a function");
            return self.jit_throw(e);
        };
        let ObjectKind::Function(fd) = &self.obj_for_kind(o).kind else {
            let e = self.type_error("internal error: inlined callee is not a function");
            return self.jit_throw(e);
        };
        let code = fd.code.clone();
        let (env, realm, sm) = (fd.env, fd.realm, fd.script_or_module);
        let this = match this.unpack() {
            _ if code.kind == CodeKind::Arrow || code.strict => this,
            Raw::Undefined | Raw::Null => RawValue::Object(self.realms[realm as usize].global_this),
            Raw::Object(_) => this,
            _ => match self.to_object(&self.shapes.prims.val(&this)) {
                Ok(t) => RawValue::Object(t),
                Err(e) => return self.jit_throw(e),
            },
        };
        let fi = self.frames.len() - 1;
        self.frames[fi].pc = call_pc as usize + 1;
        let num_regs = code.num_regs as usize;
        let base = self.stack.len();
        self.stack.reserve(args.len() + num_regs);
        self.stack.extend_from_slice(args);
        let regs = base + args.len();
        self.stack.resize(regs + num_regs, RawValue::Undefined);
        self.realm = realm;
        self.frames.push(super::ActiveFrame {
            code,
            pc: 0,
            base,
            argc: args.len() as u32,
            regs,
            env,
            env_depth: 0,
            this,
            new_target: RawValue::Undefined,
            func: Some(o),
            realm,
            construct: false,
            resume_return: false,
            script_or_module: sm,
            virt: 0,
            result,
        });
        self.frames.len() as i64
    }

    /// The environment an inlined callee's frame would have (its closure's
    /// environment, `depth` levels up), if `func` is a bytecode function.
    fn jit_fn_env(&self, func: &RawValue, depth: u32) -> Option<crate::value::EnvRef> {
        let o = func.as_object()?;
        let ObjectKind::Function(fd) = &self.obj_for_kind(o).kind else {
            return None;
        };
        let mut e = fd.env;
        for _ in 0..depth {
            e = self.env(e).parent.unwrap_or(e);
        }
        Some(e)
    }

    /// `LdaEnv { depth, slot }` of an inlined callee whose function is
    /// `func` (design-jsir.md §14.24: the callee pushes no environment of
    /// its own, so its frame's environment is the closure's).
    pub fn jit_inlined_env_get(&self, func: &RawValue, depth: u32, slot: u32) -> RawValue {
        match self.jit_fn_env(func, depth) {
            Some(e) => self.env_slot_raw(e, slot),
            None => RawValue::Undefined,
        }
    }

    /// `StaEnv { depth, slot }` of value `v` (a valid raw value of a
    /// register) for an inlined callee whose function is `func`.
    pub fn jit_inlined_env_set(&mut self, func: &RawValue, depth: u32, slot: u32, v: RawValue) {
        if let Some(e) = self.jit_fn_env(func, depth) {
            self.env_slot_set_raw(e, slot, v);
        }
    }

    /// `CreateClosure(c)` of an inlined callee whose function is `func`:
    /// the new closure, or the hole if the constant is not a function.
    pub fn jit_inlined_closure(&mut self, func: &RawValue, c: u32) -> RawValue {
        let Some(o) = func.as_object() else {
            return RawValue::Empty;
        };
        let ObjectKind::Function(fd) = &self.obj_for_kind(o).kind else {
            return RawValue::Empty;
        };
        let (env, sm) = (fd.env, fd.script_or_module);
        let Some(oxide_js_bytecode::code::Constant::Function(code)) =
            fd.code.consts.get(c as usize)
        else {
            return RawValue::Empty;
        };
        let code = code.clone();
        RawValue::Object(self.create_closure(code, env, sm))
    }

    /// The code of the constructor whose handle bits a `New` recorded
    /// (`JitInfo::note_new`), if the object is still a live bytecode
    /// function that `new` runs as a frame (a constructor, not derived).
    pub fn jit_new_target_code(
        &self,
        bits: u64,
    ) -> Option<std::rc::Rc<oxide_js_bytecode::code::CodeBlock>> {
        let o = crate::value::ObjRef::from_bits(bits);
        if !self.is_live_object(o) {
            return None;
        }
        let ObjectKind::Function(fd) = &self.obj_for_kind(o).kind else {
            return None;
        };
        (fd.code.is_constructor && fd.code.kind != CodeKind::DerivedConstructor)
            .then(|| fd.code.clone())
    }

    /// The code of the live bytecode function with handle bits `bits`
    /// (recorded feedback, [`oxide_js_bytecode::code::JitInfo::note_apply`]).
    pub fn jit_function_code(
        &self,
        bits: u64,
    ) -> Option<std::rc::Rc<oxide_js_bytecode::code::CodeBlock>> {
        let o = crate::value::ObjRef::from_bits(bits);
        if !self.is_live_object(o) {
            return None;
        }
        match &self.obj_for_kind(o).kind {
            ObjectKind::Function(fd) => Some(fd.code.clone()),
            _ => None,
        }
    }

    /// The receiver `new func(...)` creates (`OrdinaryCreateFromConstructor`
    /// with `%Object.prototype%` as the default) for a constructor that
    /// optimized code runs inline. `func` is a bytecode constructor (the
    /// code checked it), whose `prototype` is a data property, so no
    /// JavaScript runs.
    pub fn jit_construct_this(&mut self, func: &RawValue) -> RawValue {
        let Some(o) = func.as_object() else {
            return RawValue::Empty;
        };
        match self.ordinary_create_from_constructor(o, |i| i.object_prototype) {
            Ok(t) => RawValue::Object(t),
            Err(_) => RawValue::Empty,
        }
    }

    /// For escape analysis (design-jsir.md §5.4, §14.31), when the
    /// optimizing tier takes its snapshot: the prototype a receiver of
    /// `new` of the constructor with handle bits `bits` gets now (its
    /// `prototype`, else `%Object.prototype%` of its realm, as a raw value
    /// word) and the shape
    /// of an object with that prototype and no properties. `None` if the
    /// object is not a live bytecode function, its `prototype` is not
    /// created yet, or no such shape exists yet. Only reads.
    pub fn jit_receiver_shape(&self, bits: u64) -> Option<(u64, u32)> {
        let o = crate::value::ObjRef::from_bits(bits);
        if !self.is_live_object(o) || o.0.is_compact() || self.proto_pending(o) {
            return None;
        }
        let ob = self.obj_for_kind(o);
        let ObjectKind::Function(fd) = &ob.kind else {
            return None;
        };
        let realm = fd.realm;
        let p = match self
            .obj(o)
            .props
            .get_data(&self.shapes, &self.keys.prototype)
        {
            Some(Value::Object(p)) => p,
            Some(_) => self.realms.get(realm as usize)?.intrinsics.object_prototype,
            None => return None,
        };
        let s = self.shapes.empty_shape_with_proto(Some(p))?;
        Some((RawValue::Object(p).bits(), s))
    }

    /// The prototype `new func(...)` gives its receiver
    /// (`GetPrototypeFromConstructor` with `%Object.prototype%` as the
    /// default; [`Vm::jit_construct_this`] without the allocation): the
    /// object, or the hole if `func` is not an object or the lookup
    /// failed. `func` is a bytecode constructor whose `prototype` is a
    /// data property (no JavaScript runs); its prototype object may be
    /// created here.
    pub fn jit_ctor_proto(&mut self, func: &RawValue) -> RawValue {
        let Some(o) = func.as_object() else {
            return RawValue::Empty;
        };
        match self.get_prototype_from_constructor(o, |i| i.object_prototype) {
            Ok(p) => RawValue::Object(p),
            Err(_) => RawValue::Empty,
        }
    }

    /// Materializes an object that optimized code did not allocate
    /// (design-jsir.md §5.4, §7.1: a sunk allocation, when compiled code
    /// leaves): the receiver `new` of constructor `ctor` would have created
    /// with prototype `proto` (allocated as [`Vm::jit_construct_this`]
    /// does, sized by the constructor's receiver site), then the
    /// properties of shape `shape` defined in order as writable,
    /// enumerable, configurable data properties, each with the word at
    /// its slot in `words` (valid raw values). The VM chooses the
    /// representation (compact or not, dictionary mode) as for any object
    /// built that way. No JavaScript runs; allocation never collects.
    /// Returns the object, or `undefined` if `proto` is not an object.
    pub fn jit_materialize_receiver(
        &mut self,
        ctor: RawValue,
        proto: RawValue,
        shape: u32,
        words: &[RawValue],
    ) -> RawValue {
        let Some(p) = proto.as_object() else {
            return RawValue::Undefined;
        };
        let code = match ctor.as_object() {
            Some(c) if self.is_live_object(c) => match &self.obj_for_kind(c).kind {
                ObjectKind::Function(fd) => Some(fd.code.clone()),
                _ => None,
            },
            _ => None,
        };
        let o = match code {
            Some(code) => self.new_receiver(&code, p),
            None => self.alloc(crate::object::JsObject::new(Some(p), ObjectKind::Ordinary)),
        };
        self.jit_define_shape_props(o, shape, words);
        RawValue::Object(o)
    }

    /// Defines on fresh ordinary object `o` the properties of shape
    /// `shape`, in order, as writable, enumerable, configurable data
    /// properties with the words at their slots in `words`.
    fn jit_define_shape_props(&mut self, o: crate::value::ObjRef, shape: u32, words: &[RawValue]) {
        let props: Vec<(crate::value::PropertyKey, u32)> = self
            .shapes
            .shape_props(shape)
            .iter()
            .enumerate()
            .map(|(pos, (k, _))| (k.clone(), self.shapes.shape_slot(shape, pos as u32)))
            .collect();
        for (k, slot) in props {
            let w = words
                .get(slot as usize)
                .copied()
                .unwrap_or(RawValue::Undefined);
            let v = self.val(&w);
            let _ = self.create_data_property(o, k, v);
        }
    }

    /// [`Vm::jit_push_inlined`] for a `new` that optimized code ran inline:
    /// pushes the constructor's frame for the `New` at `op` (`op.this`
    /// unused) as a construct frame with receiver `this` and `new.target`
    /// the constructor.
    pub fn jit_push_inlined_construct(&mut self, op: &JitCallOp, this: RawValue) -> i64 {
        let fi = self.frames.len() - 1;
        let rb = self.frames[fi].regs;
        let Some(o) = self.stack[rb + op.callee as usize].as_object() else {
            let e = self.type_error("internal error: inlined constructor is not a function");
            return self.jit_throw(e);
        };
        if !matches!(self.obj_for_kind(o).kind, ObjectKind::Function(_)) {
            let e = self.type_error("internal error: inlined constructor is not a function");
            return self.jit_throw(e);
        }
        self.frames[fi].pc = op.pc as usize + 1;
        self.jit_push_frame(rb, op, o, this);
        let top = self.frames.len() - 1;
        self.frames[top].construct = true;
        self.frames[top].new_target = RawValue::Object(o);
        self.frames.len() as i64
    }

    /// Whether nothing on `o`'s prototype chain can have indexed
    /// properties (ordinary objects and Arrays with no elements).
    fn jit_protos_without_elements(&self, o: crate::value::ObjRef) -> bool {
        let mut cur = self.obj(o).proto;
        let mut depth = 0;
        while let Some(c) = cur {
            depth += 1;
            let ob = self.obj(c);
            if depth > 100
                || !matches!(ob.kind, ObjectKind::Ordinary | ObjectKind::Array { .. })
                || !ob.props.dense().is_some_and(Vec::is_empty)
            {
                return false;
            }
            cur = ob.proto;
        }
        true
    }

    /// `GetKeyed` of an inlined callee after a miss of compiled code's
    /// dense path, without a frame (design-jsir.md §14.24): an index of an
    /// ordinary object or Array with dense elements (a hole or an index past
    /// them is `undefined` when no prototype can have indexed properties),
    /// an in-bounds element of a typed array other than the BigInt kinds,
    /// the `length` of an Array, a typed array or a string, or a string key
    /// the keyed site `site` or the keyed megamorphic cache answers (or
    /// that is an array index, as the index). `None`: the VM must run the
    /// instruction (getters, exotic objects, other keys). Runs no
    /// JavaScript and allocates nothing.
    pub fn jit_inlined_get_keyed(
        &mut self,
        site: Option<&KeyedCache>,
        recv: RawValue,
        key: RawValue,
    ) -> Option<RawValue> {
        if let Raw::String(p) = key.unpack()
            && self.shapes.prims.str(p).len() == 6
            && self.shapes.prims.str(p).eq_str("length")
            && let Some(n) = self.jit_length(recv)
        {
            return Some(n);
        }
        let Some(o) = recv.as_object() else {
            return self.jit_string_unit(recv, key);
        };
        if let Some(n) = key.as_number() {
            let i = n as usize;
            // 2^32 - 1 and above are property names, not indexes.
            if i as f64 != n || n < 0.0 || i >= u32::MAX as usize {
                return None;
            }
            return self.jit_element_get(o, i);
        }
        let saved = self.acc;
        let hit = site.is_some_and(|s| self.jit_keyed_string_load(s, recv, key));
        let v = self.acc;
        self.acc = saved;
        if hit {
            return Some(v);
        }
        // A string that is an array index (objects used as maps of ids):
        // the element.
        match key.unpack() {
            Raw::String(p) => {
                let i = self.shapes.prims.str(p).as_array_index()?;
                self.jit_element_get(o, i as usize)
            }
            _ => None,
        }
    }

    /// `recv.length` of an Array, a typed array (with the built-in getter)
    /// or a primitive string.
    fn jit_length(&mut self, recv: RawValue) -> Option<RawValue> {
        if let Raw::String(p) = recv.unpack() {
            let n = self.shapes.prims.str(p).len();
            return u32::try_from(n).ok().map(RawValue::uint);
        }
        let o = recv.as_object()?;
        if let ObjectKind::Array { length, .. } = self.obj_for_kind(o).kind {
            return Some(RawValue::uint(length));
        }
        let n = self.typed_length_fast(o)?;
        u32::try_from(n).ok().map(RawValue::uint)
    }

    /// `s[i]` for a primitive string `recv` and an index `key` inside it:
    /// the one-unit string there (the shared one below 256). `None` for
    /// any other receiver or key, and past the end (the prototype chain
    /// may answer). Runs no JavaScript; the result is a new entry of the
    /// primitive table, as a concatenation's is.
    fn jit_string_unit(&mut self, recv: RawValue, key: RawValue) -> Option<RawValue> {
        let Raw::String(p) = recv.unpack() else {
            return None;
        };
        let n = key.as_number()?;
        let i = n as usize;
        if i as f64 != n || n < 0.0 {
            return None;
        }
        let s = self.shapes.prims.str(p);
        if i >= s.len() {
            return None;
        }
        let u = *s.units().get(i)?;
        let c = Value::String(crate::value::JsStr::from_unit(u));
        Some(self.shapes.prims.raw(&c))
    }

    /// Element `i` of object `o` for [`Vm::jit_inlined_get_keyed`].
    fn jit_element_get(&self, o: crate::value::ObjRef, i: usize) -> Option<RawValue> {
        let ob = self.obj(o);
        match ob.kind {
            ObjectKind::Ordinary | ObjectKind::Array { .. } => {}
            // An arguments object: the parameter mapped to the index, else
            // as an ordinary object.
            ObjectKind::Arguments(ref a) => {
                if i >= u32::MAX as usize {
                    return None;
                }
                if let Some(a) = a
                    && let Some(slot) = a.slot(i as u32)
                {
                    let v = self.env_slot_raw(a.env, slot);
                    return (!matches!(v, RawValue::Empty)).then_some(v);
                }
            }
            // An in-bounds element of a typed array (not BigInt kinds:
            // their values would allocate).
            _ => {
                return self
                    .typed_get_fast(&ob, i)
                    .and_then(|v| RawValue::plain(&v));
            }
        }
        let found = match &ob.props.elements {
            crate::shape::Elements::Dense(d) => match d.get(i) {
                Some(v) if !matches!(*v, RawValue::Empty) => return Some(*v),
                _ => false,
            },
            // Sparse elements: a data property's value; an accessor is
            // the VM's to call.
            crate::shape::Elements::Sparse(m) => match m.get(&u32::try_from(i).ok()?) {
                Some((_, crate::shape::RawSlot::Data(v))) => return Some(*v),
                Some(_) => true,
                None => false,
            },
        };
        (!found && self.jit_protos_without_elements(o)).then_some(RawValue::Undefined)
    }

    /// `SetKeyed` of value `v` by an inlined callee after a miss of
    /// compiled code's dense path, without a frame: an existing dense
    /// element or a hole below the `length` of an extensible Array, or an append at the `length` of an extensible Array with
    /// dense elements and a writable `length` when no prototype can have
    /// indexed properties; a string key as [`Vm::jit_keyed_string_store`].
    /// Returns whether it stored (else the VM runs the instruction). Runs
    /// no JavaScript.
    pub fn jit_inlined_set_keyed(&mut self, recv: RawValue, key: RawValue, v: RawValue) -> bool {
        if key.is_string() {
            return self.jit_keyed_string_store(recv, key, v);
        }
        let (Some(o), Some(n)) = (recv.as_object(), key.as_number()) else {
            return false;
        };
        let i = n as usize;
        if i as f64 != n || n < 0.0 || i >= i32::MAX as usize {
            return false;
        }
        let ob = self.obj(o);
        if !ob.extensible {
            return false;
        }
        let Some(d) = ob.props.dense() else {
            return false;
        };
        let (len, append) = match ob.kind {
            ObjectKind::Array {
                length,
                length_writable,
            } => (
                length as usize,
                length_writable && i == length as usize && d.len() == i,
            ),
            // An ordinary object: a present element, or the one after the
            // last (dense elements have the default attributes).
            ObjectKind::Ordinary if !o.is_compact() => (d.len(), d.len() == i),
            _ => return false,
        };
        let present = i < len && d.get(i).is_some_and(|x| !matches!(*x, RawValue::Empty));
        // A hole below `length` (`new Array(n)`), filled like an append.
        let hole = i < len && !present && i < d.len() + 1024;
        if !present && !((append || hole) && self.jit_protos_without_elements(o)) {
            return false;
        }
        let val = self.shapes.prims.val(&v);
        let r = self.shapes.prims.raw_heap(&val);
        let ob = self.obj_mut_storing(o, &val);
        let Some(d) = ob.props.dense_mut() else {
            return false;
        };
        if i < d.len() {
            d[i] = r;
            return true;
        }
        if hole {
            // Below `length`: the elements up to it are holes.
            d.resize(i, RawValue::Empty);
            d.push(r);
            return true;
        }
        d.push(r);
        let new_len = d.len() as u32;
        if let ObjectKind::Array { length, .. } = &mut ob.kind {
            *length = new_len;
        }
        true
    }

    /// Whether `InitFields` of class constructor `func` does nothing (the
    /// class has neither instance fields nor private methods): optimized
    /// code running the constructor inline skips it.
    pub fn jit_no_instance_elements(&self, func: &RawValue) -> bool {
        let Some(o) = func.as_object() else {
            return false;
        };
        match &self.obj_for_kind(o).kind {
            ObjectKind::Function(fd) => fd
                .class
                .as_ref()
                .is_none_or(|c| c.private_methods.is_empty() && c.fields.is_none()),
            _ => false,
        }
    }

    /// Sets the top frame's pc (compiled code that materialized inlined
    /// frames leaves with `EXIT_FRAMES` instead of a pc of its own frame).
    pub fn jit_set_top_pc(&mut self, pc: usize) {
        if let Some(f) = self.frames.last_mut() {
            f.pc = pc;
        }
    }

    /// Pops the `levels` frames [`Vm::jit_push_inlined`] pushed for an
    /// instruction of inlined code the VM ran (`rt::h_exec_inlined`), with
    /// the values they left on the value stack; the accumulator (the
    /// instruction's result) stays. The frame below continues in its
    /// compiled code as if the inlined calls were still running.
    pub fn jit_pop_inlined(&mut self, levels: usize) {
        for _ in 0..levels {
            let Some(f) = self.frames.pop() else {
                return;
            };
            self.stack.truncate(f.base);
        }
        if let Some(caller) = self.frames.last() {
            self.realm = caller.realm;
        }
    }

    /// Finishes a direct call whose callee's compiled code returned (exit
    /// code with [`RETURN_BIT`]): pops the callee's frame (the top one) and
    /// leaves the result in the accumulator.
    pub fn jit_pop_return(&mut self) {
        let v = self.acc_val();
        let Some(f) = self.frames.pop() else {
            return;
        };
        self.stack.truncate(f.base);
        if f.construct && !v.is_object() {
            self.acc = f.this;
        } else if !matches!(f.result, RawValue::Empty) {
            self.acc = f.result;
        } else {
            self.set_acc(&v);
        }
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
        let r = if crate::vm::interp_profile::on() {
            use crate::vm::interp_profile as prof;
            let o = prof::set_origin(prof::ORIGIN_NESTED);
            let r = self.interpret(entry, None, roots_mark);
            prof::set_origin(o);
            r
        } else {
            self.interpret(entry, None, roots_mark)
        };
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
                self.set_acc(&v);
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

    /// After a call out of inlined code with lazy inlined frames
    /// (design-jsir.md §14.25, §14.32.1) ended with [`EXIT_THROW`] while
    /// frames of the callee (from index `entry` up) are still on the stack:
    /// compiled code passes an exception up as an exit code without running
    /// the handlers of the frames it leaves, and the interpreter unwinds from
    /// the top frame later. Those frames would then continue in the
    /// interpreter, and the callee would return into the caller's frame past
    /// virtual frames that exist nowhere else. So the frames from `entry` up
    /// are unwound here: a handler among them continues its frame nested
    /// until the callee returns (its pc in the caller is returned, the
    /// result in the accumulator); otherwise they are popped and
    /// [`EXIT_THROW`] is returned with only the compiled frame left (the
    /// inlined callees have no handlers).
    pub fn jit_unwind_nested(&mut self, entry: usize) -> i64 {
        if self.frames.len() <= entry {
            return EXIT_THROW;
        }
        let Some(t) = self.jit_pending.take() else {
            let e = self.type_error("internal error: lost JIT exception");
            return self.jit_throw(e);
        };
        match self.unwind(entry, t) {
            Ok(()) => self.jit_interpret_nested(entry),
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

    /// `GetNamed` for compiled code after its site missed: a data property
    /// (own, prototype or missing) the megamorphic cache answers for
    /// receiver `recv` and name `name` (a string constant), into the
    /// accumulator; the entry is installed in the site as by the VM's
    /// lookup. Returns false (nothing read) for anything else. Runs no
    /// JavaScript and allocates nothing.
    pub fn jit_mega_load(&mut self, site: &InlineCache, recv: RawValue, name: RawValue) -> bool {
        let Some(o) = recv.as_object() else {
            return false;
        };
        let Value::String(nm) = self.shapes.prims.val(&name) else {
            return false;
        };
        let (ob, guard) = self.recv_view(o);
        if guard == crate::shape::DICT_GUARD {
            return false;
        }
        let Some(ic::LoadHit::Raw(v)) = self.mega_load(site, o, &ob, guard, &nm, false) else {
            return false;
        };
        if crate::icstats::on() {
            crate::icstats::count(crate::icstats::C::LoadMegaFast);
        }
        if crate::icstats::verify() {
            let key = crate::value::PropertyKey::String(nm);
            self.ic_verify_load(o, &key, &ic::LoadHit::Raw(v));
        }
        self.acc = v;
        true
    }

    /// `GetKeyed` for compiled code after its inline element paths: a data
    /// property that keyed site `site` or the keyed megamorphic cache
    /// answers for receiver `recv` and string key `key` (not an array
    /// index), into the accumulator. Returns false (nothing read) for
    /// anything else. Runs no JavaScript and allocates nothing.
    pub fn jit_keyed_string_load(
        &mut self,
        site: &KeyedCache,
        recv: RawValue,
        key: RawValue,
    ) -> bool {
        let (Some(o), Raw::String(p)) = (recv.as_object(), key.unpack()) else {
            if crate::icstats::on() {
                let d = self.keyed_kind(&recv, &key);
                crate::icstats::named(crate::icstats::C::JitKeyedStrMiss, &d);
            }
            return false;
        };
        if !crate::icstats::knobs().keyed {
            return false;
        }
        // The key is read in place (no handle cloned). No array index
        // test first: the site and the keyed megamorphic cache only hold
        // keys that are not array indices (`Vm::get_keyed_string` fills
        // them after that test), and an entry matches the very string.
        let s = self.shapes.prims.str(p);
        let hit = if s.len() == 6
            && s.eq_str("length")
            && matches!(self.obj(o).kind, ObjectKind::Array { .. })
        {
            None
        } else {
            self.keyed_site_load(site, o, s).or_else(|| {
                // An own data property of an object in dictionary mode (a
                // map of many keys), which the cache does not hold.
                let ob = self.obj(o);
                if !matches!(ob.kind, ObjectKind::Ordinary) {
                    return None;
                }
                let key = crate::value::PropertyKey::String(s.clone());
                match ob.props.dict_entry(ob.props.dict_find(&key)?)? {
                    (_, crate::shape::RawSlot::Data(v)) => Some(ic::LoadHit::Raw(*v)),
                    _ => None,
                }
            })
        };
        let Some(ic::LoadHit::Raw(v)) = hit else {
            if crate::icstats::on() {
                let d = self.keyed_kind(&recv, &key);
                crate::icstats::named(crate::icstats::C::JitKeyedStrMiss, &d);
            }
            return false;
        };
        if crate::icstats::on() {
            crate::icstats::count(crate::icstats::C::KeyedGetStringJit);
        }
        if crate::icstats::verify() {
            let s = self.shapes.prims.str(p).clone();
            debug_assert!(s.as_array_index().is_none());
            let key = crate::value::PropertyKey::String(s);
            self.ic_verify_load(o, &key, &ic::LoadHit::Raw(v));
        }
        self.acc = v;
        true
    }

    /// Strict equality of raw values `a` and `b` for compiled code
    /// (`h_strict_eq`: strings and BigInts in different entries of the
    /// primitive table). Strings are compared in place, without cloning
    /// their handles: by length first, then by code units.
    pub fn jit_strict_eq(&self, a: RawValue, b: RawValue) -> bool {
        if let (Raw::String(x), Raw::String(y)) = (a.unpack(), b.unpack()) {
            let (x, y) = (self.shapes.prims.str(x), self.shapes.prims.str(y));
            let eq = x.len() == y.len() && x == y;
            if crate::icstats::on() {
                let d = match (eq, x.len() == y.len()) {
                    (true, _) => "str-equal",
                    (false, true) => "str-same-length",
                    (false, false) => "str-other-length",
                };
                crate::icstats::named(crate::icstats::C::JitStrictEq, d);
            }
            return eq;
        }
        if crate::icstats::on() {
            crate::icstats::named(crate::icstats::C::JitStrictEq, "other");
        }
        crate::conv::strict_equals(&self.shapes.prims.val(&a), &self.shapes.prims.val(&b))
    }

    /// `GetNamed` at a site that resolved to an accessor, for compiled
    /// code: what the site, its polymorphic entries or the megamorphic
    /// cache answer (DOM attributes of several interfaces share a site
    /// through the latter), a native getter (a WebIDL attribute) called
    /// directly, a data property read; otherwise as [`Vm::jit_get_named`].
    pub fn jit_get_accessor(&mut self, pc: u32, obj: u32, name: u32, site: &InlineCache) -> i64 {
        let fi = self.frames.len() - 1;
        let rb = self.frames[fi].regs;
        let Some(o) = self.stack[rb + obj as usize].as_object() else {
            return self.jit_get_named(pc, obj, name, site);
        };
        // A typed array's `length` (gbemu: sites that see several element
        // kinds miss the site and its PIC): no lookup, no getter call.
        if matches!(self.obj_for_kind(o).kind, ObjectKind::TypedArray(_))
            && matches!(&self.frames[fi].code.consts[name as usize],
                oxide_js_bytecode::code::Constant::String(s) if s.eq_str("length"))
            && let Some(n) = self.typed_length_fast(o)
        {
            self.set_acc(&Value::Number(n as f64));
            return pc as i64 + 1;
        }
        let hit = self.site_load(fi, o, name, site, false);
        if let Some(ic::LoadHit::Raw(v)) = hit {
            self.acc = v;
            return pc as i64 + 1;
        }
        if let Some(ic::LoadHit::Getter(Some(g))) = hit
            && crate::icstats::knobs().native_accessor
            && let ObjectKind::Native(n) = &self.obj(g).kind
        {
            let (f, realm) = (n.f, n.realm);
            if crate::icstats::on() {
                crate::icstats::count(crate::icstats::C::GetterNativeDirect);
            }
            self.frames[fi].pc = pc as usize + 1;
            // As in `call_getter`: the getter stays alive if it redefines
            // its own property; the receiver stays in its register.
            self.roots.push(Value::Object(g));
            let r = self.call_native_rooted(g, f, realm, Value::Object(o), &[]);
            return match r {
                Ok(v) => {
                    self.set_acc(&v);
                    pc as i64 + 1
                }
                Err(e) => {
                    self.jit_pending = Some(e);
                    EXIT_THROW
                }
            };
        }
        if let Some(ic::LoadHit::Getter(g)) = hit {
            // A bytecode getter (a class's `get x()`), a missing getter or
            // another callable: called from here, not by looking the site
            // up again in `jit_get_named`.
            if crate::icstats::on()
                && g.is_some_and(|g| matches!(self.obj(g).kind, ObjectKind::Function(_)))
            {
                crate::icstats::count(crate::icstats::C::GetterJitBytecode);
            }
            self.frames[fi].pc = pc as usize + 1;
            let r = self.call_getter(g, Value::Object(o));
            return self.jit_getter_flow(pc, r);
        }
        self.jit_get_named(pc, obj, name, site)
    }

    /// Finishes a getter call of `GetNamed` at `pc` (see
    /// [`Vm::jit_flow`]): a pushed frame runs as a callee.
    fn jit_getter_flow(&mut self, pc: u32, r: JsResult<bool>) -> i64 {
        match r {
            Ok(true) => self.jit_callee(),
            Ok(false) => i64::from(pc) + 1,
            Err(e) => self.jit_throw(e),
        }
    }

    /// `GetNamed { obj, name }` at `pc` of the top frame whose site's
    /// guards compiled code checked itself (a prototype accessor of a
    /// plain receiver, `ic::kind::PROTO_ACCESSOR`): calls the getter word
    /// `getter` it read from the holder (a function, or `undefined` for an
    /// accessor without a getter) with the receiver in register `obj`. No
    /// lookup, no site read: the getter is the one the receiver's
    /// `[[Get]]` finds (the shapes the code compared fix it). The result
    /// goes to the accumulator; returns the next pc or an exit code.
    pub fn jit_call_getter(&mut self, pc: u32, obj: u32, name: u32, getter: u64) -> i64 {
        let fi = self.frames.len() - 1;
        let rb = self.frames[fi].regs;
        let recv = self.stack[rb + obj as usize];
        let g = RawValue::from_word(getter).as_object();
        if crate::icstats::on() {
            crate::icstats::count(crate::icstats::C::GetterJitInline);
        }
        if crate::icstats::verify()
            && let Some(o) = recv.as_object()
        {
            let key = self.key_const(fi, name);
            self.ic_verify_load(o, &key, &ic::LoadHit::Getter(g));
        }
        let recv = self.shapes.prims.val(&recv);
        self.frames[fi].pc = pc as usize + 1;
        let r = self.call_getter(g, recv);
        self.jit_getter_flow(pc, r)
    }

    /// `GetNamed` for compiled code after its site's inline paths and fast
    /// helper missed: a data property that the site (any kind, the
    /// extended ones included), its polymorphic entries or the megamorphic
    /// cache answer for object receiver `recv` (`site_load`, with the name
    /// read from constant `name` of the top frame's code: the shared stubs
    /// have no constant pool), into the accumulator. Returns false
    /// (nothing read) for anything else. Runs no JavaScript and allocates
    /// nothing.
    pub fn jit_mega_load_name(&mut self, site: &InlineCache, recv: RawValue, name: u32) -> bool {
        let fi = self.frames.len() - 1;
        let Some(o) = recv.as_object() else {
            return false;
        };
        if !matches!(
            self.frames[fi].code.consts.get(name as usize),
            Some(Constant::String(_))
        ) {
            return false;
        }
        let Some(ic::LoadHit::Raw(v)) = self.site_load(fi, o, name, site, false) else {
            return false;
        };
        if crate::icstats::on() {
            crate::icstats::count(crate::icstats::C::LoadMegaFast);
        }
        self.acc = v;
        true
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

    /// `GetKeyed { obj, .. }` at `pc` of the top frame, with its keyed
    /// site (see [`Vm::jit_get_named`]).
    pub fn jit_get_keyed(&mut self, pc: u32, obj: u32, site: &KeyedCache) -> i64 {
        let fi = self.frames.len() - 1;
        let rb = self.frames[fi].regs;
        self.frames[fi].pc = pc as usize + 1;
        let r = self.jit_get_keyed_in(fi, rb, obj, site);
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
    /// cannot throw except for BigInt mixing), or an `instanceof` that
    /// [`Vm::instance_of_cached`] answers: returns whether the result is in
    /// the accumulator (false: [`Vm::jit_exec`] runs it).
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
        if !l.is_number() || !r.is_number() {
            f.code
                .jit
                .note(pc as usize, JitInfo::SEEN | JitInfo::SEEN_NON_NUMBER);
        }
        if op == BinOp::InstanceOf {
            // A plain function's default `@@hasInstance`, its `prototype`
            // cached by shape (`Vm::instance_of_cached`).
            let (v, t) = (l.as_object(), r.as_object());
            let Some(b) = t.and_then(|t| self.instance_of_cached(v, t)) else {
                return false;
            };
            self.acc = RawValue::Bool(b);
            return true;
        }
        if op == BinOp::In {
            // A string or index key in an ordinary object or Array whose
            // prototypes are ordinary too: lookups only.
            let (k, o) = (*l, r.as_object());
            let Some(b) = o.and_then(|o| self.has_property_plain(k, o)) else {
                return false;
            };
            self.acc = RawValue::Bool(b);
            return true;
        }
        let complex =
            |v: &RawValue| matches!(v.unpack(), Raw::Object(_) | Raw::Symbol(_) | Raw::Empty);
        if complex(l) || complex(r) || matches!(op, BinOp::In | BinOp::InstanceOf) {
            return false;
        }
        let (l, r) = (*l, *r);
        if let Some(v) = self.string_binary(op, l, r) {
            self.acc = v;
            return true;
        }
        let (l, r) = (self.shapes.prims.val(&l), self.shapes.prims.val(&r));
        match self.binary_op(op, &l, &r) {
            Ok(v) => {
                self.set_acc(&v);
                true
            }
            Err(_) => false,
        }
    }

    /// `key in o` for a string or an index `key` when `o` and every object
    /// of its prototype chain down to the holder are ordinary objects or
    /// Arrays: `[[HasProperty]]` by plain lookups. `None` when anything on
    /// the way answers for itself (proxies, typed arrays, host objects,
    /// functions with properties made on demand, an Array's `length`) or
    /// the key needs converting.
    fn has_property_plain(&self, key: RawValue, o: crate::value::ObjRef) -> Option<bool> {
        let key = match key.unpack() {
            Raw::String(p) => {
                let s = self.shapes.prims.str(p);
                match s.as_array_index() {
                    Some(i) => PropertyKey::Index(i),
                    None => PropertyKey::String(s.clone()),
                }
            }
            _ => {
                let n = key.as_number()?;
                let i = n as u32;
                if f64::from(i) != n || i == u32::MAX {
                    return None;
                }
                PropertyKey::Index(i)
            }
        };
        let length = matches!(&key, PropertyKey::String(s) if s.eq_str("length"));
        let mut cur = o;
        for _ in 0..64 {
            let ob = self.obj(cur);
            match ob.kind {
                ObjectKind::Ordinary => {}
                ObjectKind::Array { .. } if !length => {}
                _ => return None,
            }
            if ob.props.contains(&self.shapes, &key) {
                return Some(true);
            }
            match ob.proto {
                Some(p) => cur = p,
                None => return Some(false),
            }
        }
        None
    }

    /// `GetNamed` on a primitive receiver through a hit of its site only
    /// (a string's `length`, a method of a primitive's prototype): returns
    /// whether the value is now in the accumulator.
    pub fn jit_prim_hit(&mut self, site: &InlineCache, recv: RawValue) -> bool {
        if let Some(n) = self.ic_prim_length_raw(site, recv) {
            self.acc = n;
            return true;
        }
        match self.ic_prim_load_raw(site, recv) {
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
                self.set_acc(&v);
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
        let v = self.acc_val();
        self.ic_global_store(site, realm, &v)
    }

    /// `LdaEnv { depth, slot }` of the top frame (cannot throw).
    pub fn jit_lda_env(&mut self, depth: u32, slot: u32) {
        let fi = self.frames.len() - 1;
        let e = self.env_at(fi, depth);
        self.acc = self.env_slot_raw(e, slot);
    }

    /// Marks the primitive table entry of `r` (if any) escaped: compiled
    /// code stored it into raw heap storage, through the write barrier
    /// (old cells receiving one are remembered; `docs/design-optjit.md`
    /// §16.5).
    #[inline]
    pub fn jit_escape(&mut self, r: &RawValue) {
        if let Some(p) = r.prim() {
            self.shapes.prims.escape(p);
        }
    }

    /// `StaEnv { depth, slot }` of the top frame (cannot throw).
    pub fn jit_sta_env(&mut self, depth: u32, slot: u32) {
        let fi = self.frames.len() - 1;
        let e = self.env_at(fi, depth);
        let r = self.acc;
        self.env_slot_set_raw(e, slot, r);
    }

    fn jit_get_keyed_in(
        &mut self,
        fi: usize,
        rb: usize,
        obj: u32,
        site: &KeyedCache,
    ) -> JsResult<Flow> {
        if let (Some(o), Some(n)) = (
            self.stack[rb + obj as usize].as_object(),
            self.acc.as_number(),
        ) {
            let i = n as usize;
            if i as f64 == n {
                let ob = self.obj(o);
                if matches!(ob.kind, ObjectKind::Array { .. } | ObjectKind::Ordinary) {
                    if let Some(d) = ob.props.dense()
                        && let Some(&v) = d.get(i)
                        && !matches!(v, RawValue::Empty)
                    {
                        self.acc = v;
                        return Ok(Flow::Next);
                    }
                } else if let Some(v) = self.typed_get_fast(&ob, i) {
                    self.set_acc(&v);
                    return Ok(Flow::Next);
                }
            }
        }
        self.note_dense_miss(fi);
        if crate::icstats::on() {
            let d = self.keyed_kind(&self.stack[rb + obj as usize], &self.acc);
            crate::icstats::named(crate::icstats::C::JitKeyedGet, &d);
        }
        let o = self.shapes.prims.val(&self.stack[rb + obj as usize]);
        let k = self.acc_val();
        let v = self.get_keyed(&o, &k, site)?;
        self.set_acc(&v);
        Ok(Flow::Next)
    }

    fn jit_set_keyed_in(&mut self, fi: usize, rb: usize, obj: u32, key: u32) -> JsResult<Flow> {
        if let (Some(o), Some(n)) = (
            self.stack[rb + obj as usize].as_object(),
            self.stack[rb + key as usize].as_number(),
        ) {
            let i = n as usize;
            if i as f64 == n {
                if let Some(x) = self.acc.as_number()
                    && self.typed_set_fast(o, i, x)
                {
                    return Ok(Flow::Next);
                }
                let r = self.acc;
                if !o.is_compact()
                    && let crate::heap::Cell::Object(ob) = self.cell_mut_storing_raw(o.0, &r)
                    && let ObjectKind::Array { length, .. } = ob.kind
                    && i < length as usize
                    && ob.extensible
                    && let Some(d) = ob.props.dense_mut()
                    && let Some(slot) = d.get_mut(i)
                    && !slot.is_empty()
                {
                    *slot = r;
                    return Ok(Flow::Next);
                }
            }
        }
        self.note_dense_miss(fi);
        if crate::icstats::on() {
            let d = self.keyed_kind(
                &self.stack[rb + obj as usize],
                &self.stack[rb + key as usize],
            );
            crate::icstats::named(crate::icstats::C::JitKeyedSet, &d);
        }
        let o = self.shapes.prims.val(&self.stack[rb + obj as usize]);
        let k = self.shapes.prims.val(&self.stack[rb + key as usize]);
        let v = self.acc_val();
        let strict = self.frames[fi].code.strict;
        self.set_keyed(&o, &k, v, strict)?;
        Ok(Flow::Next)
    }

    /// `OXJS_IC_STATS` detail of a keyed access compiled code sent to the
    /// VM: the receiver's kind and the key's.
    #[cold]
    fn keyed_kind(&self, recv: &RawValue, key: &RawValue) -> String {
        let r = match recv.as_object() {
            None => "prim",
            Some(o) => {
                let ob = self.obj_for_kind(o);
                match &ob.kind {
                    ObjectKind::Array { .. } => {
                        if ob.props.dense().is_some() {
                            "array"
                        } else {
                            "array-sparse"
                        }
                    }
                    ObjectKind::Ordinary => {
                        if ob.props.is_dict() {
                            "ordinary-dict"
                        } else {
                            "ordinary"
                        }
                    }
                    ObjectKind::Host(_) => "host",
                    ObjectKind::Native(_) | ObjectKind::Function(_) => "function",
                    ObjectKind::Arguments(_) => "arguments",
                    ObjectKind::TypedArray(_) => "typed",
                    ObjectKind::Map(_) | ObjectKind::Set(_) => "map-set",
                    ObjectKind::Proxy(_) => "proxy",
                    _ => "other",
                }
            }
        };
        let k = if let Some(n) = key.as_number() {
            let len = recv
                .as_object()
                .and_then(|o| match self.obj_for_kind(o).kind {
                    ObjectKind::Array { length, .. } => Some(f64::from(length)),
                    _ => None,
                });
            if n.fract() != 0.0 || n < 0.0 {
                "num-frac"
            } else {
                match len {
                    Some(l) if n == l => "int-append",
                    Some(l) if n > l => "int-beyond",
                    Some(_) => "int-in",
                    None => "int",
                }
            }
        } else {
            match self.shapes.prims.val(key) {
                Value::String(s) if s.as_array_index().is_some() => "str-index",
                Value::String(_) => "str",
                Value::Symbol(_) => "sym",
                _ => "other",
            }
        };
        format!("{r}/{k}")
    }

    /// Records [`JitInfo::SEEN_DENSE_MISS`] for the element access frame
    /// `fi` is executing (its pc is already past it).
    fn note_dense_miss(&self, fi: usize) {
        let f = &self.frames[fi];
        f.code
            .jit
            .note(f.pc.wrapping_sub(1), JitInfo::SEEN_DENSE_MISS);
    }

    fn jit_get_named_in(
        &mut self,
        fi: usize,
        rb: usize,
        obj: u32,
        name: u32,
        site: &InlineCache,
    ) -> JsResult<Flow> {
        if let Some(o) = &self.stack[rb + obj as usize].as_object() {
            let h = site.0[0].get();
            let (ob, guard) = self.recv_view(*o);
            if guard == ic::head_shape(h)
                && ic::head_kind(h) == ic::kind::OWN_DATA
                && ic::receiver_ok(h, &ob)
                && let Some(v) = self.slot_of(*o, ic::head_slot(h))
            {
                if crate::icstats::on() {
                    crate::icstats::count(crate::icstats::C::LoadOwn);
                }
                self.acc = v;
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
        if let Some(o) = &self.stack[rb + obj as usize].as_object() {
            let o = *o;
            let h = site.0[0].get();
            let (ob, guard) = self.recv_view(o);
            if guard == ic::head_shape(h)
                && ic::head_kind(h) == ic::kind::OWN_DATA
                && ic::store_ok(h, &ob)
            {
                drop(ob);
                let r = self.acc;
                if self.obj_set_slot_raw(o, ic::head_slot(h), r) {
                    if crate::icstats::on() {
                        crate::icstats::count(crate::icstats::C::StoreOwn);
                    }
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
            self.set_acc(&v);
            return Ok(Flow::Next);
        }
        let n = self.const_str(fi, name);
        let v = self.global_get(fi, &n, false)?;
        self.set_acc(&v);
        self.ic_fill_global(site, realm, &n, false);
        Ok(Flow::Next)
    }

    fn jit_sta_global_in(&mut self, fi: usize, name: u32, site: &InlineCache) -> JsResult<Flow> {
        let realm = self.frames[fi].realm;
        let v = self.acc_val();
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
            return Ok(self.shapes.prims.val(&v));
        }
        self.binary_op(op, l, r)
    }
}
