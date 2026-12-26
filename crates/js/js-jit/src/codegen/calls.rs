//! Calls between compiled functions in machine code.
//!
//! A `Call` instruction's site ([`crate::rt::CallSite`]) holds a template
//! of the frame record the VM pushed when the site last called a compiled
//! bytecode function (see [`oxide_js_vm::jit::JitFrameLayout`]). While the
//! callee has the same code (and realm), compiled code performs the whole
//! call itself:
//!
//! 1. guards: the callee is a live bytecode function object whose code and
//!    realm are the template's, `this` binds without conversion, the step
//!    budget is not exhausted, the native stack is above the context's
//!    floor and the frame and value vectors have room (no reallocation in
//!    machine code);
//! 2. push: stores the caller's pc, copies the template into the frame
//!    vector and patches the per-call fields (`base`, `argc`, `regs`,
//!    `this`, `env`, `func`, `script_or_module`), increments the code's
//!    reference count, copies the arguments (reference-counted ones through
//!    a helper) and fills the registers with `undefined`;
//! 3. calls the callee's compiled entry directly with the same context
//!    block, pointed at the new frame;
//! 4. on a return, pops the frame in machine code (dropping the values the
//!    callee left on the stack) and continues with the next instruction;
//!    anything else (an exception, a callee that continued in the
//!    interpreter or pushed frames of its own) is finished by the VM
//!    (`rt::h_finish`).
//!
//! Every guard failure takes the generic path (`rt::h_call`), which also
//! refreshes the template. The VM always sees complete frame records, so
//! stack traces, `arguments`, `f.caller`, the debugger, exceptions and the
//! garbage collector work exactly as for frames it pushed itself.

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{BlockArg, InstBuilder, Value as V, types};
use oxide_js_bytecode::code::Insn;
use oxide_js_vm::jit::CELL_OBJECT;
use oxide_js_vm::object::kind_tags;
use oxide_js_vm::value::raw_layout as L;

use super::{Driver, PTR, Tx, mem};
use crate::rt;

/// A `Call`'s operands: constants of the instruction, or (a shared stub,
/// `Driver::Stub`) values read from the call site's `op` at run time.
enum Ops {
    Const {
        callee: u32,
        this: u32,
        args: u32,
        argc: u32,
        pc: usize,
    },
    /// Callee, `this` and first argument register numbers (`i32`), the
    /// argument count (`i64`) and the pc (`i32`).
    Site {
        callee: V,
        this: V,
        args: V,
        argc: V,
        pc: V,
    },
    /// A getter: the word of the function, the receiver's register number
    /// and the pc (`i32`s); no arguments.
    Getter { callee: V, this: V, pc: V },
}

impl Tx<'_, '_> {
    /// `Call` at `pc` through the call site at address `site_addr`.
    pub(super) fn call_insn(&mut self, pc: usize, site_addr: i64) {
        let slow = self.cold_block();
        if let (Some(o), Insn::Call { .. }) = (self.obj, self.code.insns[pc])
            && self
                .code
                .may_see(pc, oxide_js_bytecode::code::JitInfo::SEEN_BYTECODE_CALL)
        {
            self.call_inline(pc, site_addr, &o, slow);
        } else {
            self.b.ins().jump(slow, &[]);
        }
        self.b.switch_to_block(slow);
        if let Some(o) = self.obj
            && o.intr.on()
        {
            let generic = self.cold_block();
            self.call_intrinsics(pc, site_addr, &o, generic);
            self.b.switch_to_block(generic);
        }
        let site = self.site_value(site_addr);
        let (sig, addr) = (self.sig_call, self.helpers.call);
        let ctx = self.ctx();
        let r = self
            .call(sig, addr, &[ctx, site])
            .expect("call returns a value");
        self.resume(pc, r);
    }

