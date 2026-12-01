//! The optimizing tier's lowering (see `docs/design-optjit.md` and
//! [`crate::opt`]): the baseline translation with numbers unboxed.
//!
//! Registers the plan unboxes are Cranelift variables (`i32` or `f64`); the
//! accumulator is tracked here (in memory, or an unboxed `i32` / `f64` /
//! Boolean in a variable) and is in memory at every leader (boxed at the
//! incoming edges when it is live there). Instructions on unboxed values are
//! lowered here without tag checks; values of unknown type consumed as
//! numbers are guarded, and a failed guard *deoptimizes*: it writes the
//! frame back (the accumulator and the unboxed registers that are defined)
//! and returns the instruction's pc to the interpreter, which runs it again.
//! Every other instruction is lowered by the baseline's emitter after its
//! unboxed operands are written back; the baseline's exits write back the
//! unboxed registers through [`Tx::opt_flush_exit`].
//!
//! The baseline translation (no plan) gets the optimizing tier's hooks
//! here too: the hotness counter at the function entry and at loop
//! back-edges, and the transfer into the optimized code (at pc 0, or OSR at
//! a loop header).

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{
    Block, BlockArg, InstBuilder, JumpTableData, MemFlagsData, Value as V, types,
};
use cranelift_frontend::{FunctionBuilder, Variable};
use oxide_js_bytecode::code::{BinOp, Insn, UnOp};
use oxide_js_vm::value::raw_layout as L;

use super::elements::{KINDS, UINT8_CLAMPED, raw};
use super::{ConstKind, PTR, Rhs, Tx, mem};
use crate::opt::{
    MathOp, OpKind, Plan, REASON_ENTRY, REASON_KEEP, Rep, StrOp, Ty, binary_kind, number_ty, unary_kind,
};
use crate::rt;
use crate::rt::ObjLayout;
use oxide_js_vm::object::kind_tags;

/// Where the accumulator is during the lowering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Acc {
    /// In the VM's accumulator.
    Mem,
    /// An unboxed `i32` (in `acc_i32`).
    I32,
    /// An unboxed `f64` (in `acc_f64`).
    F64,
    /// An unboxed Boolean (`i8` 0 / 1 in `acc_b`).
    Bool,
}

/// The lowering state of the optimizing tier.
pub(crate) struct OptTx<'a> {
    plan: &'a Plan,
    vars: Vec<Option<Variable>>,
    acc: Acc,
    acc_i32: Variable,
    acc_f64: Variable,
    acc_b: Variable,
    /// The instruction being lowered.
    pc: usize,
    /// An object register whose own data property was read with its shape
    /// (the cell's payload address is in `known_ob`): nothing since could
    /// move the cell or change the shape (no helper that allocates or runs
    /// JavaScript, no write to the register, or a slow path that checked
    /// the shape again), so later reads of the same object skip the handle
    /// and shape checks. `known_in`: as it was before the instruction being
    /// lowered. Kept across forward edges into leaders that are not entry
    /// points when every edge carries the same knowledge (`edge_known`).
    known: Option<(u32, u32)>,
    known_in: Option<(u32, u32)>,
    known_ob: Variable,
    /// For each pc: the knowledge the forward jumps lowered so far carry
    /// there (`None`: no jump yet; all jumps must agree) and how many.
    edge_known: Vec<Option<Option<(u32, u32)>>>,
    edge_seen: Vec<u32>,
    /// Deopt blocks to fill once the instruction is complete:
    /// `(block, pc, accumulator)`; and those made so far by key.
    pending: Vec<(Block, usize, Acc)>,
    made: std::collections::HashMap<(usize, u8), Block>,
    /// The number of frames when the code was entered (its frame is the top
    /// one then), for writing the frame back after helpers pushed frames.
    depth: Option<V>,
}

impl<'a> OptTx<'a> {
    pub(super) fn new(b: &mut FunctionBuilder<'_>, plan: &'a Plan) -> OptTx<'a> {
        let vars = plan
            .rep
            .iter()
            .map(|r| match r {
                Rep::I32 => Some(b.declare_var(types::I32)),
                Rep::F64 => Some(b.declare_var(types::F64)),
                Rep::Boxed => None,
            })
            .collect();
        OptTx {
            plan,
            vars,
            acc: Acc::Mem,
            acc_i32: b.declare_var(types::I32),
            acc_f64: b.declare_var(types::F64),
            acc_b: b.declare_var(types::I8),
            pc: 0,
            known: None,
            known_in: None,
            known_ob: b.declare_var(PTR),
            edge_known: vec![None; plan.entry.len() + 1],
            edge_seen: vec![0; plan.entry.len() + 1],
            pending: Vec::new(),
            made: std::collections::HashMap::new(),
            depth: None,
        }
    }
}

/// A number during the lowering: an `i32` (`int`) or an `f64`.
#[derive(Clone, Copy)]
struct Num {
    v: V,
    int: bool,
}

