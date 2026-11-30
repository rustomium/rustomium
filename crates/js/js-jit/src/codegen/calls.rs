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
use oxide_js_vm::object::kind_tags;
use oxide_js_vm::value::layout as L;

use super::{PTR, Tx, mem};
use crate::rt;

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
        let site = self.b.ins().iconst(PTR, site_addr);
        let (sig, addr) = (self.sig_call, self.helpers.call);
        let ctx = self.ctx();
        let r = self
            .call(sig, addr, &[ctx, site])
            .expect("call returns a value");
        self.resume(pc, r);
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
        let Insn::Call {
            callee,
            this,
            args,
            argc,
        } = self.code.insns[pc]
        else {
            unreachable!("not a call")
        };
        let f = o.f;
        let l = o.l;
        let tpl = rt::SITE_TEMPLATE as usize;
        let site = self.b.ins().iconst(PTR, site_addr);

        // ---------------------------------------------------------- guards
        let ready = self.load64(site, rt::SITE_READY as usize);
        let c = self.b.ins().icmp_imm_s(IntCC::NotEqual, ready, 0);
        self.guard(c, slow);
        let ca = self.reg_addr(callee);
        let ob = self.value_object(o, ca, slow, None);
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
        let c2 = self.b.ins().icmp(IntCC::UnsignedLessThan, flen, maxf);
        let c3 = self.b.ins().icmp_imm_s(IntCC::NotEqual, flen, 0);
        let need = self.b.ins().iadd_imm_s(slen, i64::from(argc));
        let need = self.b.ins().iadd(need, nregs);
        let c4 = self
            .b
            .ins()
            .icmp(IntCC::UnsignedLessThanOrEqual, need, scap);
        let a = self.b.ins().band(c1, c2);
        let b2 = self.b.ins().band(c3, c4);
        let c = self.b.ins().band(a, b2);
        self.guard(c, slow);
        // `this`: never reference-counted; objects as passed; `undefined`
        // and `null` as passed (strict) or as the global `this` (sloppy).
        let ta = self.reg_addr(this);
        let t = self.tag(ta);
        let rc = self.is_rc(t);
        let not_rc = self.b.ins().icmp_imm_s(IntCC::Equal, rc, 0);
        let mode = self.load64(site, rt::SITE_THIS_MODE as usize);
        let strict = self.b.ins().icmp_imm_s(IntCC::NotEqual, mode, 0);
        let is_obj = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, t, i64::from(L::TAG_OBJECT));
        let nullish =
            self.b
                .ins()
                .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, t, i64::from(L::TAG_NULL));
        let sloppy_ok = self.b.ins().bor(is_obj, nullish);
        let ok = self.b.ins().bor(strict, sloppy_ok);
        let ok = self.b.ins().band(ok, not_rc);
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
        let next_pc = self.b.ins().iconst(types::I64, pc as i64 + 1);
        self.b
            .ins()
            .store(mem(), next_pc, caller, f.frame_pc as i32);
        for i in (0..f.frame_size).step_by(8) {
            let w = self.load64(site, tpl + i);
            self.b.ins().store(mem(), w, nf, i as i32);
        }
        self.b.ins().store(mem(), slen, nf, f.frame_base as i32);
        let argc32 = self.iconst32(i64::from(argc));
        self.b.ins().store(mem(), argc32, nf, f.frame_argc as i32);
        let regs_idx = self.b.ins().iadd_imm_s(slen, i64::from(argc));
        self.b.ins().store(mem(), regs_idx, nf, f.frame_regs as i32);
        self.copy_bytes(nf, f.frame_env, fd, f.fn_env, 8);
        self.copy_bytes(nf, f.frame_sm, fd, f.fn_sm, 8);
        let idx = self.b.ins().load(types::I32, mem(), ca, L::OBJECT_OFFSET);
        let gen_ = self
            .b
            .ins()
            .load(types::I32, mem(), ca, L::OBJECT_OFFSET + 4);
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
        let tag = self.b.ins().iconst(types::I64, i64::from(L::TAG_OBJECT));
        self.b.ins().store(mem(), tag, this_at, L::TAG_OFFSET);
        let gt = self.load64(site, rt::SITE_GLOBAL_THIS as usize);
        let gi = self.b.ins().ireduce(types::I32, gt);
        let gg = self.b.ins().ushr_imm_s(gt, 32);
        let gg = self.b.ins().ireduce(types::I32, gg);
        self.b.ins().store(mem(), gi, this_at, L::OBJECT_OFFSET);
        self.b.ins().store(mem(), gg, this_at, L::OBJECT_OFFSET + 4);
        self.b.ins().jump(pushed, &[]);
        self.b.switch_to_block(p_blk);
        let w0 = self.b.ins().load(types::I64, mem(), ta, 0);
        let w1 = self.b.ins().load(types::I64, mem(), ta, 8);
        self.b.ins().store(mem(), w0, this_at, 0);
        self.b.ins().store(mem(), w1, this_at, 8);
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
        for i in 0..argc {
            let src = self.reg_addr(args + i);
            let dst = self
                .b
                .ins()
                .iadd_imm_s(args_at, i64::from(i) * L::SIZE as i64);
            self.copy_raw(dst, src);
        }
        let regs_at = self
            .b
            .ins()
            .iadd_imm_s(args_at, i64::from(argc) * L::SIZE as i64);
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
        let u = self.b.ins().iconst(types::I64, i64::from(L::TAG_UNDEFINED));
        self.b.ins().store(mem(), u, p, L::TAG_OFFSET);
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
        let argc64 = self.b.ins().iconst(types::I64, i64::from(argc));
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
        let r = self.b.inst_results(call)[0];

        // ------------------------------------------------------------- pop
        let finish = self.cold_block();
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
        let base = self.load64(top, f.frame_base);
        let sptr = self
            .b
            .ins()
            .load(PTR, mem(), vm, (sv + o.vec_ptr as usize) as i32);
        let slen2 = self.load64(vm, sv + o.vec_len as usize);
        let bb = self.b.ins().imul_imm_s(base, L::SIZE as i64);
        let from = self.b.ins().iadd(sptr, bb);
        let eb = self.b.ins().imul_imm_s(slen2, L::SIZE as i64);
        let end = self.b.ins().iadd(sptr, eb);
        let head = self.b.create_block();
        let p = self.b.append_block_param(head, PTR);
        let body = self.b.create_block();
        let dropped = self.b.create_block();
        self.b.ins().jump(head, &[BlockArg::Value(from)]);
        self.b.switch_to_block(head);
        let more = self.b.ins().icmp(IntCC::UnsignedLessThan, p, end);
        self.b.ins().brif(more, body, &[], dropped, &[]);
        self.b.switch_to_block(body);
        self.release(p);
        let p2 = self.b.ins().iadd_imm_s(p, L::SIZE as i64);
        self.b.ins().jump(head, &[BlockArg::Value(p2)]);
        self.b.switch_to_block(dropped);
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

    /// `ptr::write(dst, (*src).clone())` for `dst` in the value stack's
    /// spare capacity.
    fn copy_raw(&mut self, dst: V, src: V) {
        let t = self.tag(src);
        let rc = self.is_rc(t);
        let slow = self.cold_block();
        let fast = self.b.create_block();
        let cont = self.b.create_block();
        self.b.ins().brif(rc, slow, &[], fast, &[]);
        self.b.switch_to_block(fast);
        let w0 = self.b.ins().load(types::I64, mem(), src, 0);
        let w1 = self.b.ins().load(types::I64, mem(), src, 8);
        self.b.ins().store(mem(), w0, dst, 0);
        self.b.ins().store(mem(), w1, dst, 8);
        self.b.ins().jump(cont, &[]);
        self.b.switch_to_block(slow);
        let (sig, addr) = (self.sig_assign, self.helpers.clone_raw);
        self.call(sig, addr, &[dst, src]);
        self.b.ins().jump(cont, &[]);
        self.b.switch_to_block(cont);
    }
}