    /// The built-ins of `oxide_js_vm::jit::intrinsic` at a `Call`: the
    /// callee is a native function whose behaviour (`NativeData::f`) is
    /// one of theirs (for `Function.prototype.call`, the target in the
    /// `this` register is `hasOwnProperty`'s), and `rt::h_call_intrinsic`
    /// runs it without the generic call path (`Array.isArray` in machine
    /// code when its argument is not a proxy). A redefined built-in is
    /// another function and fails the guard. `Math.imul`, `charCodeAt` and
    /// `fromCharCode` run in machine code ([`Tx::simple_native`]) in the call
    /// stub, at a site that called nothing but that one: the first call takes
    /// the generic path, which records the callee for the optimizing tier.
    /// Anything else, and a helper that did nothing, continues at `generic`.
    fn call_intrinsics(
        &mut self,
        pc: usize,
        site_addr: i64,
        o: &rt::ObjLayout,
        generic: cranelift_codegen::ir::Block,
    ) {
        use oxide_js_vm::jit::intrinsic as i;
        let site = self.site_value(site_addr);
        let (callee, this, args, argc) = match (&self.drv, self.code.insns[pc]) {
            (Driver::Stub(_), _) => {
                let op = rt::SITE_OP;
                let ld =
                    |tx: &mut Self, off: i32| tx.b.ins().load(types::I32, mem(), site, op + off);
                let c = ld(self, rt::OP_CALLEE);
                let t = ld(self, rt::OP_THIS);
                let a = ld(self, rt::OP_ARGS);
                let n = ld(self, rt::OP_ARGC);
                (self.reg_addr_dyn(c), self.reg_addr_dyn(t), Some(a), n)
            }
            (
                _,
                Insn::Call {
                    callee, this, argc, ..
                },
            ) => {
                let c = self.reg_addr(callee);
                let t = self.reg_addr(this);
                let n = self.iconst32(i64::from(argc));
                (c, t, None, n)
            }
            _ => {
                self.b.ins().jump(generic, &[]);
                return;
            }
        };
        let fp = self.native_behaviour(o, callee, generic);
        let call = self.b.create_block();
        self.b.append_block_param(call, types::I32);
        // `hasOwnProperty` in machine code (a stub's, below).
        let has_own = [i::HAS_OWN, i::CALL_HAS_OWN].map(|k| (k, self.b.create_block()));
        for (k, &f) in o.intr.f.iter().enumerate() {
            let k = k as u32;
            // Only in the call stub: optimized code has its own operations
            // for these, and its other calls need not grow by them.
            if args.is_none() && matches!(k, i::MATH_IMUL | i::CHAR_CODE_AT | i::FROM_CHAR_CODE) {
                continue;
            }
            let hit = self.b.ins().icmp_imm_s(IntCC::Equal, fp, f as i64);
            let next = self.b.create_block();
            match k {
                i::CALL_HAS_OWN => {
                    // `f.call(...)`: only of `hasOwnProperty`.
                    let check = self.b.create_block();
                    self.b.ins().brif(hit, check, &[], next, &[]);
                    self.b.switch_to_block(check);
                    let tf = self.native_behaviour(o, this, generic);
                    let own = o.intr.f[i::HAS_OWN as usize] as i64;
                    let is = self.b.ins().icmp_imm_s(IntCC::Equal, tf, own);
                    self.b.ins().brif(is, has_own[1].1, &[], generic, &[]);
                }
                i::HAS_OWN => {
                    self.b.ins().brif(hit, has_own[0].1, &[], next, &[]);
                }
                i::ARRAY_IS_ARRAY => {
                    let inline = self.b.create_block();
                    self.b.ins().brif(hit, inline, &[], next, &[]);
                    self.b.switch_to_block(inline);
                    self.is_array_inline(pc, o, args, argc, call);
                }
                i::MATH_IMUL | i::CHAR_CODE_AT | i::FROM_CHAR_CODE => {
                    let Some(args) = args else {
                        unreachable!("left out above");
                    };
                    let inline = self.b.create_block();
                    self.b.ins().brif(hit, inline, &[], next, &[]);
                    self.b.switch_to_block(inline);
                    let known = self.load64(site, rt::SITE_NATIVE as usize);
                    let c = self.b.ins().icmp(IntCC::Equal, known, fp);
                    self.guard(c, generic);
                    self.simple_native(pc, k, this, args, argc, generic);
                }
                _ => {
                    let w = self.iconst32(i64::from(k));
                    self.b
                        .ins()
                        .brif(hit, call, &[BlockArg::Value(w)], next, &[]);
                }
            }
            self.b.switch_to_block(next);
        }
        self.b.ins().jump(generic, &[]);
        for (k, at) in has_own {
            self.b.switch_to_block(at);
            let helper = self.b.create_block();
            if let Some(a) = args {
                // `o.hasOwnProperty(key)` or `f.call(o, key)`.
                let through = k == i::CALL_HAS_OWN;
                let some =
                    self.b
                        .ins()
                        .icmp_imm_s(IntCC::UnsignedGreaterThan, argc, i64::from(through));
                self.guard(some, helper);
                let a0 = self.reg_addr_dyn(a);
                let (recv, key) = if through {
                    (a0, self.b.ins().iadd_imm_s(a0, L::SIZE as i64))
                } else {
                    (this, a0)
                };
                self.keyed_probe_has_own(o, recv, key, helper);
            } else {
                self.b.ins().jump(helper, &[]);
            }
            self.b.switch_to_block(helper);
            let w = self.iconst32(i64::from(k));
            self.b.ins().jump(call, &[BlockArg::Value(w)]);
        }
        self.b.switch_to_block(call);
        let which = self.b.block_params(call)[0];
        let ctx = self.ctx();
        let r = self
            .call(
                self.sig_tier,
                self.helpers.call_intrinsic,
                &[ctx, site, which],
            )
            .expect("intrinsic helper returns a value");
        let done = self
            .b
            .ins()
            .icmp_imm_s(IntCC::NotEqual, r, oxide_js_vm::jit::CALL_NOT_NATIVE);
        let go = self.b.create_block();
        self.b.ins().brif(done, go, &[], generic, &[]);
        self.b.switch_to_block(go);
        self.resume(pc, r);
    }