impl<'a> Tx<'a, '_> {
    fn o(&self) -> &OptTx<'a> {
        self.opt.as_ref().expect("optimizing mode")
    }

    fn o_mut(&mut self) -> &mut OptTx<'a> {
        self.opt.as_mut().expect("optimizing mode")
    }

    pub(super) fn plan(&self) -> &Plan {
        self.o().plan
    }

    /// The instruction being lowered.
    pub(super) fn o_pc(&self) -> usize {
        self.o().pc
    }

    // ------------------------------------------------ baseline tier-up

    /// The baseline function's entry: at pc 0, continue in the optimized
    /// code if it is installed, else count the call (and tier up when the
    /// counter runs out); then the dispatch.
    pub(super) fn emit_tier_up_entry(&mut self, pc: V) {
        if self.slot == 0 {
            self.b.ins().jump(self.dispatch, &[BlockArg::Value(pc)]);
            return;
        }
        let slot = self.b.ins().iconst(PTR, self.slot);
        let chk = self.b.create_block();
        let is0 = self.b.ins().icmp_imm_s(IntCC::Equal, pc, 0);
        self.b
            .ins()
            .brif(is0, chk, &[], self.dispatch, &[BlockArg::Value(pc)]);
        self.b.switch_to_block(chk);
        let e = self.b.ins().load(PTR, mem(), slot, rt::SLOT_OPT_ENTRY);
        let has = self.b.ins().icmp_imm_s(IntCC::NotEqual, e, 0);
        let go = self.b.create_block();
        let cnt = self.b.create_block();
        self.b.ins().brif(has, go, &[], cnt, &[]);
        self.b.switch_to_block(go);
        self.call_opt_entry(slot, 0);
        self.b.switch_to_block(cnt);
        let zero = self.iconst32(0);
        let tier = self.cold_block();
        self.count_down(slot, tier, self.dispatch, &[BlockArg::Value(zero)]);
        self.b.switch_to_block(tier);
        let ctx = self.ctx();
        let r = self
            .call(self.sig_tier, self.helpers.tier_up, &[ctx, slot, zero])
            .expect("tier-up returns a value");
        let go2 = self.b.create_block();
        self.b
            .ins()
            .brif(r, go2, &[], self.dispatch, &[BlockArg::Value(zero)]);
        self.b.switch_to_block(go2);
        self.call_opt_entry(slot, 0);
    }

    /// Decrements the slot's counter; jumps to `tier` when it ran out,
    /// else to `cont`.
    fn count_down(&mut self, slot: V, tier: Block, cont: Block, args: &[BlockArg]) {
        let c = self.b.ins().load(types::I64, mem(), slot, rt::SLOT_COUNTER);
        let c = self.b.ins().iadd_imm_s(c, -1);
        self.b.ins().store(mem(), c, slot, rt::SLOT_COUNTER);
        let out = self.b.ins().icmp_imm_s(IntCC::SignedLessThanOrEqual, c, 0);
        self.b.ins().brif(out, tier, &[], cont, args);
    }

    /// Runs the slot's optimized entry from `pc` and returns its exit code.
    fn call_opt_entry(&mut self, slot: V, pc: usize) {
        let e = self.b.ins().load(PTR, mem(), slot, rt::SLOT_OPT_ENTRY);
        let ctx = self.ctx();
        let p = self.iconst32(pc as i64);
        let inst = self.b.ins().call_indirect(self.sig_entry, e, &[ctx, p]);
        let r = self.b.inst_results(inst)[0];
        self.b.ins().return_(&[r]);
    }

    /// At a baseline back-edge to `target`: counts the iteration and, once
    /// the counter runs out and the optimized code is ready, continues in it
    /// at the loop header (on-stack replacement).
    pub(super) fn tier_up_backedge(&mut self, target: usize) {
        if self.slot == 0 || self.opt.is_some() {
            return;
        }
        let slot = self.b.ins().iconst(PTR, self.slot);
        let tier = self.cold_block();
        let cont = self.b.create_block();
        self.count_down(slot, tier, cont, &[]);
        self.b.switch_to_block(tier);
        let ctx = self.ctx();
        let p = self.iconst32(target as i64);
        let r = self
            .call(self.sig_tier, self.helpers.tier_up, &[ctx, slot, p])
            .expect("tier-up returns a value");
        let go = self.cold_block();
        self.b.ins().brif(r, go, &[], cont, &[]);
        self.b.switch_to_block(go);
        self.call_opt_entry(slot, target);
        self.b.switch_to_block(cont);
    }

    // --------------------------------------------------- entry points

    /// The optimized code's dispatch: its entry points load the unboxed
    /// registers live there (checking their types); other pcs return to the
    /// interpreter.
    pub(super) fn emit_opt_dispatch(&mut self, n: usize) {
        self.b.switch_to_block(self.dispatch);
        let pc = self.b.block_params(self.dispatch)[0];
        let pc64 = self.b.ins().uextend(types::I64, pc);
        let default = self
            .b
            .func
            .dfg
            .block_call(self.exit, &[BlockArg::Value(pc64)]);
        let mut entries = Vec::new();
        let table: Vec<_> = (0..=n)
            .map(|i| {
                if i < n && self.plan().entry[i] {
                    let e = self.b.create_block();
                    entries.push((i, e));
                    self.b.func.dfg.block_call(e, &[])
                } else {
                    default
                }
            })
            .collect();
        let jt = self
            .b
            .create_jump_table(JumpTableData::new(default, &table));
        self.b.ins().br_table(pc, jt);
        let slot = self.slot;
        for (i, e) in entries {
            self.b.switch_to_block(e);
            let loads = self.plan().entry_loads[i].clone();
            let mut fails = Vec::new();
            for r in loads {
                let a = self.reg_addr(r);
                let fail = self.cold_block();
                let f = self.checked_number(a, fail);
                let rep = self.plan().rep[r as usize];
                let v = if rep == Rep::I32 {
                    let (ok, i) = self.f64_to_i32_exact(f);
                    self.guard(ok, fail);
                    i
                } else {
                    f
                };
                let var = self.o().vars[r as usize].expect("unboxed register");
                self.b.def_var(var, v);
                fails.push((fail, r));
            }
            let blk = self.blocks[i];
            self.b.ins().jump(blk, &[]);
            // A failed check leaves the frame as it is (nothing was
            // unboxed yet): the interpreter runs from the entry pc.
            for (fail, r) in fails {
                self.b.switch_to_block(fail);
                let s = self.b.ins().iconst(PTR, slot);
                let reason = self.iconst32(i64::from(REASON_ENTRY | r));
                let ctx = self.ctx();
                self.call(self.sig_deopt, self.helpers.deopt, &[ctx, s, reason]);
                let p = self.b.ins().iconst(types::I64, i as i64);
                self.b.ins().return_(&[p]);
            }
        }
    }

    /// `(f is an int32 other than -0, its value)`.
    fn f64_to_i32_exact(&mut self, f: V) -> (V, V) {
        let i = self.b.ins().fcvt_to_sint_sat(types::I32, f);
        let back = self.b.ins().fcvt_from_sint(types::F64, i);
        let same = self.b.ins().fcmp(FloatCC::Equal, back, f);
        // -0: equal to 0 but with the sign bit set.
        let bits = self
            .b
            .ins()
            .bitcast(types::I64, MemFlagsData::new(), f);
        let neg_zero = self.b.ins().icmp_imm_s(IntCC::Equal, bits, i64::MIN);
        let not_nz = self.b.ins().bxor_imm_s(neg_zero, 1);
        let ok = self.b.ins().band(same, not_nz);
        (ok, i)
    }

    // ------------------------------------------------ write-back, deopt

    /// Records the frame depth at the entry (see [`OptTx`]).
    pub(super) fn opt_prologue(&mut self) {
        let d = match self.obj {
            Some(o) => {
                let vm = self.vm_addr();
                self.b.ins().load(
                    types::I64,
                    mem(),
                    vm,
                    (o.f.frames + o.vec_len as usize) as i32,
                )
            }
            None => {
                let ctx = self.ctx();
                self.call(self.sig_depth, self.helpers.depth, &[ctx])
                    .expect("depth returns a value")
            }
        };
        self.o_mut().depth = Some(d);
    }

    /// Writes unboxed register `r` back to the frame at register address
    /// `base` (the context's registers if `None`).
    fn flush_reg_at(&mut self, r: u32, base: Option<V>) {
        let Some(var) = self.o().vars.get(r as usize).copied().flatten() else {
            return;
        };
        let v = self.b.use_var(var);
        let a = match base {
            Some(b) => self.b.ins().iadd_imm_s(b, i64::from(r) * L::SIZE as i64),
            None => self.reg_addr(r),
        };
        if self.plan().rep[r as usize] == Rep::I32 {
            self.store_int(a, v);
        } else {
            self.store_number(a, v);
        }
    }

    /// Writes unboxed register `r` back to the frame.
    pub(super) fn flush_reg(&mut self, r: u32) {
        self.flush_reg_at(r, None);
    }

    /// At an exit from the instruction being lowered: writes back the
    /// unboxed registers defined there (no-op in the baseline).
    pub(super) fn opt_flush_exit(&mut self) {
        let Some(o) = &self.opt else {
            return;
        };
        let regs = o.plan.exit_regs(o.pc);
        if regs.is_empty() {
            return;
        }
        // A helper may have pushed frames: find this frame's registers.
        let depth = o.depth.expect("prologue ran");
        let ctx = self.ctx();
        let base = self
            .call(self.sig_frame_regs, self.helpers.frame_regs, &[ctx, depth])
            .expect("frame_regs returns a value");
        for r in regs {
            self.flush_reg_at(r, Some(base));
        }
    }

    /// Stores an accumulator held as `acc` into the VM's accumulator.
    fn box_acc(&mut self, acc: Acc) {
        let a = self.acc_addr();
        match acc {
            Acc::Mem => {}
            Acc::I32 => {
                let v = self.b.use_var(self.o().acc_i32);
                self.store_int(a, v);
            }
            Acc::F64 => {
                let v = self.b.use_var(self.o().acc_f64);
                self.store_number(a, v);
            }
            Acc::Bool => {
                let v = self.b.use_var(self.o().acc_b);
                self.store_bool(a, v, false);
            }
        }
    }

    /// Moves the accumulator to memory.
    pub(super) fn materialize_acc(&mut self) {
        let acc = self.o().acc;
        self.box_acc(acc);
        self.o_mut().acc = Acc::Mem;
    }

    /// The block deoptimizing at `pc` with the current accumulator (filled
    /// once the instruction is lowered, see [`Tx::fill_deopts`]).
    fn deopt_block(&mut self, pc: usize) -> Block {
        let acc = self.o().acc;
        let key = (pc, acc as u8);
        if let Some(&b) = self.o().made.get(&key) {
            return b;
        }
        let blk = self.cold_block();
        let o = self.o_mut();
        o.pending.push((blk, pc, acc));
        o.made.insert(key, blk);
        blk
    }

    /// Continues if `cond`, else deoptimizes at `pc`.
    fn guard_deopt(&mut self, cond: V, pc: usize) {
        let d = self.deopt_block(pc);
        self.guard(cond, d);
    }

    /// Fills the deopt blocks requested so far.
    fn fill_deopts(&mut self) {
        let pending = std::mem::take(&mut self.o_mut().pending);
        for (blk, pc, acc) in pending {
            self.b.switch_to_block(blk);
            self.box_acc(acc);
            let regs = self.plan().exit_regs(pc);
            for r in regs {
                self.flush_reg(r);
            }
            let s = self.b.ins().iconst(PTR, self.slot);
            let reason = self.iconst32(pc as i64);
            let ctx = self.ctx();
            self.call(self.sig_deopt, self.helpers.deopt, &[ctx, s, reason]);
            let p = self.b.ins().iconst(types::I64, pc as i64);
            self.b.ins().return_(&[p]);
        }
    }

    // ---------------------------------------------------------- numbers

    /// Stores number `n` into raw storage at `a` (an int32 word if it is
    /// an int32).
    fn store_num(&mut self, a: V, n: Num) {
        if n.int {
            self.store_int(a, n.v);
        } else {
            self.store_number(a, n.v);
        }
    }

    fn num_f64(&mut self, n: Num) -> V {
        if n.int {
            self.b.ins().fcvt_from_sint(types::F64, n.v)
        } else {
            n.v
        }
    }

    /// ToInt32.
    fn num_int32(&mut self, n: Num) -> V {
        if n.int {
            return n.v;
        }
        let f = n.v;
        let done = self.b.create_block();
        let r = self.b.append_block_param(done, types::I32);
        let fast = self.b.create_block();
        let slow = self.cold_block();
        let ok = self.int_convertible(f);
        self.b.ins().brif(ok, fast, &[], slow, &[]);
        self.b.switch_to_block(fast);
        let i = self.emit_to_int32(f);
        self.b.ins().jump(done, &[BlockArg::Value(i)]);
        self.b.switch_to_block(slow);
        let i = self
            .call(self.sig_f2i, self.helpers.to_int32, &[f])
            .expect("to_int32 returns a value");
        self.b.ins().jump(done, &[BlockArg::Value(i)]);
        self.b.switch_to_block(done);
        r
    }

    /// The Number at address `a` of type `ty` (guarded unless `ty` is a
    /// number type; deopt at `pc`).
    fn mem_num(&mut self, a: V, ty: Ty, pc: usize) -> Num {
        if ty == Ty::I32 {
            // An int32 (a double or an int32 word): the low word of an int32
            // word, else the double converted.
            let w = self.word(a);
            let int = self.w_is_int32(w);
            let done = self.b.create_block();
            let r = self.b.append_block_param(done, types::I32);
            let ib = self.b.create_block();
            let db = self.b.create_block();
            self.b.ins().brif(int, ib, &[], db, &[]);
            self.b.switch_to_block(ib);
            let i = self.b.ins().ireduce(types::I32, w);
            self.b.ins().jump(done, &[BlockArg::Value(i)]);
            self.b.switch_to_block(db);
            let f = self.b.ins().bitcast(types::F64, MemFlagsData::new(), w);
            let i = self.b.ins().fcvt_to_sint_sat(types::I32, f);
            self.b.ins().jump(done, &[BlockArg::Value(i)]);
            self.b.switch_to_block(done);
            return Num { v: r, int: true };
        }
        let f = if ty.is_num() {
            self.number(a)
        } else {
            let d = self.deopt_block(pc);
            self.checked_number(a, d)
        };
        Num { v: f, int: false }
    }

    /// The accumulator as a number (before instruction `pc`).
    fn acc_num(&mut self, pc: usize) -> Num {
        match self.o().acc {
            Acc::I32 => Num {
                v: self.b.use_var(self.o().acc_i32),
                int: true,
            },
            Acc::F64 => Num {
                v: self.b.use_var(self.o().acc_f64),
                int: false,
            },
            Acc::Bool | Acc::Mem => {
                self.materialize_acc();
                let ty = self.plan().acc_in[pc];
                let a = self.acc_addr();
                self.mem_num(a, ty, pc)
            }
        }
    }

    /// Register `r` as a number (before instruction `pc`).
    fn reg_num(&mut self, r: u32, pc: usize) -> Num {
        if let Some(var) = self.o().vars.get(r as usize).copied().flatten() {
            let int = self.plan().rep[r as usize] == Rep::I32;
            return Num {
                v: self.b.use_var(var),
                int,
            };
        }
        let ty = self.plan().reg_ty(r);
        let a = self.reg_addr(r);
        self.mem_num(a, ty, pc)
    }

    /// Sets the accumulator to number `n`.
    fn set_acc_num(&mut self, n: Num) {
        if n.int {
            let var = self.o().acc_i32;
            self.b.def_var(var, n.v);
            self.o_mut().acc = Acc::I32;
        } else {
            let var = self.o().acc_f64;
            self.b.def_var(var, n.v);
            self.o_mut().acc = Acc::F64;
        }
    }

    fn set_acc_bool(&mut self, c: V) {
        let var = self.o().acc_b;
        self.b.def_var(var, c);
        self.o_mut().acc = Acc::Bool;
    }

    /// Converts number `n` to register `r`'s representation.
    fn num_rep(&mut self, n: Num, r: u32) -> V {
        match self.plan().rep[r as usize] {
            Rep::I32 => {
                debug_assert!(n.int, "an i32 register gets an f64");
                n.v
            }
            _ => self.num_f64(n),
        }
    }

    // ---------------------------------------------------------- control

    /// Jumps from instruction `pc` to `target` (a leader if it is not
    /// `pc + 1`), boxing the accumulator if it is live there.
    fn opt_goto(&mut self, pc: usize, target: usize) {
        self.prepare_edge(target);
        let blk = self.edge(pc, target);
        self.b.ins().jump(blk, &[]);
    }

    /// Before an edge to `target`: leaders take the accumulator in memory.
    fn prepare_edge(&mut self, target: usize) {
        let leader = target >= self.runs.len() || self.runs[target] > 0;
        if leader && self.o().acc != Acc::Mem {
            let live = self.plan().acc_live.get(target).copied().unwrap_or(false);
            if live {
                let acc = self.o().acc;
                self.box_acc(acc);
            }
        }
    }

    /// Branches on `c` (an `i8`) from instruction `from` to `t` or `f`.
    fn opt_branch(&mut self, from: usize, c: V, t: usize, f: usize) {
        self.prepare_edge(t);
        self.prepare_edge(f);
        let tb = self.edge(from, t);
        let fb = self.edge(from, f);
        self.b.ins().brif(c, tb, &[], fb, &[]);
    }

    /// The accumulator's truthiness as an `i8`, if it is known to be a
    /// Boolean or a Number.
    fn acc_truth(&mut self, pc: usize) -> Option<V> {
        let zero_cmp = |tx: &mut Self, f: V| {
            let z = tx.b.ins().f64const(0.0);
            tx.b.ins().fcmp(FloatCC::OrderedNotEqual, f, z)
        };
        match self.o().acc {
            Acc::Bool => Some(self.b.use_var(self.o().acc_b)),
            Acc::I32 => {
                let v = self.b.use_var(self.o().acc_i32);
                Some(self.b.ins().icmp_imm_s(IntCC::NotEqual, v, 0))
            }
            Acc::F64 => {
                let v = self.b.use_var(self.o().acc_f64);
                Some(zero_cmp(self, v))
            }
            Acc::Mem => match self.plan().acc_in[pc] {
                Ty::Bool => {
                    let a = self.acc_addr();
                    // A Boolean's value is bit 0 of its word.
                    let v = self.b.ins().uload8(types::I32, mem(), a, 0);
                    let v = self.b.ins().band_imm_s(v, 1);
                    Some(self.b.ins().icmp_imm_s(IntCC::NotEqual, v, 0))
                }
                Ty::I32 | Ty::F64 => {
                    let a = self.acc_addr();
                    let f = self.number(a);
                    Some(zero_cmp(self, f))
                }
                _ => None,
            },
        }
    }

    // ------------------------------------------------------ instructions

    /// Lowers instruction `pc` in optimizing mode.
    pub(super) fn opt_emit(&mut self, pc: usize) {
        self.o_mut().pc = pc;
        if self.runs[pc] > 0 {
            self.o_mut().acc = Acc::Mem;
            let k = self.known_at_leader(pc);
            self.o_mut().known = k;
        }
        let k = self.o_mut().known.take();
        self.o_mut().known_in = k;
        let native = if self.opt_inline_call(pc) {
            false
        } else if self.opt_native(pc) {
            true
        } else {
            self.generic(pc);
            false
        };
        // What keeps the object known: instructions that never run a
        // helper that allocates or runs JavaScript, and those whose slow
        // path checks the shape again (`recheck_known`).
        let insn = self.code.insns[pc];
        let keeps = match insn {
            Insn::Star(r) | Insn::Mov { dst: r, .. } => k.is_some_and(|(o, ..)| o != r),
            Insn::Ldar(_)
            | Insn::LdaInt(_)
            | Insn::LdaConst(_)
            | Insn::LdaUndefined
            | Insn::LdaNull
            | Insn::LdaTrue
            | Insn::LdaFalse
            | Insn::LdaThisArg
            | Insn::LdaArg(_) => true,
            Insn::Binary { .. }
            | Insn::BinaryReg { .. }
            | Insn::BinaryInt { .. }
            | Insn::Unary(_)
            | Insn::GetNamed { .. }
            | Insn::Jump(_)
            | Insn::JumpIfTrue(_)
            | Insn::JumpIfFalse(_)
            | Insn::JumpIfIntEq { .. } => native,
            Insn::GetKeyed { .. } | Insn::SetNamed { .. } => native && !self.plan().no_keep[pc],
            _ => false,
        };
        if !keeps {
            self.o_mut().known = None;
        } else if self.o().known.is_none() {
            self.o_mut().known = k;
        }
        // Forward jumps lowered here carry the knowledge to their target.
        if let Some(t) = crate::codegen::target(&insn).map(|t| t as usize)
            && t > pc
            && t < self.o().edge_seen.len()
        {
            let k = if native { self.o().known } else { None };
            let o = self.o_mut();
            o.edge_seen[t] += 1;
            o.edge_known[t] = Some(match o.edge_known[t] {
                None => k,
                Some(e) if e == k => k,
                Some(_) => None,
            });
        }
        self.fill_deopts();
    }

    /// The knowledge of `known` at the start of leader `pc`: none at entry
    /// points; else what the fall-through edge (if any) and every forward
    /// jump to `pc` agree on (a jump not lowered yet, or lowered without
    /// recording, leaves nothing known).
    fn known_at_leader(&self, pc: usize) -> Option<(u32, u32)> {
        let plan = self.plan();
        if pc >= plan.entry.len() || plan.entry[pc] {
            return None;
        }
        let o = self.o();
        if o.edge_seen[pc] != plan.fwd_preds[pc] {
            return None;
        }
        let fall = pc > 0 && crate::opt::falls_through(&self.code.insns[pc - 1]);
        match (fall, o.edge_known[pc]) {
            (true, None) => o.known,
            (true, Some(e)) => (e == o.known).then_some(e).flatten(),
            (false, Some(e)) => e,
            (false, None) => None,
        }
    }

    /// On the slow path of instruction `pc` (after the generic code): checks
    /// again that the object `known_in` describes still has its shape, so
    /// the knowledge survives the instruction (see `known`), or leaves
    /// optimized code after the instruction (the recompiled code does not
    /// keep it across `pc`, see [`REASON_KEEP`]).
    fn recheck_known(&mut self, o: &ObjLayout, pc: usize) {
        let Some((r, shape)) = self.o().known_in else {
            return;
        };
        if self.plan().no_keep[pc] || pc + 1 >= self.plan().entry.len() {
            return;
        }
        let fail = self.cold_block();
        let ob = self.checked_shape(o, r, shape, fail);
        let var = self.o().known_ob;
        self.b.def_var(var, ob);
        let cont = self.b.create_block();
        self.b.ins().jump(cont, &[]);
        // Leave after the instruction, as a deopt at `pc + 1` would.
        self.b.switch_to_block(fail);
        let acc = self.o().acc;
        self.box_acc(acc);
        let regs = self.plan().exit_regs(pc + 1);
        for r in regs {
            self.flush_reg(r);
        }
        let s = self.b.ins().iconst(PTR, self.slot);
        let reason = self.iconst32(i64::from(REASON_KEEP | pc as u32));
        let ctx = self.ctx();
        self.call(self.sig_deopt, self.helpers.deopt, &[ctx, s, reason]);
        let p = self.b.ins().iconst(types::I64, pc as i64 + 1);
        self.b.ins().return_(&[p]);
        self.b.switch_to_block(cont);
    }

    /// The payload address of the object in register `r` after checking
    /// its handle, that it has `shape` and is an ordinary object or a
    /// function, or a jump to `d`.
    fn checked_shape(&mut self, o: &ObjLayout, r: u32, shape: u32, d: Block) -> V {
        let l = &o.l;
        let ra = self.reg_addr(r);
        let ob = self.value_object(o, ra, d, None);
        let want = self.iconst32(i64::from(shape as i32));
        let same = self.has_shape(o, ob, want);
        let ktag = self.b.ins().uload8(types::I32, mem(), ob, l.kind as i32);
        let ord = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, ktag, i64::from(kind_tags::ORDINARY));
        let func = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, ktag, i64::from(kind_tags::FUNCTION));
        let plain = self.b.ins().bor(ord, func);
        let ok = self.b.ins().band(same, plain);
        self.guard(ok, d);
        ob
    }

    /// Any instruction, through the baseline's emitter.
    fn generic(&mut self, pc: usize) {
        self.materialize_acc();
        let regs = if self.plan().covered[pc] {
            self.plan().exit_regs(pc)
        } else {
            self.plan().reads[pc].clone()
        };
        for r in regs {
            self.flush_reg(r);
        }
        self.emit(pc);
        self.o_mut().acc = Acc::Mem;
    }

    /// Lowers `pc` on unboxed values if it can; false: use [`Tx::generic`].
    fn opt_native(&mut self, pc: usize) -> bool {
        let insn = self.code.insns[pc];
        match insn {
            Insn::LdaInt(i) => {
                let v = self.iconst32(i64::from(i));
                self.set_acc_num(Num { v, int: true });
                self.opt_goto(pc, pc + 1);
                true
            }
            Insn::LdaConst(c) => match self.code.consts.get(c as usize) {
                Some(&ConstKind::Number(x)) => {
                    let n = if number_ty(x) == Ty::I32 {
                        Num {
                            v: self.iconst32(x as i64),
                            int: true,
                        }
                    } else {
                        Num {
                            v: self.b.ins().f64const(x),
                            int: false,
                        }
                    };
                    self.set_acc_num(n);
                    self.opt_goto(pc, pc + 1);
                    true
                }
                _ => false,
            },
            Insn::Ldar(r) => {
                if !self.plan().unboxed(r) {
                    return false;
                }
                let n = self.reg_num(r, pc);
                self.set_acc_num(n);
                self.opt_goto(pc, pc + 1);
                true
            }
            Insn::Star(r) => {
                if !self.plan().unboxed(r) {
                    // A boxed register gets an unboxed accumulator's value
                    // directly (the accumulator stays unboxed).
                    let a = self.reg_addr(r);
                    match self.o().acc {
                        Acc::I32 | Acc::F64 => {
                            let n = self.acc_num(pc);
                            self.store_num(a, n);
                        }
                        Acc::Bool => {
                            let v = self.b.use_var(self.o().acc_b);
                            self.store_bool(a, v, false);
                        }
                        Acc::Mem => return false,
                    }
                    self.opt_goto(pc, pc + 1);
                    return true;
                }
                let n = self.acc_num(pc);
                let v = self.num_rep(n, r);
                let var = self.o().vars[r as usize].expect("unboxed register");
                self.b.def_var(var, v);
                self.opt_goto(pc, pc + 1);
                true
            }
            Insn::Mov { src, dst } => {
                if !self.plan().unboxed(dst) {
                    if self.plan().unboxed(src) {
                        // Box into the destination's slot.
                        let n = self.reg_num(src, pc);
                        let a = self.reg_addr(dst);
                        self.store_num(a, n);
                        self.opt_goto(pc, pc + 1);
                        return true;
                    }
                    return false;
                }
                let n = self.reg_num(src, pc);
                let v = self.num_rep(n, dst);
                let var = self.o().vars[dst as usize].expect("unboxed register");
                self.b.def_var(var, v);
                self.opt_goto(pc, pc + 1);
                true
            }
            Insn::Binary { op, lhs } => self.opt_binary(pc, op, lhs, Rhs::Acc),
            Insn::BinaryReg { op, lhs, rhs } => self.opt_binary(pc, op, lhs, Rhs::Reg(rhs)),
            Insn::BinaryInt { op, lhs, imm } => self.opt_binary(pc, op, lhs, Rhs::Imm(imm)),
            Insn::Unary(op) => self.opt_unary(pc, op),
            Insn::Jump(t) => {
                self.opt_goto(pc, t as usize);
                true
            }
            Insn::JumpIfTrue(t) | Insn::JumpIfFalse(t) => {
                let Some(c) = self.acc_truth(pc) else {
                    return false;
                };
                let (yes, no) = if matches!(insn, Insn::JumpIfTrue(_)) {
                    (t as usize, pc + 1)
                } else {
                    (pc + 1, t as usize)
                };
                self.opt_branch(pc, c, yes, no);
                true
            }
            Insn::JumpIfIntEq { reg, value, target } => {
                if !self.plan().unboxed(reg) {
                    return false;
                }
                let n = self.reg_num(reg, pc);
                let c = if n.int {
                    self.b.ins().icmp_imm_s(IntCC::Equal, n.v, i64::from(value))
                } else {
                    let k = self.b.ins().f64const(f64::from(value));
                    self.b.ins().fcmp(FloatCC::Equal, n.v, k)
                };
                self.opt_branch(pc, c, target as usize, pc + 1);
                true
            }
            Insn::GetKeyed { obj } => self.opt_get_keyed(pc, obj),
            Insn::Call {
                callee, args, argc, ..
            } if self.plan().math[pc].is_some() => self.opt_math(pc, callee, args, argc),
            Insn::Call {
                callee, this, args, ..
            } if self.plan().strcall[pc].is_some() => self.opt_str_call(pc, callee, this, args),
            Insn::GetNamed { obj, .. } if self.plan().str_length[pc] => {
                self.opt_str_length(pc, obj)
            }
            Insn::GetNamed { obj, .. } if self.plan().array_length[pc] => {
                self.opt_array_length(pc, obj)
            }
            Insn::GetNamed { obj, ic, .. } if self.plan().named_num[pc] => {
                self.opt_get_named_num(pc, obj, ic)
            }
            Insn::GetNamed { obj, ic, .. } if self.plan().named_obj[pc] => {
                self.opt_get_named_obj(pc, obj, ic)
            }
            Insn::SetNamed { obj, ic, .. } => self.opt_set_named(pc, obj, ic),
            Insn::SetKeyed { obj, key } => self.opt_set_keyed(pc, obj, key),
            Insn::Return => {
                self.materialize_acc();
                self.exit_return(pc);
                true
            }
            _ => false,
        }
    }

    /// A `Math` call run inline: the callee must be the built-in's native
    /// function (else deopt at `pc`), the arguments numbers.
    fn opt_math(&mut self, pc: usize, callee: u32, args: u32, argc: u32) -> bool {
        let (Some(o), Some((op, f, off))) = (self.obj, self.plan().math[pc]) else {
            return false;
        };
        let plan = self.plan();
        let ok_arg =
            |r: u32| plan.reg_ty(r).is_num() || (plan.spec[pc] && plan.reg_ty(r) == Ty::Any);
        if plan.unboxed(callee) || !(args..args + argc).all(ok_arg) {
            return false;
        }
        let d = self.deopt_block(pc);
        self.guard_builtin(&o, callee, f, off, d);
        let x = self.reg_num(args, pc);
        let x = self.num_f64(x);
        let y = if argc > 1 {
            let y = self.reg_num(args + 1, pc);
            self.num_f64(y)
        } else {
            x
        };
        let r = match op {
            MathOp::Sqrt => self.b.ins().sqrt(x),
            MathOp::Abs => self.b.ins().fabs(x),
            MathOp::Floor => self.b.ins().floor(x),
            MathOp::Ceil => self.b.ins().ceil(x),
            MathOp::Trunc => self.b.ins().trunc(x),
            // A NaN from `fmin` / `fmax` may combine the operands' bits.
            MathOp::Min => {
                let r = self.b.ins().fmin(x, y);
                self.canonical_nan(r)
            }
            MathOp::Max => {
                let r = self.b.ins().fmax(x, y);
                self.canonical_nan(r)
            }
            _ => {
                let opc = self.iconst32(op as i64);
                let r = self
                    .call(self.sig_math, self.helpers.math, &[opc, x, y])
                    .expect("math returns a value");
                self.canonical_nan(r)
            }
        };
        self.set_acc_num(Num { v: r, int: false });
        self.opt_goto(pc, pc + 1);
        true
    }

    /// Continues if register `callee` holds the native function whose
    /// behaviour is `f` (at offset `off` of its native data), else jumps to
    /// `d`.
    fn guard_builtin(&mut self, o: &ObjLayout, callee: u32, f: usize, off: usize, d: Block) {
        let ca = self.reg_addr(callee);
        let ob = self.value_object(o, ca, d, None);
        let k = self.b.ins().uload8(types::I32, mem(), ob, o.l.kind as i32);
        let native = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::NATIVE));
        self.guard(native, d);
        let nd = self
            .b
            .ins()
            .load(PTR, mem(), ob, (o.l.kind + o.f.kind_box) as i32);
        let fp = self.b.ins().load(PTR, mem(), nd, off as i32);
        let same = self.b.ins().icmp_imm_s(IntCC::Equal, fp, f as i64);
        self.guard(same, d);
    }

    /// A `charCodeAt` / `fromCharCode` call through a direct helper: the
    /// callee must be the built-in (else deopt at `pc`), the argument a
    /// number; `charCodeAt` deopts unless `this` is a string and the
    /// argument an index of it.
    fn opt_str_call(&mut self, pc: usize, callee: u32, this: u32, arg: u32) -> bool {
        let (Some(o), Some((op, f, off))) = (self.obj, self.plan().strcall[pc]) else {
            return false;
        };
        let plan = self.plan();
        let t = plan.reg_ty(arg);
        if plan.unboxed(callee)
            || plan.unboxed(this)
            || !(op == StrOp::ArrayPush || t.is_num() || (plan.spec[pc] && t == Ty::Any))
        {
            return false;
        }
        let d = self.deopt_block(pc);
        self.guard_builtin(&o, callee, f, off, d);
        if op == StrOp::ArrayPush {
            // The value is stored boxed: from the frame.
            self.flush_reg(arg);
            let ctx = self.ctx();
            let ta = self.reg_addr(this);
            let va = self.reg_addr(arg);
            let n = self
                .call(self.sig_push, self.helpers.array_push, &[ctx, ta, va])
                .expect("array_push returns a value");
            let ok = self
                .b
                .ins()
                .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, n, 0);
            self.guard(ok, d);
            self.set_acc_num(Num { v: n, int: true });
            self.opt_goto(pc, pc + 1);
            return true;
        }
        let x = self.reg_num(arg, pc);
        let x = self.num_f64(x);
        match op {
            StrOp::CharCodeAt => {
                let sa = self.reg_addr(this);
                let ctx = self.ctx();
                let u = self
                    .call(self.sig_str_unit, self.helpers.char_code_at, &[ctx, sa, x])
                    .expect("char_code_at returns a value");
                let ok = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, u, 0);
                self.guard(ok, d);
                self.set_acc_num(Num { v: u, int: true });
            }
            StrOp::ArrayPush => unreachable!("handled above"),
            StrOp::FromCharCode => {
                // The accumulator is overwritten.
                self.o_mut().acc = Acc::Mem;
                let a = self.acc_addr();
                let ctx = self.ctx();
                self.call(
                    self.sig_str_store,
                    self.helpers.from_char_code,
                    &[ctx, a, x],
                );
            }
        }
        self.opt_goto(pc, pc + 1);
        true
    }

    /// `length` of a primitive string (as an int32), or a deopt at `pc`.
    fn opt_str_length(&mut self, pc: usize, obj: u32) -> bool {
        if self.plan().unboxed(obj) {
            return false;
        }
        let d = self.deopt_block(pc);
        let ra = self.reg_addr(obj);
        let ctx = self.ctx();
        let n = self
            .call(self.sig_str_len, self.helpers.str_length, &[ctx, ra])
            .expect("str_length returns a value");
        let ok = self
            .b
            .ins()
            .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, n, 0);
        self.guard(ok, d);
        self.set_acc_num(Num { v: n, int: true });
        self.opt_goto(pc, pc + 1);
        true
    }

    /// `GetNamed` of an own data property holding a Number (through the
    /// site's shape), or a deopt at `pc`.
    fn opt_get_named_num(&mut self, pc: usize, obj: u32, ic: u32) -> bool {
        let (Some(o), Some(site_addr)) = (self.obj, self.code.ic_addr(ic)) else {
            return false;
        };
        if self.plan().unboxed(obj) {
            return false;
        }
        let d = self.deopt_block(pc);
        let Some(va) = self.named_slot(&o, pc, obj, ic, site_addr, d) else {
            return false;
        };
        let f = self.checked_number(va, d);
        self.set_acc_num(Num { v: f, int: false });
        self.opt_goto(pc, pc + 1);
        true
    }

    /// The address of the value of the own data property site `ic`
    /// (monomorphic when compiled) caches in the object in register `obj`,
    /// or a jump to `d`: the site's shape and slot are immediates, and the
    /// object's handle and shape are checked only once per run.
    fn named_slot(
        &mut self,
        o: &ObjLayout,
        pc: usize,
        obj: u32,
        ic: u32,
        site_addr: i64,
        d: Block,
    ) -> Option<V> {
        let _ = (pc, site_addr);
        let cases = self.code.own_data_cases(ic);
        if cases.len() > 1 {
            return Some(self.named_slot_poly(o, obj, &cases, d));
        }
        let head = self.code.ic_head(ic);
        let shape = head as u32;
        let slot = head >> 48;
        let var = self.o().known_ob;
        let ob = match self.o().known_in {
            Some((r, s)) if r == obj && s == shape => self.b.use_var(var),
            _ => {
                let ob = self.checked_shape(o, obj, shape, d);
                self.b.def_var(var, ob);
                ob
            }
        };
        self.o_mut().known = Some((obj, shape));
        let slot = self.b.ins().iconst(types::I64, slot as i64);
        Some(self.data_slot_addr(o, ob, slot, d))
    }

    /// [`Tx::named_slot`] for a site that saw 2-4 shapes when the code was
    /// compiled: the receiver's shape is compared with each, and selects
    /// the slot; any other shape jumps to `d`.
    fn named_slot_poly(&mut self, o: &ObjLayout, obj: u32, cases: &[(u32, u64)], d: Block) -> V {
        let l = &o.l;
        let ra = self.reg_addr(obj);
        let ob = self.value_object(o, ra, d, None);
        let ntag = self.b.ins().uload8(types::I32, mem(), ob, l.named as i32);
        let shaped = self.b.ins().icmp_imm_s(
            IntCC::Equal,
            ntag,
            i64::from(oxide_js_vm::jit::NAMED_SHAPED),
        );
        let ktag = self.b.ins().uload8(types::I32, mem(), ob, l.kind as i32);
        let ord = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, ktag, i64::from(kind_tags::ORDINARY));
        let func = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, ktag, i64::from(kind_tags::FUNCTION));
        let plain = self.b.ins().bor(ord, func);
        let ok = self.b.ins().band(shaped, plain);
        self.guard(ok, d);
        let shape = self
            .b
            .ins()
            .load(types::I32, mem(), ob, (l.named + l.named_shape) as i32);
        // A select chain: the slot of the matching shape, `u64::MAX` (out
        // of bounds: `data_slot_addr` jumps to `d`) for none.
        let mut slot = self.b.ins().iconst(types::I64, -1);
        for &(s, k) in cases.iter().rev() {
            let hit = self
                .b
                .ins()
                .icmp_imm_s(IntCC::Equal, shape, i64::from(s as i32));
            let kv = self.b.ins().iconst(types::I64, k as i64);
            slot = self.b.ins().select(hit, kv, slot);
        }
        self.o_mut().known = None;
        self.data_slot_addr(o, ob, slot, d)
    }

    /// `GetNamed` of an own data property into the accumulator (see
    /// [`Tx::named_slot`]); a miss deopts.
    fn opt_get_named_obj(&mut self, pc: usize, obj: u32, ic: u32) -> bool {
        let (Some(o), Some(site_addr)) = (self.obj, self.code.ic_addr(ic)) else {
            return false;
        };
        if self.plan().unboxed(obj) {
            return false;
        }
        let d = self.deopt_block(pc);
        let Some(va) = self.named_slot(&o, pc, obj, ic, site_addr, d) else {
            return false;
        };
        // The accumulator is overwritten.
        self.o_mut().acc = Acc::Mem;
        let acc = self.acc_addr();
        // Named slots are raw storage.
        self.copy(acc, va);
        self.opt_goto(pc, pc + 1);
        true
    }

    /// `SetNamed` of an unboxed Number into an own data property (through
    /// the site's shape); other cases and misses take the baseline path.
    fn opt_set_named(&mut self, pc: usize, obj: u32, ic: u32) -> bool {
        let (Some(o), Some(site_addr)) = (self.obj, self.code.ic_addr(ic)) else {
            return false;
        };
        if self.plan().unboxed(obj)
            || !matches!(self.o().acc, Acc::I32 | Acc::F64)
            || self.code.ic_kind(ic) != oxide_js_vm::ic::kind::OWN_DATA
        {
            return false;
        }
        let miss = self.cold_block();
        let site = self.b.ins().iconst(PTR, site_addr);
        let ra = self.reg_addr(obj);
        let va = self.own_data_slot(&o, ra, site, miss, None);
        let x = self.acc_num(pc);
        self.store_num(va, x);
        self.opt_goto(pc, pc + 1);
        self.b.switch_to_block(miss);
        self.slow_generic_keeping(&o, pc, true);
        true
    }

    /// `length` of an Array (as an int32), or a deopt at `pc`.
    fn opt_array_length(&mut self, pc: usize, obj: u32) -> bool {
        let Some(o) = self.obj else {
            return false;
        };
        if self.plan().unboxed(obj) {
            return false;
        }
        let d = self.deopt_block(pc);
        let ra = self.reg_addr(obj);
        let ob = self.value_object(&o, ra, d, None);
        let k = self.b.ins().uload8(types::I32, mem(), ob, o.l.kind as i32);
        let arr = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::ARRAY));
        self.guard(arr, d);
        let len = self
            .b
            .ins()
            .load(types::I32, mem(), ob, (o.l.kind + o.l.array_length) as i32);
        let small = self
            .b
            .ins()
            .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, len, 0);
        self.guard(small, d);
        self.set_acc_num(Num { v: len, int: true });
        self.opt_goto(pc, pc + 1);
        true
    }

    /// The array index number `n` (an `i64`), or a jump to `miss`.
    fn index_i64(&mut self, n: Num, miss: Block) -> V {
        if n.int {
            let i = self.b.ins().sextend(types::I64, n.v);
            let ok = self
                .b
                .ins()
                .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, i, 0);
            self.guard(ok, miss);
            return i;
        }
        let i = self.b.ins().fcvt_to_sint_sat(types::I64, n.v);
        let back = self.b.ins().fcvt_from_sint(types::F64, i);
        let exact = self.b.ins().fcmp(FloatCC::Equal, back, n.v);
        let nonneg = self
            .b
            .ins()
            .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, i, 0);
        let ok = self.b.ins().band(exact, nonneg);
        self.guard(ok, miss);
        i
    }

    /// The baseline's code for instruction `pc` as the slow path of an
    /// inline fast path (in the current block): the accumulator keeps its
    /// representation (`keep`: it is also boxed for the baseline, which
    /// leaves it in place) or ends up in memory.
    fn slow_generic(&mut self, pc: usize, keep: bool) {
        let acc = self.o().acc;
        self.generic(pc);
        if keep {
            self.o_mut().acc = acc;
        }
    }

    /// [`Tx::slow_generic`] that keeps `known` (see [`Tx::recheck_known`]):
    /// the generic code continues in a block that checks the shape again
    /// before the next instruction.
    fn slow_generic_keeping(&mut self, o: &ObjLayout, pc: usize, keep: bool) {
        let n = self.plan().entry.len();
        if self.o().known_in.is_none() || self.plan().no_keep[pc] || pc + 1 >= n {
            self.slow_generic(pc, keep);
            return;
        }
        let next = self.blocks[pc + 1];
        let after = self.b.create_block();
        self.blocks[pc + 1] = after;
        self.slow_generic(pc, keep);
        self.blocks[pc + 1] = next;
        self.b.switch_to_block(after);
        self.recheck_known(o, pc);
        self.b.ins().jump(next, &[]);
    }

    /// `GetKeyed` with a numeric key: a present dense element of an Array
    /// or ordinary object, or (where the interpreter saw typed arrays) an
    /// element of a typed array as an unboxed number; anything else
    /// deoptimizes.
    fn opt_get_keyed(&mut self, pc: usize, obj: u32) -> bool {
        let Some(o) = self.obj else {
            return false;
        };
        let plan = self.plan();
        if plan.failed[pc] || !plan.acc_in[pc].is_num() || plan.unboxed(obj) {
            return false;
        }
        let typed = plan.typed[pc];
        if typed && o.ic.is_none() {
            return false;
        }
        let key = self.acc_num(pc);
        let d = self.deopt_block(pc);
        // Typed arrays produce an unboxed number (a miss deoptimizes);
        // dense elements a value in memory, like the baseline's path that
        // handles their misses.
        let miss = if typed { d } else { self.cold_block() };
        let i = self.index_i64(key, miss);
        let ra = self.reg_addr(obj);
        let ob = self.value_object(&o, ra, miss, None);
        let k = self.b.ins().uload8(types::I32, mem(), ob, o.l.kind as i32);
        if let (true, Some(icl)) = (typed, o.ic) {
            let ta = self
                .b
                .ins()
                .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::TYPED_ARRAY));
            self.guard(ta, d);
            let (tk, addr) = self.typed_element(&o, &icl, ob, i, d);
            let int = self.plan().typed_int[pc];
            let done = self.b.create_block();
            let r = self
                .b
                .append_block_param(done, if int { types::I32 } else { types::F64 });
            let blocks: Vec<Block> = KINDS.iter().map(|_| self.b.create_block()).collect();
            self.kind_switch(tk, &blocks, d);
            for (n, kind) in KINDS.iter().enumerate() {
                self.b.switch_to_block(blocks[n]);
                let Some((ty, signed)) = *kind else {
                    self.b.ins().jump(d, &[]);
                    continue;
                };
                if int {
                    // Int32 kinds only (Uint32 and floats deoptimize).
                    let x = match (ty.bits(), signed, ty.is_float()) {
                        (_, _, true) | (32, false, _) => {
                            self.b.ins().jump(d, &[]);
                            continue;
                        }
                        (8, true, _) => self.b.ins().sload8(types::I32, raw(), addr, 0),
                        (8, false, _) => self.b.ins().uload8(types::I32, raw(), addr, 0),
                        (16, true, _) => self.b.ins().sload16(types::I32, raw(), addr, 0),
                        (16, false, _) => self.b.ins().uload16(types::I32, raw(), addr, 0),
                        _ => self.b.ins().load(types::I32, raw(), addr, 0),
                    };
                    self.b.ins().jump(done, &[BlockArg::Value(x)]);
                    continue;
                }
                let f = if ty == types::F64 {
                    // A NaN's payload could look like a tagged word.
                    let x = self.b.ins().load(types::F64, raw(), addr, 0);
                    self.canonical_nan(x)
                } else if ty == types::F32 {
                    let x = self.b.ins().load(types::F32, raw(), addr, 0);
                    let x = self.b.ins().fpromote(types::F64, x);
                    self.canonical_nan(x)
                } else {
                    let x = match (ty.bits(), signed) {
                        (8, true) => self.b.ins().sload8(types::I32, raw(), addr, 0),
                        (8, false) => self.b.ins().uload8(types::I32, raw(), addr, 0),
                        (16, true) => self.b.ins().sload16(types::I32, raw(), addr, 0),
                        (16, false) => self.b.ins().uload16(types::I32, raw(), addr, 0),
                        _ => self.b.ins().load(types::I32, raw(), addr, 0),
                    };
                    if signed {
                        self.b.ins().fcvt_from_sint(types::F64, x)
                    } else {
                        self.b.ins().fcvt_from_uint(types::F64, x)
                    }
                };
                self.b.ins().jump(done, &[BlockArg::Value(f)]);
            }
            self.b.switch_to_block(done);
            self.set_acc_num(Num { v: r, int });
        } else {
            let ord = self
                .b
                .ins()
                .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::ORDINARY));
            let arr = self
                .b
                .ins()
                .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::ARRAY));
            let plain = self.b.ins().bor(ord, arr);
            self.guard(plain, miss);
            let e = self.dense_element(&o, ob, i, miss);
            let acc = self.acc_addr();
            self.copy(acc, e);
            let rep = self.o().acc;
            self.o_mut().acc = Acc::Mem;
            self.opt_goto(pc, pc + 1);
            self.b.switch_to_block(miss);
            self.o_mut().acc = rep;
            self.slow_generic_keeping(&o, pc, false);
            return true;
        }
        self.opt_goto(pc, pc + 1);
        true
    }

    /// `SetKeyed` with a numeric key register: an existing element below an
    /// extensible Array's length, or (where the interpreter saw typed
    /// arrays) a Number stored into a typed array; anything else
    /// deoptimizes.
    fn opt_set_keyed(&mut self, pc: usize, obj: u32, key: u32) -> bool {
        let Some(o) = self.obj else {
            return false;
        };
        let plan = self.plan();
        if plan.failed[pc] || !plan.reg_ty(key).is_num() || plan.unboxed(obj) {
            return false;
        }
        let acc_ty = plan.acc_in[pc];
        let typed = plan.typed[pc] && acc_ty.is_num();
        let icl = match (typed, o.ic) {
            (true, Some(icl)) => Some(icl),
            (true, None) => return false,
            _ => None,
        };
        let kn = self.reg_num(key, pc);
        let d = self.deopt_block(pc);
        let miss = if icl.is_some() { d } else { self.cold_block() };
        let i = self.index_i64(kn, miss);
        let unboxed_acc = matches!(self.o().acc, Acc::I32 | Acc::F64);
        let ra = self.reg_addr(obj);
        if let Some(icl) = icl {
            let ob = self.value_object(&o, ra, d, None);
            let k = self.b.ins().uload8(types::I32, mem(), ob, o.l.kind as i32);
            let ta = self
                .b
                .ins()
                .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::TYPED_ARRAY));
            self.guard(ta, d);
            let x = self.acc_num(pc);
            let f = self.num_f64(x);
            let (tk, addr) = self.typed_element(&o, &icl, ob, i, d);
            let blocks: Vec<Block> = KINDS.iter().map(|_| self.b.create_block()).collect();
            self.kind_switch(tk, &blocks, d);
            let cont = self.b.create_block();
            for (n, kind) in KINDS.iter().enumerate() {
                self.b.switch_to_block(blocks[n]);
                let Some((ty, _)) = *kind else {
                    self.b.ins().jump(d, &[]);
                    continue;
                };
                if ty == types::F64 {
                    self.b.ins().store(raw(), f, addr, 0);
                } else if ty == types::F32 {
                    let y = self.b.ins().fdemote(types::F32, f);
                    self.b.ins().store(raw(), y, addr, 0);
                } else if n == UINT8_CLAMPED {
                    let zero = self.b.ins().f64const(0.0);
                    let pos = self.b.ins().fcmp(FloatCC::GreaterThan, f, zero);
                    let max = self.b.ins().f64const(255.0);
                    let c = self.b.ins().fmin(f, max);
                    let c = self.b.ins().nearest(c);
                    let c = self.b.ins().select(pos, c, zero);
                    let y = self.b.ins().fcvt_to_uint_sat(types::I32, c);
                    let y = self.b.ins().ireduce(types::I8, y);
                    self.b.ins().store(raw(), y, addr, 0);
                } else {
                    // ToInt32 modulo 2^n.
                    let y = self.num_int32(x);
                    let y = if ty == types::I32 {
                        y
                    } else {
                        self.b.ins().ireduce(ty, y)
                    };
                    self.b.ins().store(raw(), y, addr, 0);
                }
                self.b.ins().jump(cont, &[]);
            }
            self.b.switch_to_block(cont);
        } else {
            // The stored value: unboxed (a Number, no write barrier) or
            // the accumulator in memory (the barrier check deoptimizes).
            if !unboxed_acc {
                self.materialize_acc();
            }
            let stored = if unboxed_acc {
                None
            } else {
                Some(self.acc_addr())
            };
            let ob = self.value_object(&o, ra, miss, stored);
            let k = self.b.ins().uload8(types::I32, mem(), ob, o.l.kind as i32);
            let arr = self
                .b
                .ins()
                .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::ARRAY));
            self.guard(arr, miss);
            let ext = self
                .b
                .ins()
                .uload8(types::I32, mem(), ob, o.l.extensible as i32);
            let ext = self.b.ins().icmp_imm_s(IntCC::NotEqual, ext, 0);
            let len =
                self.b
                    .ins()
                    .load(types::I32, mem(), ob, (o.l.kind + o.l.array_length) as i32);
            let len = self.b.ins().uextend(types::I64, len);
            let below = self.b.ins().icmp(IntCC::UnsignedLessThan, i, len);
            let ok = self.b.ins().band(ext, below);
            self.guard(ok, miss);
            let e = self.dense_element(&o, ob, i, miss);
            if unboxed_acc {
                let x = self.acc_num(pc);
                self.store_num(e, x);
            } else {
                let acc = self.acc_addr();
                self.copy_raw_out(e, acc);
            }
            self.opt_goto(pc, pc + 1);
            self.b.switch_to_block(miss);
            self.slow_generic(pc, true);
            return true;
        }
        self.opt_goto(pc, pc + 1);
        true
    }

    fn opt_binary(&mut self, pc: usize, op: BinOp, lhs: u32, rhs: Rhs) -> bool {
        let plan = self.plan();
        let tl = plan.reg_ty(lhs);
        let tr = match rhs {
            Rhs::Acc => plan.acc_in[pc],
            Rhs::Reg(r) => plan.reg_ty(r),
            Rhs::Imm(_) => Ty::I32,
        };
        let OpKind::Native(res) = binary_kind(op, tl, tr, plan.spec[pc], plan.failed[pc]) else {
            return false;
        };
        // Operands first (their guards deoptimize with the state before
        // the instruction).
        let x = self.reg_num(lhs, pc);
        let y = match rhs {
            Rhs::Acc => self.acc_num(pc),
            Rhs::Reg(r) => self.reg_num(r, pc),
            Rhs::Imm(i) => Num {
                v: self.iconst32(i64::from(i)),
                int: true,
            },
        };
        if super::is_comparison(op)
            || matches!(op, BinOp::Lt | BinOp::Gt | BinOp::LtEq | BinOp::GtEq)
        {
            let c = if x.int && y.int {
                let cc = match op {
                    BinOp::Lt => IntCC::SignedLessThan,
                    BinOp::Gt => IntCC::SignedGreaterThan,
                    BinOp::LtEq => IntCC::SignedLessThanOrEqual,
                    BinOp::GtEq => IntCC::SignedGreaterThanOrEqual,
                    BinOp::Eq | BinOp::StrictEq => IntCC::Equal,
                    _ => IntCC::NotEqual,
                };
                self.b.ins().icmp(cc, x.v, y.v)
            } else {
                let cc = match op {
                    BinOp::Lt => FloatCC::LessThan,
                    BinOp::Gt => FloatCC::GreaterThan,
                    BinOp::LtEq => FloatCC::LessThanOrEqual,
                    BinOp::GtEq => FloatCC::GreaterThanOrEqual,
                    BinOp::Eq | BinOp::StrictEq => FloatCC::Equal,
                    _ => FloatCC::NotEqual,
                };
                let xf = self.num_f64(x);
                let yf = self.num_f64(y);
                self.b.ins().fcmp(cc, xf, yf)
            };
            self.set_acc_bool(c);
            // Fuse the conditional jump that usually follows.
            let next_leader = self.runs.get(pc + 1).is_some_and(|&r| r > 0);
            match self.code.insns.get(pc + 1) {
                Some(&Insn::JumpIfFalse(t)) if !next_leader => {
                    self.o_mut().pc = pc + 1;
                    self.opt_branch(pc + 1, c, pc + 2, t as usize);
                    self.o_mut().pc = pc;
                }
                Some(&Insn::JumpIfTrue(t)) if !next_leader => {
                    self.o_mut().pc = pc + 1;
                    self.opt_branch(pc + 1, c, t as usize, pc + 2);
                    self.o_mut().pc = pc;
                }
                _ => self.opt_goto(pc, pc + 1),
            }
            return true;
        }
        let r = match (op, res) {
            (BinOp::Add | BinOp::Sub | BinOp::Mul, Ty::I32) => {
                let a = self.b.ins().sextend(types::I64, x.v);
                let b = self.b.ins().sextend(types::I64, y.v);
                let w = match op {
                    BinOp::Add => self.b.ins().iadd(a, b),
                    BinOp::Sub => self.b.ins().isub(a, b),
                    _ => self.b.ins().imul(a, b),
                };
                let n = self.b.ins().ireduce(types::I32, w);
                let back = self.b.ins().sextend(types::I64, n);
                let mut ok = self.b.ins().icmp(IntCC::Equal, back, w);
                if op == BinOp::Mul {
                    // 0 with a negative operand is -0.
                    let zero = self.b.ins().icmp_imm_s(IntCC::Equal, n, 0);
                    let or = self.b.ins().bor(x.v, y.v);
                    let neg = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, or, 0);
                    let bad = self.b.ins().band(zero, neg);
                    let good = self.b.ins().bxor_imm_s(bad, 1);
                    ok = self.b.ins().band(ok, good);
                }
                self.guard_deopt(ok, pc);
                Num { v: n, int: true }
            }
            (BinOp::Rem, Ty::I32) => {
                let pos = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThan, y.v, 0);
                self.guard_deopt(pos, pc);
                let n = self.b.ins().srem(x.v, y.v);
                // A negative dividend with a zero result gives -0.
                let zero = self.b.ins().icmp_imm_s(IntCC::Equal, n, 0);
                let neg = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, x.v, 0);
                let bad = self.b.ins().band(zero, neg);
                let good = self.b.ins().bxor_imm_s(bad, 1);
                self.guard_deopt(good, pc);
                Num { v: n, int: true }
            }
            (BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem, _) => {
                let a = self.num_f64(x);
                let b = self.num_f64(y);
                let v = match op {
                    BinOp::Add => self.b.ins().fadd(a, b),
                    BinOp::Sub => self.b.ins().fsub(a, b),
                    BinOp::Mul => self.b.ins().fmul(a, b),
                    BinOp::Div => self.b.ins().fdiv(a, b),
                    _ => self
                        .call(self.sig_fmod, self.helpers.fmod, &[a, b])
                        .expect("fmod returns a value"),
                };
                Num { v, int: false }
            }
            _ => {
                let a = self.num_int32(x);
                let b = self.num_int32(y);
                let v = match op {
                    BinOp::BitAnd => self.b.ins().band(a, b),
                    BinOp::BitOr => self.b.ins().bor(a, b),
                    BinOp::BitXor => self.b.ins().bxor(a, b),
                    BinOp::Shl => self.b.ins().ishl(a, b),
                    BinOp::Shr => self.b.ins().sshr(a, b),
                    BinOp::UShr => {
                        let u = self.b.ins().ushr(a, b);
                        let f = self.b.ins().fcvt_from_uint(types::F64, u);
                        self.set_acc_num(Num { v: f, int: false });
                        self.opt_goto(pc, pc + 1);
                        return true;
                    }
                    _ => unreachable!("not a native operator: {op:?}"),
                };
                Num { v, int: true }
            }
        };
        debug_assert_eq!(r.int, res == Ty::I32, "{op:?} -> {res:?}");
        self.set_acc_num(r);
        self.opt_goto(pc, pc + 1);
        true
    }

    fn opt_unary(&mut self, pc: usize, op: UnOp) -> bool {
        let plan = self.plan();
        let a = plan.acc_in[pc];
        if op == UnOp::Not {
            let acc = self.o().acc;
            if acc != Acc::Mem || a == Ty::Bool || a.is_num() {
                let Some(c) = self.acc_truth(pc) else {
                    return false;
                };
                let r = self.b.ins().bxor_imm_s(c, 1);
                self.set_acc_bool(r);
                self.opt_goto(pc, pc + 1);
                return true;
            }
            return false;
        }
        let OpKind::Native(res) = unary_kind(op, a, plan.spec[pc], plan.failed[pc]) else {
            return false;
        };
        let x = self.acc_num(pc);
        let r = match op {
            UnOp::Inc | UnOp::Dec if res == Ty::I32 => {
                let lim = if op == UnOp::Inc { i32::MAX } else { i32::MIN };
                let ok = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::NotEqual, x.v, i64::from(lim));
                self.guard_deopt(ok, pc);
                let d = if op == UnOp::Inc { 1 } else { -1 };
                Num {
                    v: self.b.ins().iadd_imm_s(x.v, d),
                    int: true,
                }
            }
            UnOp::Inc | UnOp::Dec => {
                let f = self.num_f64(x);
                let one = self
                    .b
                    .ins()
                    .f64const(if op == UnOp::Inc { 1.0 } else { -1.0 });
                Num {
                    v: self.b.ins().fadd(f, one),
                    int: false,
                }
            }
            UnOp::Neg if res == Ty::I32 => {
                // -0 and -MIN are not int32s.
                let nz = self.b.ins().icmp_imm_s(IntCC::NotEqual, x.v, 0);
                let nm = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::NotEqual, x.v, i64::from(i32::MIN));
                let ok = self.b.ins().band(nz, nm);
                self.guard_deopt(ok, pc);
                Num {
                    v: self.b.ins().ineg(x.v),
                    int: true,
                }
            }
            UnOp::Neg => {
                let f = self.num_f64(x);
                Num {
                    v: self.b.ins().fneg(f),
                    int: false,
                }
            }
            UnOp::Plus | UnOp::ToNumeric => {
                if res == Ty::I32 {
                    x
                } else {
                    Num {
                        v: self.num_f64(x),
                        int: false,
                    }
                }
            }
            UnOp::ToPropertyKey => x,
            UnOp::BitNot => {
                let i = self.num_int32(x);
                Num {
                    v: self.b.ins().bnot(i),
                    int: true,
                }
            }
            _ => return false,
        };
        self.set_acc_num(r);
        self.opt_goto(pc, pc + 1);
        true
    }
}
