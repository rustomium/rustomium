//! Object access: named properties through the instructions' inline-cache
//! sites and dense-array elements.
//!
//! Three tiers, each falling through to the next:
//!
//! 1. inline machine code for the most common case, a monomorphic own
//!    data property (`GetNamed` / `SetNamed`): the receiver's handle is
//!    checked against the GC heap's cell array, its shape against the
//!    site's, and the slot is read or written in place (see
//!    [`oxide_js_vm::jit::JitLayout`] and [`crate::rt::ObjLayout`]);
//! 2. a "fast helper" in `rt` doing the same in-place reads for the other
//!    cacheable cases (prototype data properties, Array `length`, dense
//!    elements) without entering the VM;
//! 3. the VM helper, which runs the instruction with the interpreter's
//!    semantics and refills the site.
//!
//! Every fast path re-reads what it depends on (the cell array's address,
//! the site's words, the object's shape, storage and lengths), so it stays
//! correct across allocation, collection and shape changes. Inline code
//! is kept small: compile time grows with the IR size.

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{Block, InstBuilder, Value as V, types};
use oxide_js_vm::ic::kind;
use oxide_js_vm::jit::{CELL_OBJECT, NAMED_SHAPED, SLOT_DATA};
use oxide_js_vm::object::kind_tags;
use oxide_js_vm::value::layout as L;

use super::{PTR, Tx, mem};
use crate::rt::ObjLayout;

/// Offset as an `i32` immediate.
fn off(x: usize) -> i32 {
    i32::try_from(x).expect("layout offsets are small")
}

impl Tx<'_, '_> {
    /// Continues in a new block if `cond`, else jumps to `slow`.
    pub(super) fn guard(&mut self, cond: V, slow: Block) {
        let go = self.b.create_block();
        self.b.ins().brif(cond, go, &[], slow, &[]);
        self.b.switch_to_block(go);
    }