    /// Built-in `which` (`Math.imul`, `charCodeAt` or `fromCharCode`) with
    /// Number arguments, without a call of the VM: its result into the
    /// accumulator, then the next instruction. Everything else (another
    /// number of arguments, other kinds of values, an index outside the
    /// string) goes to `generic` with nothing done. `this` is a register's
    /// address, `args` the first argument's register.
    fn simple_native(
        &mut self,
        pc: usize,
        which: u32,
        this: V,
        args: V,
        argc: V,
        generic: cranelift_codegen::ir::Block,
    ) {
        use oxide_js_vm::jit::intrinsic as i;
        let need = if which == i::MATH_IMUL { 2 } else { 1 };
        let c = self.b.ins().icmp_imm_s(IntCC::Equal, argc, need);
        self.guard(c, generic);
        let a0 = self.reg_addr_dyn(args);
        let x = self.number_at(a0, Some(generic));
        match which {
            i::MATH_IMUL => {
                let a1 = self.b.ins().iadd_imm_s(a0, L::SIZE as i64);
                let y = self.number_at(a1, Some(generic));
                let x = self.float_to_int32(x);
                let y = self.float_to_int32(y);
                let r = self.b.ins().imul(x, y);
                let acc = self.acc_addr();
                self.store_int(acc, r);
            }
            i::CHAR_CODE_AT => {
                let r = self.call_char_code_at(this, x);
                let c = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, r, 0);
                self.guard(c, generic);
                let acc = self.acc_addr();
                self.store_int(acc, r);
            }
            _ => self.call_from_char_code(x),
        }
        self.forget_frame();
        self.next(pc);
    }

    /// The native behaviour (`NativeData::f`, a pointer-sized word) of the
    /// native function in the register at address `ra`, or a jump to
    /// `other` if it holds no native function.
    fn native_behaviour(
        &mut self,
        o: &rt::ObjLayout,
        ra: V,
        other: cranelift_codegen::ir::Block,
    ) -> V {
        let ob = self.value_object(o, ra, other, None);
        let k = self.b.ins().uload8(types::I32, mem(), ob, o.l.kind as i32);
        let native = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::NATIVE));
        self.guard(native, other);
        let nd = self
            .b
            .ins()
            .load(PTR, mem(), ob, (o.l.kind + o.f.kind_box) as i32);
        self.b.ins().load(PTR, mem(), nd, o.intr.off as i32)
    }

    /// `Array.isArray(x)` in machine code: `false` for a primitive (or no
    /// argument), `true` for an Array, `false` for any other object but a
    /// proxy (IsArray looks through proxies: the helper, `call` with
    /// `ARRAY_IS_ARRAY` as its parameter, decides). `args`: the first
    /// argument's register number (`i32`, a stub's), else the
    /// instruction's.
    fn is_array_inline(
        &mut self,
        pc: usize,
        o: &rt::ObjLayout,
        args: Option<V>,
        argc: V,
        call: cranelift_codegen::ir::Block,
    ) {
        use oxide_js_vm::jit::intrinsic as i;
        let helper = self.cold_block();
        let done = self.b.create_block();
        self.b.append_block_param(done, types::I64);
        let f = self.b.ins().iconst(types::I64, L::FALSE as i64);
        let t = self.b.ins().iconst(types::I64, L::TRUE as i64);
        let some = self.b.ins().icmp_imm_s(IntCC::NotEqual, argc, 0);
        let have = self.b.create_block();
        self.b
            .ins()
            .brif(some, have, &[], done, &[BlockArg::Value(f)]);
        self.b.switch_to_block(have);
        let aa = match args {
            Some(a) => self.reg_addr_dyn(a),
            None => {
                let Insn::Call { args, .. } = self.code.insns[pc] else {
                    unreachable!("a call")
                };
                self.reg_addr(args)
            }
        };
        let is_obj = self.has_tag(aa, L::TAG_OBJECT);
        let obj = self.b.create_block();
        self.b
            .ins()
            .brif(is_obj, obj, &[], done, &[BlockArg::Value(f)]);
        self.b.switch_to_block(obj);
        // A stale handle cannot be in a register: `value_object`'s guards
        // fail only for a compact object (never an Array or a proxy).
        let not_cell = self.b.create_block();
        let ob = self.value_object(o, aa, not_cell, None);
        let k = self.b.ins().uload8(types::I32, mem(), ob, o.l.kind as i32);
        let arr = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::ARRAY));
        let proxy = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::PROXY));
        let not_arr = self.b.create_block();
        self.b
            .ins()
            .brif(arr, done, &[BlockArg::Value(t)], not_arr, &[]);
        self.b.switch_to_block(not_arr);
        self.b
            .ins()
            .brif(proxy, helper, &[], done, &[BlockArg::Value(f)]);
        self.b.switch_to_block(not_cell);
        self.b.ins().jump(helper, &[]);
        self.b.switch_to_block(helper);
        let w = self.iconst32(i64::from(i::ARRAY_IS_ARRAY));
        self.b.ins().jump(call, &[BlockArg::Value(w)]);
        self.b.switch_to_block(done);
        let r = self.b.block_params(done)[0];
        let acc = self.acc_addr();
        self.b.ins().store(mem(), r, acc, 0);
        self.forget_frame();
        self.next(pc);
    }

    /// The call site: the constant `site_addr`, or a stub's parameter.
    fn site_value(&mut self, site_addr: i64) -> V {
        match &self.drv {
            Driver::Stub(c) => c.site,
            _ => self.b.ins().iconst(PTR, site_addr),
        }
    }

    /// The register at `fixed` (a constant operand), or at the register
    /// number `v` (an `i32`) of [`Ops::Site`].
    fn op_reg(&mut self, fixed: u32, v: Option<V>) -> V {
        match v {
            Some(v) => self.reg_addr_dyn(v),
            None => self.reg_addr(fixed),
        }
    }

    fn load64(&mut self, base: V, off: usize) -> V {
        self.b.ins().load(types::I64, mem(), base, off as i32)
    }

    fn load32(&mut self, base: V, off: usize) -> V {
        self.b.ins().load(types::I32, mem(), base, off as i32)
    }

    /// Copies `n` bytes (a multiple of 4) from `src + so` to `dst + doff`.
    fn copy_bytes(&mut self, dst: V, doff: usize, src: V, so: usize, n: usize) {
        for i in (0..n).step_by(4) {
            let w = self.load32(src, so + i);
            self.b.ins().store(mem(), w, dst, (doff + i) as i32);
        }
    }

    fn call_inline(
        &mut self,
        pc: usize,
        site_addr: i64,
        o: &rt::ObjLayout,
        slow: cranelift_codegen::ir::Block,
    ) {
        let site = self.site_value(site_addr);
        let ops = if matches!(self.drv, Driver::Stub(_)) {
            let op = rt::SITE_OP;
            let ld = |tx: &mut Self, off: i32| tx.b.ins().load(types::I32, mem(), site, op + off);
            let argc = ld(self, rt::OP_ARGC);
            Ops::Site {
                callee: ld(self, rt::OP_CALLEE),
                this: ld(self, rt::OP_THIS),
                args: ld(self, rt::OP_ARGS),
                argc: self.b.ins().uextend(types::I64, argc),
                pc: ld(self, rt::OP_PC),
            }
        } else {
            let Insn::Call {
                callee,
                this,
                args,
                argc,
            } = self.code.insns[pc]
            else {
                unreachable!("not a call")
            };
            Ops::Const {
                callee,
                this,
                args,
                argc,
                pc,
            }
        };
        let (r, flen, flen1) = self.direct_call(site, ops, o, slow, None, 0, true);
        let finish = self.cold_block();
        self.direct_pop(o, r, flen, flen1, finish, None);
        self.next(pc);

        self.b.switch_to_block(finish);
        let depth = flen1;
        let ctx = self.ctx();
        let addr = self.helpers.finish;
        let r2 = self
            .call(self.sig_finish, addr, &[ctx, site, depth, r])
            .expect("finish returns a value");
        self.resume(pc, r2);
    }

    /// Calls the getter `callee` (the word a site's holder has for it) with
    /// the receiver in the register numbered `this`, for the `GetNamed` at
    /// `pc` of a shared stub, as [`Tx::call_inline`] calls a function: the
    /// frame is pushed from the template the running backend keeps for the
    /// getter's code (`rt::h_call_getter` captures it). Returns from the
    /// stub; a guard failure goes to `slow` with nothing done.
    pub(crate) fn getter_direct_call(
        &mut self,
        o: &rt::ObjLayout,
        callee: V,
        this: V,
        pc: V,
        slow: cranelift_codegen::ir::Block,
    ) {
        let none = self.b.ins().iconst(PTR, 0);
        let ops = Ops::Getter { callee, this, pc };
        let (r, flen, flen1) = self.direct_call(none, ops, o, slow, None, 0, false);
        let finish = self.cold_block();
        self.direct_pop(o, r, flen, flen1, finish, None);
        self.next(0);
        self.b.switch_to_block(finish);
        let ctx = self.ctx();
        let pc = self.b.ins().uextend(PTR, pc);
        let r2 = self
            .call(
                self.sig_finish,
                self.helpers.finish_getter,
                &[ctx, pc, flen1, r],
            )
            .expect("finish returns a value");
        self.resume(0, r2);
    }

    /// A call out of inlined code with lazy inlined frames (design-jsir.md
    /// §14.25): the callee in register `callee`, `this` in `this`, `argc`
    /// arguments from `args` (extra slots of the frame), pushed from the
    /// template of call site `site_addr` (the inlined callee's own site for
    /// the call); the frame's pc is set after `outer_pc` (the compiled
    /// function's call the inlining chain starts at) and its virtual-frames
    /// word to `virt` while the callee runs. Guard failures go to `slow`.
    /// Returns the block finishing anything but a direct return (the
    /// callee's exit code and the frame count are its operands), and
    /// continues after a direct return. `ways` > 0: `site_addr` is an
    /// `rt::LazySites` of that many ways (design-jsir.md §14.26), the
    /// template of the way holding the callee's code is used.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn call_lazy_fast(
        &mut self,
        o: &rt::ObjLayout,
        site_addr: i64,
        ways: usize,
        callee: u32,
        this: u32,
        args: u32,
        argc: u32,
        outer_pc: usize,
        virt: i64,
        levels: i64,
        slow: cranelift_codegen::ir::Block,
    ) -> (cranelift_codegen::ir::Block, V, V) {
        let site = self.b.ins().iconst(PTR, site_addr);
        let ops = Ops::Const {
            callee,
            this,
            args,
            argc,
            pc: outer_pc,
        };
        let (r, flen, flen1) =
            self.direct_call(site, ops, o, slow, Some((virt, levels)), ways, false);
        let finish = self.cold_block();
        self.direct_pop(o, r, flen, flen1, finish, Some(levels));
        (finish, r, flen1)
    }

    /// The guards, the push and the call of [`Tx::call_inline`]: returns the
    /// callee's exit code and the frame counts before and after the push.
    /// `virt`: the caller frame's virtual-frames word during the call.
    /// `ways` > 0: `site` is the first of that many ways of an
    /// `rt::LazySites`; the one whose template has the callee's code is
    /// used (the first when none has: its guard then fails). `poly`: a
    /// callee that is not the site's template's is looked for in the
    /// site's own ways (`rt::CallSite::poly`), then among the templates
    /// sites of many callees share (`rt::CallSite::shared`).
    #[allow(clippy::too_many_arguments)]
    fn direct_call(
        &mut self,
        site: V,
        ops: Ops,
        o: &rt::ObjLayout,
        slow: cranelift_codegen::ir::Block,
        virt: Option<(i64, i64)>,
        ways: usize,
        poly: bool,
    ) -> (V, V, V) {
        let (callee, this, argc) = match ops {
            Ops::Const {
                callee, this, argc, ..
            } => (callee, this, argc),
            Ops::Site { .. } | Ops::Getter { .. } => (0, 0, 0),
        };
        let (dyn_callee, dyn_this, dyn_argc) = match ops {
            Ops::Site {
                callee, this, argc, ..
            } => (Some(callee), Some(this), Some(argc)),
            Ops::Getter { this, .. } => (None, Some(this), None),
            Ops::Const { .. } => (None, None, None),
        };
        let f = o.f;
        let l = o.l;
        let tpl = rt::SITE_TEMPLATE as usize;

        // ---------------------------------------------------------- guards
        if ways == 0 && !matches!(ops, Ops::Getter { .. }) {
            let ready = self.load64(site, rt::SITE_READY as usize);
            let c = self.b.ins().icmp_imm_s(IntCC::NotEqual, ready, 0);
            self.guard(c, slow);
        }
        let (ob, fn_index, fn_generation) = match ops {
            Ops::Getter { callee: w, .. } => {
                let is_obj = self.w_has_tag(w, L::TAG_OBJECT);
                self.guard(is_obj, slow);
                let (i, g) = self.word_handle(w);
                let ob = self.cell_at(o, i, g, CELL_OBJECT, o.l.object, slow, None);
                (ob, i, g)
            }
            _ => {
                let ca = self.op_reg(callee, dyn_callee);
                let ob = self.value_object(o, ca, slow, None);
                (ob, self.object_index(ca), self.object_generation(ca))
            }
        };
        let ktag = self.b.ins().uload8(types::I32, mem(), ob, l.kind as i32);
        let c = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, ktag, i64::from(kind_tags::FUNCTION));
        self.guard(c, slow);
        let fd = self
            .b
            .ins()
            .load(PTR, mem(), ob, (l.kind + f.kind_box) as i32);
        let code = self.load64(fd, f.fn_code);
        // A getter's template: the table entry its code hashes to.
        let site = if matches!(ops, Ops::Getter { .. }) {
            let table = self.ctx_load(PTR, rt::OFF_GETTERS);
            let h = self.b.ins().imul_imm_s(code, rt::GETTER_HASH as i64);
            let i = self.b.ins().ushr_imm_s(h, i64::from(rt::GETTER_SHIFT));
            let at = self.b.ins().imul_imm_s(i, rt::LAZY_WAY_STRIDE);
            let site = self.b.ins().iadd(table, at);
            let ready = self.load64(site, rt::SITE_READY as usize);
            let c = self.b.ins().icmp_imm_s(IntCC::NotEqual, ready, 0);
            self.guard(c, slow);
            site
        } else {
            site
        };
        // The way whose template has the callee's code (a way not ready has
        // a zero code word, which no function has).
        let site = if ways > 1 {
            let mut s = site;
            for k in (1..ways).rev() {
                let wk = self
                    .b
                    .ins()
                    .iadd_imm_s(site, k as i64 * rt::LAZY_WAY_STRIDE);
                let tk = self.load64(wk, tpl + f.frame_code);
                let hit = self.b.ins().icmp(IntCC::Equal, code, tk);
                s = self.b.ins().select(hit, wk, s);
            }
            s
        } else {
            site
        };
        if ways > 0 {
            let ready = self.load64(site, rt::SITE_READY as usize);
            let c = self.b.ins().icmp_imm_s(IntCC::NotEqual, ready, 0);
            self.guard(c, slow);
        }
        // Another callee than the template's: the way of the site that
        // has its code, if the site has ways (a way not ready has a zero
        // code word; the guards below check the way chosen like the site).
        let site = if poly {
            let tcode = self.load64(site, tpl + f.frame_code);
            let hit = self.b.ins().icmp(IntCC::Equal, code, tcode);
            let chosen = self.b.create_block();
            let chosen_site = self.b.append_block_param(chosen, PTR);
            let other = self.cold_block();
            self.b
                .ins()
                .brif(hit, chosen, &[BlockArg::Value(site)], other, &[]);
            self.b.switch_to_block(other);
            let first = self.b.ins().load(PTR, mem(), site, rt::SITE_POLY);
            let c = self.b.ins().icmp_imm_s(IntCC::NotEqual, first, 0);
            self.guard(c, slow);
            let mut s = first;
            for k in (1..rt::LAZY_WAYS).rev() {
                let wk = self
                    .b
                    .ins()
                    .iadd_imm_s(first, k as i64 * rt::LAZY_WAY_STRIDE);
                let tk = self.load64(wk, tpl + f.frame_code);
                let hit = self.b.ins().icmp(IntCC::Equal, code, tk);
                s = self.b.ins().select(hit, wk, s);
            }
            // In none of the ways: the template all sites share for the
            // code (`rt::CallSite::shared`), if the site calls that many
            // callees (an entry not ready has a zero code word, too).
            let scode = self.load64(s, tpl + f.frame_code);
            let hit = self.b.ins().icmp(IntCC::Equal, code, scode);
            let many = self.cold_block();
            self.b
                .ins()
                .brif(hit, chosen, &[BlockArg::Value(s)], many, &[]);
            self.b.switch_to_block(many);
            let table = self.b.ins().load(PTR, mem(), site, rt::SITE_SHARED);
            let c = self.b.ins().icmp_imm_s(IntCC::NotEqual, table, 0);
            self.guard(c, slow);
            let h = self.b.ins().imul_imm_s(code, rt::GETTER_HASH as i64);
            let i = self.b.ins().ushr_imm_s(h, i64::from(rt::CALLEE_SHIFT));
            let at = self.b.ins().imul_imm_s(i, rt::LAZY_WAY_STRIDE);
            let s = self.b.ins().iadd(table, at);
            self.b.ins().jump(chosen, &[BlockArg::Value(s)]);
            self.b.switch_to_block(chosen);
            chosen_site
        } else {
            site
        };
        let tcode = self.load64(site, tpl + f.frame_code);
        let c1 = self.b.ins().icmp(IntCC::Equal, code, tcode);
        let realm = self.load32(fd, f.fn_realm);
        let trealm = self.load32(site, tpl + f.frame_realm);
        let c2 = self.b.ins().icmp(IntCC::Equal, realm, trealm);
        let budget = self.ctx_load(types::I64, rt::OFF_BUDGET);
        let c3 = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThan, budget, 0);
        let sp = self.b.ins().get_stack_pointer(PTR);
        let floor = self.ctx_load(PTR, rt::OFF_STACK_FLOOR);
        let c4 = self.b.ins().icmp(IntCC::UnsignedGreaterThan, sp, floor);
        let a = self.b.ins().band(c1, c2);
        let b2 = self.b.ins().band(c3, c4);
        let c = self.b.ins().band(a, b2);
        self.guard(c, slow);
        let vm = self.vm_addr();
        let fv = f.frames;
        let sv = f.stack;
        let flen = self.load64(vm, fv + o.vec_len as usize);
        let fcap = self.load64(vm, fv + o.vec_cap as usize);
        let maxf = self.load64(vm, f.max_frames);
        let slen = self.load64(vm, sv + o.vec_len as usize);
        let scap = self.load64(vm, sv + o.vec_cap as usize);
        let nregs = self.load64(site, rt::SITE_NUM_REGS as usize);
        let c1 = self.b.ins().icmp(IntCC::UnsignedLessThan, flen, fcap);
        // Lazy inlined frames count against the frame limit (`maxf` is
        // lowered by their number while the callee runs).
        let flen_v = match virt {
            Some((_, n)) => self.b.ins().iadd_imm_s(flen, n),
            None => flen,
        };
        let c2 = self.b.ins().icmp(IntCC::UnsignedLessThan, flen_v, maxf);
        let c3 = self.b.ins().icmp_imm_s(IntCC::NotEqual, flen, 0);
        // `slen + argc`: where the callee's registers start.
        let regs_idx = match dyn_argc {
            Some(n) => self.b.ins().iadd(slen, n),
            None => self.b.ins().iadd_imm_s(slen, i64::from(argc)),
        };
        let need = self.b.ins().iadd(regs_idx, nregs);
        let c4 = self
            .b
            .ins()
            .icmp(IntCC::UnsignedLessThanOrEqual, need, scap);
        let a = self.b.ins().band(c1, c2);
        let b2 = self.b.ins().band(c3, c4);
        let c = self.b.ins().band(a, b2);
        self.guard(c, slow);
        // `this`: any value as passed (strict; raw values copy bitwise);
        // objects as passed and `undefined` / `null` as the global `this`
        // (sloppy).
        let ta = self.op_reg(this, dyn_this);
        let tw = self.word(ta);
        let mode = self.load64(site, rt::SITE_THIS_MODE as usize);
        let strict = self.b.ins().icmp_imm_s(IntCC::NotEqual, mode, 0);
        let is_obj = self.w_has_tag(tw, L::TAG_OBJECT);
        let nullish = self.w_is_nullish(tw);
        let sloppy_ok = self.b.ins().bor(is_obj, nullish);
        let ok = self.b.ins().bor(strict, sloppy_ok);
        self.guard(ok, slow);
        let not_strict = self.b.ins().icmp_imm_s(IntCC::Equal, mode, 0);
        let use_global = self.b.ins().band(not_strict, nullish);

        // ------------------------------------------------------------ push
        let fsize = f.frame_size as i64;
        let fptr = self
            .b
            .ins()
            .load(PTR, mem(), vm, (fv + o.vec_ptr as usize) as i32);
        let off = self.b.ins().imul_imm_s(flen, fsize);
        let nf = self.b.ins().iadd(fptr, off);
        let caller = self.b.ins().iadd_imm_s(nf, -fsize);
        let next_pc = match ops {
            Ops::Site { pc, .. } | Ops::Getter { pc, .. } => {
                let p = self.b.ins().uextend(types::I64, pc);
                self.b.ins().iadd_imm_s(p, 1)
            }
            Ops::Const { pc, .. } => self.b.ins().iconst(types::I64, pc as i64 + 1),
        };
        self.b
            .ins()
            .store(mem(), next_pc, caller, f.frame_pc as i32);
        if let Some((w, n)) = virt {
            let w = self.b.ins().iconst(types::I64, w);
            self.b.ins().store(mem(), w, caller, f.frame_virt as i32);
            let m = self.b.ins().iadd_imm_s(maxf, -n);
            self.b.ins().store(mem(), m, vm, f.max_frames as i32);
        }
        for i in (0..f.frame_size).step_by(8) {
            let w = self.load64(site, tpl + i);
            self.b.ins().store(mem(), w, nf, i as i32);
        }
        self.b.ins().store(mem(), slen, nf, f.frame_base as i32);
        let argc32 = match dyn_argc {
            Some(n) => self.b.ins().ireduce(types::I32, n),
            None => self.iconst32(i64::from(argc)),
        };
        self.b.ins().store(mem(), argc32, nf, f.frame_argc as i32);
        self.b.ins().store(mem(), regs_idx, nf, f.frame_regs as i32);
        self.copy_bytes(nf, f.frame_env, fd, f.fn_env, 8);
        self.copy_bytes(nf, f.frame_sm, fd, f.fn_sm, 8);
        let (idx, gen_) = (fn_index, fn_generation);
        self.b
            .ins()
            .store(mem(), idx, nf, (f.frame_func as i32) + o.opt_index);
        self.b
            .ins()
            .store(mem(), gen_, nf, (f.frame_func as i32) + o.opt_generation);
        let this_at = self.b.ins().iadd_imm_s(nf, f.frame_this as i64);
        let g_blk = self.b.create_block();
        let p_blk = self.b.create_block();
        let pushed = self.b.create_block();
        self.b.ins().brif(use_global, g_blk, &[], p_blk, &[]);
        self.b.switch_to_block(g_blk);
        let gt = self.load64(site, rt::SITE_GLOBAL_THIS as usize);
        let gi = self.b.ins().ireduce(types::I32, gt);
        let gg = self.b.ins().ushr_imm_s(gt, 32);
        let gg = self.b.ins().ireduce(types::I32, gg);
        let gw = self.object_word(gi, gg);
        self.store_word0(this_at, gw);
        self.b.ins().jump(pushed, &[]);
        self.b.switch_to_block(p_blk);
        self.store_word0(this_at, tw);
        self.b.ins().jump(pushed, &[]);
        self.b.switch_to_block(pushed);
        let flen1 = self.b.ins().iadd_imm_s(flen, 1);
        self.b
            .ins()
            .store(mem(), flen1, vm, (fv + o.vec_len as usize) as i32);
        let count = self.load64(tcode, 0);
        let count = self.b.ins().iadd_imm_s(count, 1);
        self.b.ins().store(mem(), count, tcode, 0);
        // Arguments, then `undefined` registers, in the spare capacity.
        let sptr = self
            .b
            .ins()
            .load(PTR, mem(), vm, (sv + o.vec_ptr as usize) as i32);
        let sbyte = self.b.ins().imul_imm_s(slen, L::SIZE as i64);
        let args_at = self.b.ins().iadd(sptr, sbyte);
        let regs_at = match ops {
            Ops::Getter { .. } => args_at,
            Ops::Const { args, argc, .. } => {
                for i in 0..argc {
                    let src = self.reg_addr(args + i);
                    let dst = self
                        .b
                        .ins()
                        .iadd_imm_s(args_at, i64::from(i) * L::SIZE as i64);
                    self.copy(dst, src);
                }
                self.b
                    .ins()
                    .iadd_imm_s(args_at, i64::from(argc) * L::SIZE as i64)
            }
            Ops::Site { args, argc, .. } => {
                // The argument registers, copied word by word (raw values).
                let src0 = self.reg_addr_dyn(args);
                let bytes = self.b.ins().imul_imm_s(argc, L::SIZE as i64);
                let end = self.b.ins().iadd(args_at, bytes);
                let head = self.b.create_block();
                let d = self.b.append_block_param(head, PTR);
                let s = self.b.append_block_param(head, PTR);
                let body = self.b.create_block();
                let copied = self.b.create_block();
                self.b
                    .ins()
                    .jump(head, &[BlockArg::Value(args_at), BlockArg::Value(src0)]);
                self.b.switch_to_block(head);
                let more = self.b.ins().icmp(IntCC::UnsignedLessThan, d, end);
                self.b.ins().brif(more, body, &[], copied, &[]);
                self.b.switch_to_block(body);
                let w = self.b.ins().load(types::I64, mem(), s, 0);
                self.b.ins().store(mem(), w, d, 0);
                let d2 = self.b.ins().iadd_imm_s(d, L::SIZE as i64);
                let s2 = self.b.ins().iadd_imm_s(s, L::SIZE as i64);
                self.b
                    .ins()
                    .jump(head, &[BlockArg::Value(d2), BlockArg::Value(s2)]);
                self.b.switch_to_block(copied);
                end
            }
        };
        let rbytes = self.b.ins().imul_imm_s(nregs, L::SIZE as i64);
        let end = self.b.ins().iadd(regs_at, rbytes);
        let head = self.b.create_block();
        let p = self.b.append_block_param(head, PTR);
        let body = self.b.create_block();
        let filled = self.b.create_block();
        self.b.ins().jump(head, &[BlockArg::Value(regs_at)]);
        self.b.switch_to_block(head);
        let more = self.b.ins().icmp(IntCC::UnsignedLessThan, p, end);
        self.b.ins().brif(more, body, &[], filled, &[]);
        self.b.switch_to_block(body);
        let u = self.b.ins().iconst(types::I64, L::UNDEFINED as i64);
        self.b.ins().store(mem(), u, p, 0);
        let p2 = self.b.ins().iadd_imm_s(p, L::SIZE as i64);
        self.b.ins().jump(head, &[BlockArg::Value(p2)]);
        self.b.switch_to_block(filled);
        self.b
            .ins()
            .store(mem(), need, vm, (sv + o.vec_len as usize) as i32);
        self.b.ins().store(mem(), trealm, vm, f.realm as i32);
        // The context block, pointed at the callee's frame.
        self.ctx_store(regs_at, rt::OFF_REGS);
        self.ctx_store(args_at, rt::OFF_ARGS);
        let argc64 = match dyn_argc {
            Some(n) => n,
            None => self.b.ins().iconst(types::I64, i64::from(argc)),
        };
        self.ctx_store(argc64, rt::OFF_ARGC);
        self.ctx_store(this_at, rt::OFF_THIS);

        // ------------------------------------------------------------ call
        // The optimized entry when one is installed, else the baseline's.
        let base_entry = self.b.ins().load(PTR, mem(), site, rt::SITE_ENTRY);
        let opt_at = self.b.ins().load(PTR, mem(), site, rt::SITE_OPT_ENTRY);
        let opt_entry = self.b.ins().load(PTR, mem(), opt_at, 0);
        let has_opt = self.b.ins().icmp_imm_s(IntCC::NotEqual, opt_entry, 0);
        let entry = self.b.ins().select(has_opt, opt_entry, base_entry);
        let zero = self.iconst32(0);
        let ctx = self.ctx();
        let call = self
            .b
            .ins()
            .call_indirect(self.sig_entry, entry, &[ctx, zero]);
        self.forget_frame();
        let r = self.b.inst_results(call)[0];
        (r, flen, flen1)
    }

    /// The pop of [`Tx::call_inline`] after a direct return (exit code `r`,
    /// frame counts `flen` before and `flen1` after the push): anything
    /// else goes to `finish`. `clear_virt`: the caller frame's
    /// virtual-frames word is cleared.
    fn direct_pop(
        &mut self,
        o: &rt::ObjLayout,
        r: V,
        flen: V,
        flen1: V,
        finish: cranelift_codegen::ir::Block,
        clear_virt: Option<i64>,
    ) {
        let f = o.f;
        let fv = f.frames;
        let sv = f.stack;
        let fsize = f.frame_size as i64;
        let vm = self.vm_addr();
        // ------------------------------------------------------------- pop
        let ret_bit = self.b.ins().band_imm_s(r, oxide_js_vm::jit::RETURN_BIT);
        let is_ret = self.b.ins().icmp_imm_s(IntCC::NotEqual, ret_bit, 0);
        let nonneg = self
            .b
            .ins()
            .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, r, 0);
        let flen2 = self.load64(vm, fv + o.vec_len as usize);
        let same = self.b.ins().icmp(IntCC::Equal, flen2, flen1);
        let a = self.b.ins().band(is_ret, nonneg);
        let c = self.b.ins().band(a, same);
        self.guard(c, finish);
        let fptr = self
            .b
            .ins()
            .load(PTR, mem(), vm, (fv + o.vec_ptr as usize) as i32);
        let off = self.b.ins().imul_imm_s(flen, fsize);
        let top = self.b.ins().iadd(fptr, off);
        let rcp = self.load64(top, f.frame_code);
        let count = self.load64(rcp, 0);
        // The function object holds another count (a last one is dropped by
        // the VM).
        let c = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedGreaterThan, count, 1);
        self.guard(c, finish);
        // The callee's arguments and registers are raw values: popping
        // them is setting the stack's length.
        let base = self.load64(top, f.frame_base);
        let sptr = self
            .b
            .ins()
            .load(PTR, mem(), vm, (sv + o.vec_ptr as usize) as i32);
        self.b
            .ins()
            .store(mem(), base, vm, (sv + o.vec_len as usize) as i32);
        let count = self.b.ins().iadd_imm_s(count, -1);
        self.b.ins().store(mem(), count, rcp, 0);
        self.b
            .ins()
            .store(mem(), flen, vm, (fv + o.vec_len as usize) as i32);
        let caller = self.b.ins().iadd_imm_s(top, -fsize);
        let crealm = self.load32(caller, f.frame_realm);
        self.b.ins().store(mem(), crealm, vm, f.realm as i32);
        // The context block, back at the caller's frame.
        let cregs = self.load64(caller, f.frame_regs);
        let cregs = self.b.ins().imul_imm_s(cregs, L::SIZE as i64);
        let cregs = self.b.ins().iadd(sptr, cregs);
        self.ctx_store(cregs, rt::OFF_REGS);
        let cbase = self.load64(caller, f.frame_base);
        let cbase = self.b.ins().imul_imm_s(cbase, L::SIZE as i64);
        let cargs = self.b.ins().iadd(sptr, cbase);
        self.ctx_store(cargs, rt::OFF_ARGS);
        let cargc = self.load32(caller, f.frame_argc);
        let cargc = self.b.ins().uextend(types::I64, cargc);
        self.ctx_store(cargc, rt::OFF_ARGC);
        let cthis = self.b.ins().iadd_imm_s(caller, f.frame_this as i64);
        self.ctx_store(cthis, rt::OFF_THIS);
        if let Some(n) = clear_virt {
            let z = self.b.ins().iconst(types::I64, 0);
            self.b.ins().store(mem(), z, caller, f.frame_virt as i32);
            let m = self
                .b
                .ins()
                .load(types::I64, mem(), vm, f.max_frames as i32);
            let m = self.b.ins().iadd_imm_s(m, n);
            self.b.ins().store(mem(), m, vm, f.max_frames as i32);
        }
    }
}
