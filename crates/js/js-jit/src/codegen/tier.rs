//! The optimizing tier's hooks in the baseline translation: the hotness
//! counter at the function entry and at loop back-edges, and the transfer
//! into the optimized code (at pc 0, or OSR at a loop header). Also the
//! guards JSIR's lowering (`crate::ir::lower`) shares with the baseline's
//! emitters.

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{Block, BlockArg, InstBuilder, MemFlagsData, Value as V, types};
use oxide_js_vm::object::kind_tags;

use super::{PTR, Tx, mem};
use crate::rt;
use crate::rt::ObjLayout;

impl Tx<'_, '_> {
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
        if self.slot == 0 {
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


    /// `(f is an int32 other than -0, its value)`.
    pub(crate) fn f64_to_i32_exact(&mut self, f: V) -> (V, V) {
        let i = self.b.ins().fcvt_to_sint_sat(types::I32, f);
        let back = self.b.ins().fcvt_from_sint(types::F64, i);
        let same = self.b.ins().fcmp(FloatCC::Equal, back, f);
        // -0: equal to 0 but with the sign bit set.
        let bits = self.b.ins().bitcast(types::I64, MemFlagsData::new(), f);
        let neg_zero = self.b.ins().icmp_imm_s(IntCC::Equal, bits, i64::MIN);
        let not_nz = self.b.ins().bxor_imm_s(neg_zero, 1);
        let ok = self.b.ins().band(same, not_nz);
        (ok, i)
    }

    /// The payload address of the object in register `r` after checking
    /// its handle, that it has `shape` and is an ordinary object or a
    /// function, or a jump to `d`.
    pub(crate) fn checked_shape(&mut self, o: &ObjLayout, r: u32, shape: u32, d: Block) -> V {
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

    /// Continues if register `callee` holds the native function whose
    /// behaviour is `f` (at offset `off` of its native data), else jumps to
    /// `d`.
    pub(crate) fn guard_builtin(
        &mut self,
        o: &ObjLayout,
        callee: u32,
        f: usize,
        off: usize,
        d: Block,
    ) {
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

    /// The address of the own data property that a site with 2-4 shapes
    /// (`cases`: shape and slot) caches in the object in register `obj`:
    /// the receiver's shape is compared with each and selects the slot;
    /// any other shape jumps to `d`.
    pub(crate) fn named_slot_poly(
        &mut self,
        o: &ObjLayout,
        obj: u32,
        cases: &[(u32, u64)],
        d: Block,
    ) -> V {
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
        self.data_slot_addr(o, ob, slot, d)
    }
}
