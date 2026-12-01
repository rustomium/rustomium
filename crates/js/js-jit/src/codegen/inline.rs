//! Calls run inline in optimized code (see `crate::inline`): the guards on
//! the callee, the callee's body lowered into the caller's code and the
//! bail-outs that materialize the callee's frame.

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{
    Block, BlockArg, InstBuilder, StackSlot, StackSlotData, StackSlotKind, Value as V, types,
};
use oxide_js_bytecode::code::{BinOp, Insn, UnOp};
use oxide_js_vm::ic::kind;
use oxide_js_vm::object::kind_tags;
use oxide_js_vm::value::layout as L;

use super::{ConstKind, PTR, Tx, mem};
use crate::inline::{InlReg, InlineCall};
use crate::rt;

/// The lowering state of one inlined call.
struct Inl {
    c: std::sync::Arc<InlineCall>,
    /// One block per callee instruction, and the implicit return.
    blocks: Vec<Block>,
    /// The bail-out block of each callee instruction, once needed.
    bails: Vec<Option<Block>>,
    slot: Option<StackSlot>,
    this: u32,
    callee: u32,
    args: u32,
}

impl Tx<'_, '_> {
    /// `Call` at `pc` run inline if the plan says so (false: lower it as a
    /// call).
    pub(super) fn opt_inline_call(&mut self, pc: usize) -> bool {
        let Some(c) = self.plan().inline.get(pc).cloned().flatten() else {
            return false;
        };
        let Some(o) = self.obj else {
            return false;
        };
        let Insn::Call {
            callee,
            this,
            args,
            argc: _,
        } = self.code.insns[pc]
        else {
            return false;
        };
        // As for a call: the accumulator and the operands in memory.
        self.materialize_acc();
        let regs = if self.plan().covered[pc] {
            self.plan().exit_regs(pc)
        } else {
            self.plan().reads[pc].clone()
        };
        for r in regs {
            self.flush_reg(r);
        }

        // ----------------------------------------------------- guards
        let call = self.b.create_block();
        let (l, f) = (o.l, o.f);
        let ca = self.reg_addr(callee);
        let ob = self.value_object(&o, ca, call, None);
        let ktag = self.b.ins().uload8(types::I32, mem(), ob, l.kind as i32);
        let is_fn = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, ktag, i64::from(kind_tags::FUNCTION));
        self.guard(is_fn, call);
        let fd = self
            .b
            .ins()
            .load(PTR, mem(), ob, (l.kind + f.kind_box) as i32);
        let code = self.b.ins().load(types::I64, mem(), fd, f.fn_code as i32);
        let same = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, code, c.code_word as i64);
        let realm = self.b.ins().load(types::I32, mem(), fd, f.fn_realm as i32);
        let fr = self.frame_field(&o, f.frame_realm);
        let crealm = self.b.ins().load(types::I32, mem(), fr, 0);
        let same_realm = self.b.ins().icmp(IntCC::Equal, realm, crealm);
        let sp = self.b.ins().get_stack_pointer(PTR);
        let floor = self.ctx_load(PTR, rt::OFF_STACK_FLOOR);
        let room = self.b.ins().icmp(IntCC::UnsignedGreaterThan, sp, floor);
        let vm = self.vm_addr();
        let flen = self.b.ins().load(
            types::I64,
            mem(),
            vm,
            (f.frames + o.vec_len as usize) as i32,
        );
        let maxf = self
            .b
            .ins()
            .load(types::I64, mem(), vm, f.max_frames as i32);
        let frames = self.b.ins().icmp(IntCC::UnsignedLessThan, flen, maxf);
        let a = self.b.ins().band(same, same_realm);
        let b2 = self.b.ins().band(room, frames);
        let ok = self.b.ins().band(a, b2);
        self.guard(ok, call);
        if c.this_object {
            let ta = self.reg_addr(this);
            let is_obj = self.tag_is(ta, L::TAG_OBJECT);
            self.guard(is_obj, call);
        }

        // ------------------------------------------------------- body
        let n = c.src.insns.len();
        let slot = (c.raw > 0).then(|| {
            self.b.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                c.raw * L::SIZE as u32,
                3,
            ))
        });
        let mut st = Inl {
            c: c.clone(),
            blocks: (0..=n).map(|_| self.b.create_block()).collect(),
            bails: vec![None; n],
            slot,
            this,
            callee,
            args,
        };
        if let Some(ss) = slot {
            let u = self.b.ins().iconst(types::I64, i64::from(L::TAG_UNDEFINED));
            let z = self.b.ins().iconst(types::I64, 0);
            let base = self.b.ins().stack_addr(PTR, ss, 0);
            for k in 0..c.raw {
                let off = (k as usize * L::SIZE) as i32;
                self.b.ins().store(mem(), u, base, off);
                self.b.ins().store(mem(), z, base, off + 8);
            }
        }
        self.b.ins().jump(st.blocks[0], &[]);
        for p in 0..n {
            self.b.switch_to_block(st.blocks[p]);
            self.inl_insn(&mut st, &o, p);
        }
        // Past the last instruction: `return undefined`.
        self.b.switch_to_block(st.blocks[n]);
        let acc = self.acc_addr();
        self.store_tag(acc, L::TAG_UNDEFINED);
        self.next(pc);

        // -------------------------------------------------- bail-outs
        let site = self.calls
            + i64::from(self.call_index[pc]) * std::mem::size_of::<rt::CallSite>() as i64;
        for p in 0..n {
            let Some(blk) = st.bails[p] else {
                continue;
            };
            self.b.switch_to_block(blk);
            let ctx = self.ctx();
            let s = self.b.ins().iconst(PTR, site);
            let al = self.b.ins().iconst(PTR, c.aliases.0 as i64);
            let nal = self.iconst32(i64::from(c.aliases.1));
            let os = self.b.ins().iconst(PTR, self.slot);
            let depth = self
                .call(
                    self.sig_inline_bail,
                    self.helpers.inline_bail,
                    &[ctx, s, al, nal, os],
                )
                .expect("inline_bail returns a value");
            let failed = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, depth, 0);
            let out = self.cold_block();
            let pushed = self.b.create_block();
            self.b.ins().brif(failed, out, &[], pushed, &[]);
            self.b.switch_to_block(out);
            self.ret(depth);
            self.b.switch_to_block(pushed);
            // The context block points at the callee's frame now.
            if let Some(ss) = st.slot {
                let regs = self.regs();
                let base = self.b.ins().stack_addr(PTR, ss, 0);
                for (r, k) in c.regs.iter().enumerate() {
                    if let InlReg::Raw(k) = *k {
                        let off = (k as usize * L::SIZE) as i32;
                        let w0 = self.b.ins().load(types::I64, mem(), base, off);
                        let w1 = self.b.ins().load(types::I64, mem(), base, off + 8);
                        let at = (r * L::SIZE) as i32;
                        self.b.ins().store(mem(), w0, regs, at);
                        self.b.ins().store(mem(), w1, regs, at + 8);
                    }
                }
            }
            let ctx = self.ctx();
            let s = self.b.ins().iconst(PTR, site);
            let bp = self.b.ins().iconst(types::I64, p as i64);
            let r = self
                .call(self.sig_finish, self.helpers.finish, &[ctx, s, depth, bp])
                .expect("finish returns a value");
            // The caller continues in the interpreter after the call (and
            // in its baseline code at the next loop back-edge): a call
            // that bails out once usually does again, and the recompiled
            // code no longer inlines it.
            self.ret(r);
        }

        // ----------------------------------------- the call, as a call
        self.b.switch_to_block(call);
        self.emit(pc);
        true
    }

    /// The bail-out block of callee instruction `p`.
    fn inl_bail(&mut self, st: &mut Inl, p: usize) -> Block {
        if let Some(b) = st.bails[p] {
            return b;
        }
        let b = self.cold_block();
        st.bails[p] = Some(b);
        b
    }

    /// The address of callee register `r`.
    fn inl_reg(&mut self, st: &Inl, r: u32) -> V {
        match st.c.regs[r as usize] {
            InlReg::Raw(k) => {
                let ss = st.slot.expect("raw registers have a slot");
                self.b
                    .ins()
                    .stack_addr(PTR, ss, (k as usize * L::SIZE) as i32)
            }
            InlReg::This => self.reg_addr(st.this),
            InlReg::Func => self.reg_addr(st.callee),
            InlReg::Arg(i) => self.reg_addr(st.args + i),
        }
    }

    /// The Number at `a` as an `f64`, or a bail-out at `p`.
    fn inl_num(&mut self, st: &mut Inl, a: V, p: usize) -> V {
        let bail = self.inl_bail(st, p);
        let is_num = self.tag_is(a, L::TAG_NUMBER);
        self.guard(is_num, bail);
        self.number(a)
    }

    /// The Int32 of `f`, or a bail-out at `p` (values ToInt32 would need
    /// the helper for).
    fn inl_int32(&mut self, st: &mut Inl, f: V, p: usize) -> V {
        let bail = self.inl_bail(st, p);
        let ok = self.int_convertible(f);
        self.guard(ok, bail);
        self.emit_to_int32(f)
    }

    /// The accumulator's truthiness (an `i8`), or a bail-out at `p` for
    /// strings, BigInts, symbols and (if `document.all` exists) objects.
    fn inl_truth(&mut self, st: &mut Inl, p: usize) -> V {
        let bail = self.inl_bail(st, p);
        let a = self.acc_addr();
        let t = self.tag(a);
        let done = self.b.create_block();
        let res = self.b.append_block_param(done, types::I8);
        let not_bool = self.b.create_block();
        let not_num = self.b.create_block();
        let not_nullish = self.b.create_block();
        let bool_blk = self.b.create_block();
        let num_blk = self.b.create_block();
        let is_bool = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, t, i64::from(L::TAG_BOOL));
        self.b.ins().brif(is_bool, bool_blk, &[], not_bool, &[]);
        self.b.switch_to_block(bool_blk);
        let v = self.b.ins().uload8(types::I32, mem(), a, L::BOOL_OFFSET);
        let c = self.b.ins().icmp_imm_s(IntCC::NotEqual, v, 0);
        self.b.ins().jump(done, &[BlockArg::Value(c)]);
        self.b.switch_to_block(not_bool);
        let is_num = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, t, i64::from(L::TAG_NUMBER));
        self.b.ins().brif(is_num, num_blk, &[], not_num, &[]);
        self.b.switch_to_block(num_blk);
        let x = self.number(a);
        let z = self.b.ins().f64const(0.0);
        let c = self.b.ins().fcmp(FloatCC::OrderedNotEqual, x, z);
        self.b.ins().jump(done, &[BlockArg::Value(c)]);
        self.b.switch_to_block(not_num);
        let nullish =
            self.b
                .ins()
                .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, t, i64::from(L::TAG_NULL));
        let f0 = self.b.ins().iconst(types::I8, 0);
        self.b
            .ins()
            .brif(nullish, done, &[BlockArg::Value(f0)], not_nullish, &[]);
        self.b.switch_to_block(not_nullish);
        let is_obj = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, t, i64::from(L::TAG_OBJECT));
        let dda = self.html_dda_used();
        let no_dda = self.b.ins().icmp_imm_s(IntCC::Equal, dda, 0);
        let ok = self.b.ins().band(is_obj, no_dda);
        let t1 = self.b.ins().iconst(types::I8, 1);
        self.b
            .ins()
            .brif(ok, done, &[BlockArg::Value(t1)], bail, &[]);
        self.b.switch_to_block(done);
        res
    }

    /// Stores Number `f` into the accumulator and continues at `p + 1`.
    fn inl_acc_number(&mut self, st: &Inl, f: V, p: usize) {
        let acc = self.acc_addr();
        self.store_number(acc, f);
        self.b.ins().jump(st.blocks[p + 1], &[]);
    }

    /// Lowers callee instruction `p` (in its block).
    fn inl_insn(&mut self, st: &mut Inl, o: &rt::ObjLayout, p: usize) {
        let insn = st.c.src.insns[p];
        let next = st.blocks[p + 1];
        match insn {
            Insn::LdaUndefined | Insn::LdaNull => {
                let acc = self.acc_addr();
                let tag = if insn == Insn::LdaNull {
                    L::TAG_NULL
                } else {
                    L::TAG_UNDEFINED
                };
                self.store_tag(acc, tag);
                self.b.ins().jump(next, &[]);
            }
            Insn::LdaTrue | Insn::LdaFalse => {
                let acc = self.acc_addr();
                let v = self
                    .b
                    .ins()
                    .iconst(types::I8, i64::from(insn == Insn::LdaTrue));
                self.store_bool(acc, v, false);
                self.b.ins().jump(next, &[]);
            }
            Insn::LdaInt(i) => {
                let f = self.b.ins().f64const(f64::from(i));
                self.inl_acc_number(st, f, p);
            }
            Insn::LdaConst(k) => match st.c.src.consts.get(k as usize) {
                Some(&ConstKind::Number(x)) => {
                    let f = self.b.ins().f64const(x);
                    self.inl_acc_number(st, f, p);
                }
                _ => {
                    let src = self
                        .b
                        .ins()
                        .iconst(PTR, st.c.pool + i64::from(k) * L::SIZE as i64);
                    let acc = self.acc_addr();
                    self.copy(acc, src);
                    self.b.ins().jump(next, &[]);
                }
            },
            Insn::LdaThisArg | Insn::LdaFunc | Insn::LdaArg(_) => {
                let src = match insn {
                    Insn::LdaThisArg => Some(st.this),
                    Insn::LdaFunc => Some(st.callee),
                    Insn::LdaArg(i) => {
                        let Insn::Call { argc, .. } = self.code.insns[self.o_pc()] else {
                            unreachable!("inlined at a call")
                        };
                        (i < argc).then_some(st.args + i)
                    }
                    _ => unreachable!(),
                };
                let acc = self.acc_addr();
                match src {
                    Some(r) => {
                        let a = self.reg_addr(r);
                        self.copy(acc, a);
                    }
                    None => self.store_tag(acc, L::TAG_UNDEFINED),
                }
                self.b.ins().jump(next, &[]);
            }
            Insn::Ldar(r) => {
                let a = self.inl_reg(st, r);
                let acc = self.acc_addr();
                self.copy(acc, a);
                self.b.ins().jump(next, &[]);
            }
            Insn::Star(r) | Insn::Mov { dst: r, .. } => {
                if let InlReg::Raw(_) = st.c.regs[r as usize] {
                    // Raw values own nothing: strings, symbols and BigInts
                    // copy like the rest (the inlined body reaches no
                    // safepoint, so their table entries stay alive).
                    let dst = self.inl_reg(st, r);
                    match insn {
                        Insn::Mov { src, .. } => {
                            let src = self.inl_reg(st, src);
                            let w0 = self.b.ins().load(types::I64, mem(), src, 0);
                            let w1 = self.b.ins().load(types::I64, mem(), src, 8);
                            self.b.ins().store(mem(), w0, dst, 0);
                            self.b.ins().store(mem(), w1, dst, 8);
                        }
                        _ => self.star(dst),
                    }
                }
                // An alias register's only write: reads see the alias.
                self.b.ins().jump(next, &[]);
            }
            Insn::GetNamed { obj, ic, .. } => {
                let bail = self.inl_bail(st, p);
                let Some(site) = st.c.src.ic_addr(ic) else {
                    self.b.ins().jump(bail, &[]);
                    return;
                };
                let ra = self.inl_reg(st, obj);
                let site = self.b.ins().iconst(PTR, site);
                let k = st.c.src.ic_kind(ic);
                let va = if k == kind::PROTO_DATA {
                    let depth = oxide_js_vm::ic::head_depth(st.c.src.ic_head(ic));
                    self.proto_data_slot(o, ra, site, depth, bail)
                } else {
                    self.own_data_slot(o, ra, site, bail, None)
                };
                let acc = self.acc_addr();
                self.copy(acc, va);
                self.b.ins().jump(next, &[]);
            }
            Insn::SetNamed { obj, ic, .. } => {
                let bail = self.inl_bail(st, p);
                let Some(site) = st.c.src.ic_addr(ic) else {
                    self.b.ins().jump(bail, &[]);
                    return;
                };
                let ra = self.inl_reg(st, obj);
                let site = self.b.ins().iconst(PTR, site);
                let acc = self.acc_addr();
                let va = self.own_data_slot(o, ra, site, bail, Some(acc));
                self.copy_raw_out(va, acc);
                self.b.ins().jump(next, &[]);
            }
            Insn::LdaGlobal { ic, .. } => {
                let bail = self.inl_bail(st, p);
                let (Some(site), Some(icl)) = (st.c.src.ic_addr(ic), o.ic) else {
                    self.b.ins().jump(bail, &[]);
                    return;
                };
                let k = st.c.src.ic_kind(ic);
                let site = self.b.ins().iconst(PTR, site);
                let va = self.global_slot(o, &icl, site, k, false, bail);
                let acc = self.acc_addr();
                if k == kind::GLOBAL_LEX {
                    self.copy_in(acc, va);
                } else {
                    self.copy(acc, va);
                }
                self.b.ins().jump(next, &[]);
            }
            Insn::Binary { op, lhs } => {
                let la = self.inl_reg(st, lhs);
                let x = self.inl_num(st, la, p);
                let acc = self.acc_addr();
                let y = self.inl_num(st, acc, p);
                self.inl_binary(st, op, x, y, p);
            }
            Insn::BinaryReg { op, lhs, rhs } => {
                let la = self.inl_reg(st, lhs);
                let x = self.inl_num(st, la, p);
                let ra = self.inl_reg(st, rhs);
                let y = self.inl_num(st, ra, p);
                self.inl_binary(st, op, x, y, p);
            }
            Insn::BinaryInt { op, lhs, imm } => {
                let la = self.inl_reg(st, lhs);
                let x = self.inl_num(st, la, p);
                let y = self.b.ins().f64const(f64::from(imm));
                self.inl_binary(st, op, x, y, p);
            }
            Insn::Unary(UnOp::Not) => {
                let c = self.inl_truth(st, p);
                let nc = self.b.ins().bxor_imm_s(c, 1);
                let acc = self.acc_addr();
                self.store_bool(acc, nc, false);
                self.b.ins().jump(next, &[]);
            }
            Insn::Unary(op) => {
                let acc = self.acc_addr();
                let x = self.inl_num(st, acc, p);
                let r = match op {
                    UnOp::Inc => {
                        let one = self.b.ins().f64const(1.0);
                        self.b.ins().fadd(x, one)
                    }
                    UnOp::Dec => {
                        let one = self.b.ins().f64const(1.0);
                        self.b.ins().fsub(x, one)
                    }
                    _ => self.b.ins().fneg(x),
                };
                self.inl_acc_number(st, r, p);
            }
            Insn::Jump(t) => {
                self.b.ins().jump(st.blocks[t as usize], &[]);
            }
            Insn::JumpIfTrue(t) | Insn::JumpIfFalse(t) => {
                let c = self.inl_truth(st, p);
                let (yes, no) = if matches!(insn, Insn::JumpIfTrue(_)) {
                    (st.blocks[t as usize], next)
                } else {
                    (next, st.blocks[t as usize])
                };
                self.b.ins().brif(c, yes, &[], no, &[]);
            }
            Insn::JumpIfNullish(t)
            | Insn::JumpIfNotNullish(t)
            | Insn::JumpIfUndefined(t)
            | Insn::JumpIfNotUndefined(t) => {
                let acc = self.acc_addr();
                let tag = self.tag(acc);
                let c = match insn {
                    Insn::JumpIfNullish(_) | Insn::JumpIfNotNullish(_) => self.b.ins().icmp_imm_s(
                        IntCC::UnsignedLessThanOrEqual,
                        tag,
                        i64::from(L::TAG_NULL),
                    ),
                    _ => self
                        .b
                        .ins()
                        .icmp_imm_s(IntCC::Equal, tag, i64::from(L::TAG_UNDEFINED)),
                };
                let tb = st.blocks[t as usize];
                let (yes, no) = if matches!(insn, Insn::JumpIfNullish(_) | Insn::JumpIfUndefined(_))
                {
                    (tb, next)
                } else {
                    (next, tb)
                };
                self.b.ins().brif(c, yes, &[], no, &[]);
            }
            Insn::Return => {
                let pc = self.o_pc();
                self.next(pc);
            }
            _ => {
                // `inline::classify` admits nothing else.
                let bail = self.inl_bail(st, p);
                self.b.ins().jump(bail, &[]);
            }
        }
    }

    /// `x op y` on Numbers into the accumulator (callee instruction `p`).
    fn inl_binary(&mut self, st: &mut Inl, op: BinOp, x: V, y: V, p: usize) {
        let cmp = |cc| -> Option<FloatCC> { Some(cc) };
        let cc = match op {
            BinOp::Lt => cmp(FloatCC::LessThan),
            BinOp::Gt => cmp(FloatCC::GreaterThan),
            BinOp::LtEq => cmp(FloatCC::LessThanOrEqual),
            BinOp::GtEq => cmp(FloatCC::GreaterThanOrEqual),
            BinOp::Eq | BinOp::StrictEq => cmp(FloatCC::Equal),
            BinOp::NotEq | BinOp::StrictNotEq => cmp(FloatCC::NotEqual),
            _ => None,
        };
        if let Some(cc) = cc {
            let c = self.b.ins().fcmp(cc, x, y);
            let acc = self.acc_addr();
            self.store_bool(acc, c, false);
            self.b.ins().jump(st.blocks[p + 1], &[]);
            return;
        }
        let r = match op {
            BinOp::Add => self.b.ins().fadd(x, y),
            BinOp::Sub => self.b.ins().fsub(x, y),
            BinOp::Mul => self.b.ins().fmul(x, y),
            BinOp::Div => self.b.ins().fdiv(x, y),
            BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr => {
                let a = self.inl_int32(st, x, p);
                let b = self.inl_int32(st, y, p);
                let i = match op {
                    BinOp::BitAnd => self.b.ins().band(a, b),
                    BinOp::BitOr => self.b.ins().bor(a, b),
                    BinOp::BitXor => self.b.ins().bxor(a, b),
                    BinOp::Shl => self.b.ins().ishl(a, b),
                    _ => self.b.ins().sshr(a, b),
                };
                self.b.ins().fcvt_from_sint(types::F64, i)
            }
            _ => {
                // `inline::classify` admits no other operator.
                let bail = self.inl_bail(st, p);
                self.b.ins().jump(bail, &[]);
                return;
            }
        };
        self.inl_acc_number(st, r, p);
    }
}