    /// The address of the object referenced by the value at `a`, or a
    /// jump to `slow` if it is not an object (or its handle is not live).
    /// With `stored` (the address of a value about to be stored into the
    /// object), also jumps to `slow` if that store needs the GC's write
    /// barrier (see [`oxide_js_vm::jit::JitLayout`]): the object is old and
    /// not remembered, and the value is a young object. The slower tiers
    /// apply the barrier.
    pub(super) fn value_object(
        &mut self,
        o: &ObjLayout,
        a: V,
        slow: Block,
        stored: Option<V>,
    ) -> V {
        let l = &o.l;
        let is_obj = self.tag_is(a, L::TAG_OBJECT);
        self.guard(is_obj, slow);
        let index = self.b.ins().load(types::I32, mem(), a, L::OBJECT_OFFSET);
        let generation = self
            .b
            .ins()
            .load(types::I32, mem(), a, L::OBJECT_OFFSET + 4);
        let vm = self.ctx_load(PTR, crate::rt::OFF_VM);
        let base = self.b.ins().load(PTR, mem(), vm, off(l.heap_base));
        let i = self.b.ins().uextend(types::I64, index);
        let byte = self.b.ins().imul_imm_s(i, l.stride as i64);
        let slot = self.b.ins().iadd(base, byte);
        let tag = self.b.ins().load(types::I32, mem(), slot, off(l.slot_tag));
        let g = self
            .b
            .ins()
            .load(types::I32, mem(), slot, off(l.slot_generation));
        let cell = self.b.ins().uload8(types::I32, mem(), slot, off(l.cell));
        let a = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, tag, i64::from(l.slot_occupied));
        let b = self.b.ins().icmp(IntCC::Equal, g, generation);
        let c = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, cell, i64::from(CELL_OBJECT));
        let ab = self.b.ins().band(a, b);
        let mut ok = self.b.ins().band(ab, c);
        if let Some(sv) = stored {
            // Handle indices are below the cell count, and so below the
            // length of the flag array (index 0 stands in for non-objects).
            let flags = self.b.ins().load(PTR, mem(), vm, off(l.heap_flags));
            let fa = self.b.ins().iadd(flags, i);
            let f = self.b.ins().uload8(types::I32, mem(), fa, 0);
            let f = self.b.ins().band_imm_s(f, i64::from(l.barrier_mask));
            let needs = self
                .b
                .ins()
                .icmp_imm_s(IntCC::Equal, f, i64::from(l.barrier_value));
            let is_obj = self.tag_is(sv, L::TAG_OBJECT);
            let si = self.b.ins().load(types::I32, mem(), sv, L::OBJECT_OFFSET);
            let si = self.b.ins().uextend(types::I64, si);
            let zero = self.b.ins().iconst(types::I64, 0);
            let si = self.b.ins().select(is_obj, si, zero);
            let sa = self.b.ins().iadd(flags, si);
            let sf = self.b.ins().uload8(types::I32, mem(), sa, 0);
            let sf = self.b.ins().band_imm_s(sf, i64::from(l.old_flag));
            let young = self.b.ins().icmp_imm_s(IntCC::Equal, sf, 0);
            let young_obj = self.b.ins().band(is_obj, young);
            let dirty = self.b.ins().band(needs, young_obj);
            let clean = self.b.ins().icmp_imm_s(IntCC::Equal, dirty, 0);
            ok = self.b.ins().band(ok, clean);
        }
        self.guard(ok, slow);
        self.b.ins().iadd_imm_s(slot, (l.cell + l.object) as i64)
    }

    /// Inline monomorphic own-data-property access through the site at
    /// `site`: the address of the property's value in the receiver (the
    /// value at register address `ra`), or a jump to `slow`.
    fn own_data_slot(
        &mut self,
        o: &ObjLayout,
        ra: V,
        site: V,
        slow: Block,
        stored: Option<V>,
    ) -> V {
        let l = &o.l;
        let ob = self.value_object(o, ra, slow, stored);
        let head = self.b.ins().load(types::I64, mem(), site, 0);
        // Shaped storage with the site's shape (the shape word is only
        // meaningful in shaped mode, but reading it is harmless).
        let ntag = self.b.ins().uload8(types::I32, mem(), ob, off(l.named));
        let shape = self
            .b
            .ins()
            .load(types::I32, mem(), ob, off(l.named + l.named_shape));
        let want = self.b.ins().ireduce(types::I32, head);
        let shaped = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, ntag, i64::from(NAMED_SHAPED));
        let same = self.b.ins().icmp(IntCC::Equal, shape, want);
        // An ordinary object or a function (`ic::receiver_ok`).
        let ktag = self.b.ins().uload8(types::I32, mem(), ob, off(l.kind));
        let ord = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, ktag, i64::from(kind_tags::ORDINARY));
        let func = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, ktag, i64::from(kind_tags::FUNCTION));
        let plain = self.b.ins().bor(ord, func);
        // An own data property.
        let k = self.b.ins().ushr_imm_s(head, 32);
        let k = self.b.ins().band_imm_s(k, 0xff);
        let own = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, k, i64::from(kind::OWN_DATA));
        // In bounds of the slot vector.
        let slot = self.b.ins().ushr_imm_s(head, 48);
        let vec = self
            .b
            .ins()
            .iadd_imm_s(ob, (l.named + l.named_slots) as i64);
        let len = self.b.ins().load(types::I64, mem(), vec, o.vec_len);
        let inb = self.b.ins().icmp(IntCC::UnsignedLessThan, slot, len);
        let c1 = self.b.ins().band(shaped, same);
        let c2 = self.b.ins().band(plain, own);
        let c3 = self.b.ins().band(c1, c2);
        let ok = self.b.ins().band(c3, inb);
        self.guard(ok, slow);
        let ptr = self.b.ins().load(PTR, mem(), vec, o.vec_ptr);
        let byte = self.b.ins().imul_imm_s(slot, l.slot_size as i64);
        let sp = self.b.ins().iadd(ptr, byte);
        let st = self.b.ins().uload8(types::I32, mem(), sp, 0);
        let data = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, st, i64::from(SLOT_DATA));
        self.guard(data, slow);
        self.b.ins().iadd_imm_s(sp, l.slot_value as i64)
    }

    /// Calls fast helper `addr` (`(ctx, obj ptr, ptr, layout) -> 1 / 0`)
    /// and continues with the next instruction if it did the work, else
    /// with `miss`.
    pub(super) fn fast_helper(&mut self, pc: usize, addr: i64, obj: V, arg: V, miss: Block) {
        let ctx = self.ctx();
        let layout = self.b.ins().iconst(PTR, self.obj_addr);
        let callee = self.b.ins().iconst(PTR, addr);
        let inst = self
            .b
            .ins()
            .call_indirect(self.sig_fast, callee, &[ctx, obj, arg, layout]);
        let done = self.b.inst_results(inst)[0];
        let next = self.blocks[pc + 1];
        self.b.ins().brif(done, next, &[], miss, &[]);
    }

    /// `GetNamed`: inline own data property, then the fast helper, then
    /// the VM. Returns false if compiled code cannot read objects (or the
    /// site only ever reaches the VM).
    pub(super) fn get_named_inline(&mut self, pc: usize, obj: u32, name: u32, ic: u32) -> bool {
        self.named_tiers(pc, obj, name, ic, false)
    }

    /// `SetNamed`: inline own data property, then the fast helper, then
    /// the VM.
    pub(super) fn set_named_inline(&mut self, pc: usize, obj: u32, name: u32, ic: u32) -> bool {
        self.named_tiers(pc, obj, name, ic, true)
    }

    /// The tiers of a named property access, chosen by what the site
    /// cached while the code was interpreted (the interpreter has run it
    /// hundreds of times by then): the inline path only for own data
    /// properties (or a site not reached yet), the fast helper unless the
    /// site resolves to an accessor or a missing property (the VM handles
    /// those either way, so the other tiers would only cost time and code
    /// size). The site may change later; every tier stays correct, only
    /// slower than it could be.
    fn named_tiers(&mut self, pc: usize, obj: u32, name: u32, ic: u32, store: bool) -> bool {
        let (Some(o), Some(site_addr)) = (self.obj, self.code.ic_addr(ic)) else {
            return false;
        };
        let k = self.code.ic_kind(ic);
        if matches!(k, kind::OWN_ACCESSOR | kind::PROTO_ACCESSOR | kind::MISSING) {
            return false;
        }
        if matches!(k, kind::OWN_DATA | kind::EMPTY) {
            let site = self.b.ins().iconst(PTR, site_addr);
            let fast = self.cold_block();
            let ra = self.reg_addr(obj);
            let stored = store.then(|| self.acc_addr());
            let va = self.own_data_slot(&o, ra, site, fast, stored);
            let acc = self.acc_addr();
            if store {
                self.copy(va, acc);
            } else {
                self.copy(acc, va);
            }
            self.next(pc);
            self.b.switch_to_block(fast);
        }
        let vm_path = self.cold_block();
        let ra = self.reg_addr(obj);
        let site = self.b.ins().iconst(PTR, site_addr);
        let (fast, slow) = if store {
            (self.helpers.set_named_fast, self.helpers.set_named)
        } else {
            (self.helpers.get_named_fast, self.helpers.get_named)
        };
        self.fast_helper(pc, fast, ra, site, vm_path);
        self.b.switch_to_block(vm_path);
        self.prop(pc, slow, obj, name, ic);
        true
    }

    /// `LdaGlobal` / `StaGlobal`: a site hit through fast helper `addr`;
    /// the code emitted after this (the VM helper) runs on a miss.
    pub(super) fn global_fast(&mut self, pc: usize, addr: i64, ic: u32) {
        let Some(site) = self.code.ic_addr(ic) else {
            return;
        };
        let vm_path = self.cold_block();
        let site = self.b.ins().iconst(PTR, site);
        let none = self.b.ins().iconst(PTR, 0);
        self.fast_helper(pc, addr, site, none, vm_path);
        self.b.switch_to_block(vm_path);
    }

    /// `GetKeyed`: the fast helper (dense elements), then the VM.
    pub(super) fn get_keyed_inline(&mut self, pc: usize, obj: u32) -> bool {
        if self.obj.is_none() {
            return false;
        }
        let vm_path = self.cold_block();
        let ra = self.reg_addr(obj);
        let acc = self.acc_addr();
        self.fast_helper(pc, self.helpers.get_keyed_fast, ra, acc, vm_path);
        self.b.switch_to_block(vm_path);
        self.operand_call(pc, self.helpers.get_keyed, obj, 0, 0);
        true
    }

    /// `SetKeyed`: the fast helper (dense Array elements), then the VM.
    pub(super) fn set_keyed_inline(&mut self, pc: usize, obj: u32, key: u32) -> bool {
        if self.obj.is_none() {
            return false;
        }
        let vm_path = self.cold_block();
        let ra = self.reg_addr(obj);
        let ka = self.reg_addr(key);
        self.fast_helper(pc, self.helpers.set_keyed_fast, ra, ka, vm_path);
        self.b.switch_to_block(vm_path);
        self.operand_call(pc, self.helpers.set_keyed, obj, key, 0);
        true
    }
}
