//! The optimizing tier's hooks in the baseline translation: the hotness
//! counter at the function entry and at loop back-edges, and the transfer
//! into the optimized code (at pc 0, or OSR at a loop header). Also the
//! guards JSIR's lowering (`crate::ir::lower`) shares with the baseline's
//! emitters.

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{Block, BlockArg, InstBuilder, MemFlagsData, Value as V, types};
use oxide_js_vm::object::kind_tags;
use oxide_js_vm::value::raw_layout as L;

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
        self.guard_builtin_at(o, ca, f, off, d);
    }

    /// [`Tx::guard_builtin`] with the callee at address `ca`.
    pub(crate) fn guard_builtin_at(
        &mut self,
        o: &ObjLayout,
        ca: V,
        f: usize,
        off: usize,
        d: Block,
    ) {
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

    /// The address of the object referenced by word `w`, known to be a
    /// live object (a dominating check of the same value, which a frame
    /// slot keeps alive: handles stay valid and cells do not move). Only
    /// the cell table's address is read again (it moves when the table
    /// grows).
    pub(crate) fn word_known_object(&mut self, o: &ObjLayout, w: V) -> V {
        let l = &o.l;
        let vm = self.vm_addr();
        let base = self.b.ins().load(PTR, mem(), vm, l.heap_base as i32);
        let i = self.b.ins().band_imm_s(w, 0xFFFF_FFFF);
        let byte = self.b.ins().imul_imm_s(i, l.stride as i64);
        let slot = self.b.ins().iadd(base, byte);
        self.b.ins().iadd_imm_s(slot, (l.cell + l.object) as i64)
    }

    /// The slot index and generation (`i32`s) of object word `w`.
    pub(crate) fn word_handle(&mut self, w: V) -> (V, V) {
        let index = self.b.ins().ireduce(types::I32, w);
        let g = self.b.ins().ushr_imm_s(w, 32);
        let g = self.b.ins().band_imm_s(g, 0xFFFF);
        let generation = self.b.ins().ireduce(types::I32, g);
        (index, generation)
    }

    /// Whether object `ob`'s kind tag is in mask `kinds` (bit `t` for tag
    /// `t`, JSIR's `CheckShape::kinds`), as a flag; `None` for
    /// `u32::MAX` (no kind check).
    pub(crate) fn kind_in(&mut self, o: &ObjLayout, ob: V, kinds: u32) -> Option<V> {
        if kinds == u32::MAX {
            return None;
        }
        let ktag = self.b.ins().uload8(types::I32, mem(), ob, o.l.kind as i32);
        if kinds.count_ones() == 1 {
            let t = i64::from(kinds.trailing_zeros());
            return Some(self.b.ins().icmp_imm_s(IntCC::Equal, ktag, t));
        }
        // Bit `ktag` of the mask; tags of 32 and above are never in it.
        let m = self.b.ins().iconst(types::I32, i64::from(kinds as i32));
        let bit = self.b.ins().ushr(m, ktag);
        let bit = self.b.ins().band_imm_s(bit, 1);
        let set = self.b.ins().icmp_imm_s(IntCC::NotEqual, bit, 0);
        let small = self.b.ins().icmp_imm_s(IntCC::UnsignedLessThan, ktag, 32);
        Some(self.b.ins().band(set, small))
    }

    /// Continues if object `ob` is in shaped mode with one of `shapes` and
    /// its kind tag is in `kinds` ([`Self::kind_in`]), else jumps to `slow`.
    pub(crate) fn guard_shapes(
        &mut self,
        o: &ObjLayout,
        ob: V,
        shapes: &[u32],
        kinds: u32,
        slow: Block,
    ) {
        let l = &o.l;
        let ntag = self.b.ins().uload8(types::I32, mem(), ob, l.named as i32);
        let shaped = self.b.ins().icmp_imm_s(
            IntCC::Equal,
            ntag,
            i64::from(oxide_js_vm::jit::NAMED_SHAPED),
        );
        let mut ok = match self.kind_in(o, ob, kinds) {
            Some(k) => self.b.ins().band(shaped, k),
            None => shaped,
        };
        let shape = self
            .b
            .ins()
            .load(types::I32, mem(), ob, (l.named + l.named_shape) as i32);
        let mut any = None;
        for &s in shapes {
            let hit = self
                .b
                .ins()
                .icmp_imm_s(IntCC::Equal, shape, i64::from(s as i32));
            any = Some(match any {
                None => hit,
                Some(a) => self.b.ins().bor(a, hit),
            });
        }
        if let Some(a) = any {
            ok = self.b.ins().band(ok, a);
        }
        self.guard(ok, slow);
    }

    /// The slot word of `cases` (shape, slot) selected by the shape of
    /// object `ob` (one of them, checked before), as an `i64`.
    pub(crate) fn select_slot(&mut self, o: &ObjLayout, ob: V, cases: &[(u32, u64)]) -> V {
        let l = &o.l;
        let shape = self
            .b
            .ins()
            .load(types::I32, mem(), ob, (l.named + l.named_shape) as i32);
        let mut slot = self.b.ins().iconst(types::I64, -1);
        for &(s, k) in cases.iter().rev() {
            let hit = self
                .b
                .ins()
                .icmp_imm_s(IntCC::Equal, shape, i64::from(s as i32));
            let kv = self.b.ins().iconst(types::I64, k as i64);
            slot = self.b.ins().select(hit, kv, slot);
        }
        slot
    }

    /// Stores tagged word `x` into slot word `slot` of the object `w` (a
    /// word; a dominating shape check made the slot a writable data
    /// property): the GC write barrier first (the target's flags tested
    /// inline, `h_field_barrier` when the object is old and not remembered
    /// and `x` is a young object or a string, symbol or BigInt; for a
    /// compact target, its header flags and any object or entry), then the
    /// store with the escape marking of primitive-table entries
    /// ([`Tx::copy_raw_out`]). A missing overflow word jumps to `fail`.
    pub(crate) fn store_field_tagged(
        &mut self,
        o: &ObjLayout,
        w: V,
        known: Option<bool>,
        x: V,
        slot: u64,
        fail: Block,
    ) {
        let wa = self.spill(w, 0);
        let xa = self.spill(x, 1);
        let va = self.split_live(
            o,
            w,
            known,
            PTR,
            |t, w| {
                // `w` is the slot-table object's word, also when the
                // object's own word names a forwarded compact cell.
                let wa = t.spill(w, 0);
                t.table_barrier(o, w, x, wa, xa);
                // Heap addresses after the call.
                let ob = t.word_known_object(o, w);
                t.data_slot_addr_const(o, ob, slot, fail)
            },
            |t, cell| {
                // The cell does not move: its address survives the call.
                let needs = t.compact_needs_barrier(cell);
                let tr = t.w_needs_trace(x);
                let dirty = t.b.ins().band(needs, tr);
                t.field_barrier_if(dirty, wa, xa);
                t.b.ins()
                    .iadd_imm_s(cell, super::compact::SLOTS + 8 * slot as i64)
            },
        );
        self.copy_raw_out(va, xa);
    }

    /// The GC write barrier for storing tagged word `x` (spilled at `xa`)
    /// into the cell-table object `w` (spilled at `wa`): its flags tested
    /// inline, `h_field_barrier` when it is old and not remembered and `x`
    /// is a young object or a string, symbol or BigInt.
    fn table_barrier(&mut self, o: &ObjLayout, w: V, x: V, wa: V, xa: V) {
        let l = &o.l;
        let vm = self.vm_addr();
        let flags = self.b.ins().load(PTR, mem(), vm, l.heap_flags as i32);
        let i = self.b.ins().band_imm_s(w, 0xFFFF_FFFF);
        let fa = self.b.ins().iadd(flags, i);
        let f = self.b.ins().uload8(types::I32, mem(), fa, 0);
        let f = self.b.ins().band_imm_s(f, i64::from(l.barrier_mask));
        let needs = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, f, i64::from(l.barrier_value));
        let is_obj = self.w_has_tag(x, L::TAG_OBJECT);
        let (is_cell, compact) = self.split_compact(x, is_obj);
        let si = self.b.ins().band_imm_s(x, 0xFFFF_FFFF);
        let zero = self.b.ins().iconst(types::I64, 0);
        let si = self.b.ins().select(is_cell, si, zero);
        let sa = self.b.ins().iadd(flags, si);
        let sf = self.b.ins().uload8(types::I32, mem(), sa, 0);
        // Young, or white while an incremental marking runs.
        let sf = self.b.ins().band_imm_s(sf, i64::from(l.young_mask));
        let young = self
            .b
            .ins()
            .icmp_imm_s(IntCC::NotEqual, sf, i64::from(l.old_flag));
        let young_obj = self.b.ins().band(is_cell, young);
        // A compact object (no flag byte here): the helper decides.
        let young_obj = self.b.ins().bor(young_obj, compact);
        let prim = self.w_is_prim(x);
        let dirty = self.b.ins().bor(young_obj, prim);
        let dirty = self.b.ins().band(needs, dirty);
        self.field_barrier_if(dirty, wa, xa);
    }

    /// Stores tagged word `x` into the dense element at `addr` of the
    /// cell-table object `w` (JSIR's `DenseStoreAt`): the write barrier
    /// ([`Tx::table_barrier`]; its helper moves no element storage), then
    /// the store with the escape marking of primitive-table entries.
    pub(crate) fn dense_store_tagged(&mut self, o: &ObjLayout, w: V, x: V, addr: V) {
        let wa = self.spill(w, 0);
        let xa = self.spill(x, 1);
        self.table_barrier(o, w, x, wa, xa);
        self.copy_raw_out(addr, xa);
    }

    /// Calls `h_field_barrier` for the object at `wa` and the value at
    /// `xa` (spilled words) if `dirty`.
    fn field_barrier_if(&mut self, dirty: V, wa: V, xa: V) {
        let slow = self.cold_block();
        let cont = self.b.create_block();
        self.b.ins().brif(dirty, slow, &[], cont, &[]);
        self.b.switch_to_block(slow);
        let ctx = self.ctx();
        let (sig, addr) = (self.sig_assign, self.helpers.field_barrier);
        self.call(sig, addr, &[ctx, wa, xa]);
        self.forget_frame();
        self.b.ins().jump(cont, &[]);
        self.b.switch_to_block(cont);
    }
}
