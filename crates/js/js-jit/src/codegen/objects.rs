//! Object access: named properties through the instructions' inline-cache
//! sites and dense-array elements.
//!
//! Three tiers, each falling through to the next:
//!
//! 1. inline machine code for the most common cases, a monomorphic own
//!    data property (`GetNamed` / `SetNamed`) and a prototype data
//!    property (`GetNamed`, a method load say): the receiver's handle is
//!    checked against the GC heap's cell array, its shape against the
//!    site's (and, for a prototype property, each level of the chain
//!    against the site's object and shape), and the slot is read or
//!    written in place (see [`oxide_js_vm::jit::JitLayout`] and
//!    [`crate::rt::ObjLayout`]); element and global accesses have their
//!    own inline paths (the `elements` and `globals` modules);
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
use cranelift_codegen::ir::{Block, BlockArg, InstBuilder, Value as V, types};
use oxide_js_vm::ic::kind;
use oxide_js_vm::jit::{CELL_OBJECT, NAMED_SHAPED};
use oxide_js_vm::value::raw_layout as L;

use super::compact::PLAIN_KINDS;
use super::{PTR, Tx, mem};
use crate::rt::ObjLayout;

/// Offset as an `i32` immediate.
fn off(x: usize) -> i32 {
    i32::try_from(x).expect("layout offsets are small")
}

impl Tx<'_, '_> {
    /// Continues in a new block if `cond`, else jumps to `slow`.
    pub(crate) fn guard(&mut self, cond: V, slow: Block) {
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
    pub(crate) fn value_object(
        &mut self,
        o: &ObjLayout,
        a: V,
        slow: Block,
        stored: Option<V>,
    ) -> V {
        let is_obj = self.has_tag(a, L::TAG_OBJECT);
        self.guard(is_obj, slow);
        let index = self.object_index(a);
        let generation = self.object_generation(a);
        self.cell_at(o, index, generation, CELL_OBJECT, o.l.object, slow, stored)
    }

    /// The address of the payload (at `payload` within the cell) of the
    /// live heap cell with handle `(index, generation)` (`i32`s) and cell
    /// tag `cell_tag`, or a jump to `slow`. With `stored`, also jumps to
    /// `slow` if storing that value into the cell needs the write barrier
    /// (see [`Tx::value_object`]).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn cell_at(
        &mut self,
        o: &ObjLayout,
        index: V,
        generation: V,
        cell_tag: u8,
        payload: usize,
        slow: Block,
        stored: Option<V>,
    ) -> V {
        let l = &o.l;
        let vm = self.vm_addr();
        let base = self.b.ins().load(PTR, mem(), vm, off(l.heap_base));
        let i = self.b.ins().uextend(types::I64, index);
        // A handle past the table (only a stale one: the table may shrink
        // at a collection) reads slot 0 instead and fails the guard.
        let len = self.b.ins().load(types::I64, mem(), vm, off(l.heap_len));
        let inb = self.b.ins().icmp(IntCC::UnsignedLessThan, i, len);
        let zero = self.b.ins().iconst(types::I64, 0);
        let i = self.b.ins().select(inb, i, zero);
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
            .icmp_imm_s(IntCC::Equal, cell, i64::from(cell_tag));
        let ab = self.b.ins().band(a, b);
        let abc = self.b.ins().band(ab, c);
        let mut ok = self.b.ins().band(abc, inb);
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
            let sw = self.word(sv);
            let is_obj = self.w_has_tag(sw, L::TAG_OBJECT);
            let (is_cell, compact) = self.split_compact(sw, is_obj);
            let si = self.b.ins().band_imm_s(sw, 0xFFFF_FFFF);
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
            // Strings, symbols and BigInts in raw storage: the next minor
            // collection must trace the cell to find their table entries.
            let prim = self.w_is_prim(sw);
            let dirty_value = self.b.ins().bor(young_obj, prim);
            let dirty = self.b.ins().band(needs, dirty_value);
            let clean = self.b.ins().icmp_imm_s(IntCC::Equal, dirty, 0);
            ok = self.b.ins().band(ok, clean);
        }
        self.guard(ok, slow);
        self.b.ins().iadd_imm_s(slot, (l.cell + payload) as i64)
    }

    /// Inline monomorphic own-data-property access through the site at
    /// `site`: the address of the property's value in the receiver (the
    /// value at register address `ra`), or a jump to `slow`. A compact
    /// receiver (stage 4b) is read in place like a slot-table one.
    pub(crate) fn own_data_slot(
        &mut self,
        o: &ObjLayout,
        ra: V,
        site: V,
        slow: Block,
        stored: Option<V>,
    ) -> V {
        self.own_slot(o, ra, site, kind::OWN_DATA, slow, stored)
    }

    /// [`Tx::own_data_slot`] for a site of kind `want_kind` (`OWN_DATA`, or
    /// `OWN_ACCESSOR`: the address of the getter's word).
    pub(crate) fn own_slot(
        &mut self,
        o: &ObjLayout,
        ra: V,
        site: V,
        want_kind: u8,
        slow: Block,
        stored: Option<V>,
    ) -> V {
        let is_obj = self.has_tag(ra, L::TAG_OBJECT);
        self.guard(is_obj, slow);
        let w = self.word(ra);
        let index = self.object_index(ra);
        let generation = self.object_generation(ra);
        let r = self.handle_oref(o, w, Some((index, generation)), slow, None, stored, false);
        let head = self.b.ins().load(types::I64, mem(), site, 0);
        // Shaped storage with the site's shape, of an ordinary object or a
        // function (`ic::receiver_ok`).
        let shape = self.oref_shape(o, r, PLAIN_KINDS);
        let want = self.b.ins().ireduce(types::I32, head);
        let same = self.b.ins().icmp(IntCC::Equal, shape, want);
        // An own data property: the site's slot is then a data property's
        // word in objects of the site's shape.
        let k = self.b.ins().ushr_imm_s(head, 32);
        let k = self.b.ins().band_imm_s(k, 0xff);
        let own = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, k, i64::from(want_kind));
        let slot = self.b.ins().ushr_imm_s(head, 48);
        let ok = self.b.ins().band(same, own);
        self.guard(ok, slow);
        self.oref_slot(o, r, slot, slow)
    }

    /// [`Tx::own_data_slot`] for loads, with the site's polymorphic
    /// own-data entries (`ic::PIC_ENTRIES` head words in `w1..=3`, valid
    /// while the head is an own-data entry, see `ic::install`): the
    /// receiver's shape is compared with the head's and then with each
    /// entry's, and the slot of the one that matches is read. A compact
    /// receiver is read in place as for the head.
    pub(crate) fn own_data_slot_poly(&mut self, o: &ObjLayout, ra: V, site: V, slow: Block) -> V {
        let is_obj = self.has_tag(ra, L::TAG_OBJECT);
        self.guard(is_obj, slow);
        let w = self.word(ra);
        let index = self.object_index(ra);
        let generation = self.object_generation(ra);
        let r = self.handle_oref(o, w, Some((index, generation)), slow, None, None, false);
        // An entry matches when its shape (bits 0..32) is the receiver's
        // and its kind (32..40) is `OWN_DATA`: one compare of bits 0..40.
        let shape = self.oref_shape(o, r, PLAIN_KINDS);
        let shape = self.b.ins().uextend(types::I64, shape);
        let want = self
            .b
            .ins()
            .bor_imm_s(shape, i64::from(kind::OWN_DATA) << 32);
        let head = self.b.ins().load(types::I64, mem(), site, 0);
        let hk = self.b.ins().band_imm_s(head, 0xFF_FFFF_FFFF);
        let hk = self.b.ins().ushr_imm_s(hk, 32);
        let head_own = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, hk, i64::from(kind::OWN_DATA));
        let found = self.b.create_block();
        self.b.append_block_param(found, types::I64);
        for i in 0..=oxide_js_vm::ic::PIC_ENTRIES {
            let e = if i == 0 {
                head
            } else {
                self.b.ins().load(types::I64, mem(), site, (8 * i) as i32)
            };
            let m = self.b.ins().band_imm_s(e, 0xFF_FFFF_FFFF);
            let hit = self.b.ins().icmp(IntCC::Equal, m, want);
            // The other words are a prototype chain unless the head is an
            // own-data entry.
            let hit = if i == 0 {
                hit
            } else {
                self.b.ins().band(hit, head_own)
            };
            let slot = self.b.ins().ushr_imm_s(e, 48);
            let next = if i == oxide_js_vm::ic::PIC_ENTRIES {
                slow
            } else {
                self.b.create_block()
            };
            self.b
                .ins()
                .brif(hit, found, &[BlockArg::Value(slot)], next, &[]);
            if i < oxide_js_vm::ic::PIC_ENTRIES {
                self.b.switch_to_block(next);
            }
        }
        self.b.switch_to_block(found);
        let slot = self.b.block_params(found)[0];
        self.oref_slot(o, r, slot, slow)
    }

    /// `GetNamed` at a `PROTO_ACCESSOR` site with a chain of `depth`
    /// levels (as compiled; checked at run time) and a plain receiver (the
    /// value at register address `ra`): the guards of
    /// [`Tx::proto_slot_of`] in machine code, then the getter word read
    /// from the holder is called through `rt::h_call_getter` (no lookup and
    /// no site read in the VM). Jumps to `slow` if a guard fails.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn proto_getter_call(
        &mut self,
        pc: usize,
        o: &ObjLayout,
        obj: u32,
        name: u32,
        ra: V,
        site: V,
        depth: usize,
        slow: Block,
    ) {
        let va = self.proto_slot_of(o, ra, site, depth, kind::PROTO_ACCESSOR, 0, slow);
        let g = self.load_word(va);
        let (a, nm, p) = match &self.drv {
            super::Driver::Stub(c) => (c.a, c.b, c.pc),
            _ => (
                self.iconst32(i64::from(obj)),
                self.iconst32(i64::from(name)),
                self.iconst32(pc as i64),
            ),
        };
        // The stub pushes the getter's frame in machine code.
        let stub = self.helpers.stubs.call_getter;
        let (sig, addr) = if stub != 0 {
            (self.sig_stub_prop, stub)
        } else {
            (self.sig_prop, self.helpers.call_getter)
        };
        let ctx = self.ctx();
        let r = self
            .call(sig, addr, &[ctx, a, nm, g, p])
            .expect("property helpers return a value");
        self.resume(pc, r);
    }

    /// The address of slot word `slot` (an `i64`) of the shaped object
    /// `ob`: one of the words in the cell, or an element of the overflow
    /// buffer (a jump to `slow` if the buffer has no such element). The
    /// caller's shape guard says that the object has the word and what it
    /// is (a data property's value for every site kind compiled code reads
    /// in place), so a word in the cell needs no check: the cell holds
    /// `inline_slots` words whatever the object's shape (the unused ones
    /// are `undefined` and nothing reads them as properties).
    pub(crate) fn data_slot_addr(&mut self, o: &ObjLayout, ob: V, slot: V, slow: Block) -> V {
        let l = &o.l;
        let inline = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThan, slot, l.inline_slots as i64);
        let in_cell = self.b.create_block();
        let out = self.cold_block();
        let done = self.b.create_block();
        self.b.append_block_param(done, PTR);
        self.b.ins().brif(inline, in_cell, &[], out, &[]);
        // In the cell.
        self.b.switch_to_block(in_cell);
        let byte = self.b.ins().ishl_imm_s(slot, 3);
        let a = self.b.ins().iadd(ob, byte);
        let a = self
            .b
            .ins()
            .iadd_imm_s(a, (l.named + l.named_inline) as i64);
        self.b.ins().jump(done, &[BlockArg::Value(a)]);
        // In the overflow buffer: in bounds of the `Vec` (which exists).
        self.b.switch_to_block(out);
        let vec = self
            .b
            .ins()
            .load(PTR, mem(), ob, off(l.named + l.named_overflow));
        let some = self.b.ins().icmp_imm_s(IntCC::NotEqual, vec, 0);
        self.guard(some, slow);
        let i = self.b.ins().iadd_imm_s(slot, -(l.inline_slots as i64));
        let len = self.b.ins().load(types::I64, mem(), vec, o.vec_len);
        let inb = self.b.ins().icmp(IntCC::UnsignedLessThan, i, len);
        self.guard(inb, slow);
        let ptr = self.b.ins().load(PTR, mem(), vec, o.vec_ptr);
        let byte = self.b.ins().ishl_imm_s(i, 3);
        let a = self.b.ins().iadd(ptr, byte);
        self.b.ins().jump(done, &[BlockArg::Value(a)]);
        self.b.switch_to_block(done);
        self.b.block_params(done)[0]
    }

    /// [`Tx::data_slot_addr`] for a slot number known when the code is
    /// compiled (the optimizing tier's shape immediates): no test of where
    /// the word is.
    pub(crate) fn data_slot_addr_const(
        &mut self,
        o: &ObjLayout,
        ob: V,
        slot: u64,
        slow: Block,
    ) -> V {
        let l = &o.l;
        if slot < l.inline_slots as u64 {
            return self
                .b
                .ins()
                .iadd_imm_s(ob, (l.named + l.named_inline) as i64 + 8 * slot as i64);
        }
        let i = slot - l.inline_slots as u64;
        let vec = self
            .b
            .ins()
            .load(PTR, mem(), ob, off(l.named + l.named_overflow));
        let some = self.b.ins().icmp_imm_s(IntCC::NotEqual, vec, 0);
        self.guard(some, slow);
        let len = self.b.ins().load(types::I64, mem(), vec, o.vec_len);
        let inb = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedGreaterThan, len, i as i64);
        self.guard(inb, slow);
        let ptr = self.b.ins().load(PTR, mem(), vec, o.vec_ptr);
        self.b.ins().iadd_imm_s(ptr, 8 * i as i64)
    }

    /// Whether object `ob` is in shaped mode with shape `want` (an `i32`).
    pub(super) fn has_shape(&mut self, o: &ObjLayout, ob: V, want: V) -> V {
        let l = &o.l;
        let ntag = self.b.ins().uload8(types::I32, mem(), ob, off(l.named));
        let shape = self
            .b
            .ins()
            .load(types::I32, mem(), ob, off(l.named + l.named_shape));
        let shaped = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, ntag, i64::from(NAMED_SHAPED));
        let same = self.b.ins().icmp(IntCC::Equal, shape, want);
        self.b.ins().band(shaped, same)
    }

    /// Inline `PROTO_DATA` load through the site at `site` whose chain has
    /// `depth` levels (as when the code was compiled; the head's kind and
    /// depth are checked at run time): the address of the property's value
    /// in the holder, or a jump to `slow`. The receiver (at `ra`) must be
    /// an ordinary object or a function with the site's shape, and each
    /// prototype level's object (the site's) the site's shape. A shape
    /// implies the prototype (`docs/design-jsir.md` §15), so the
    /// receiver's shape proves that level 1 is the site's object, whose
    /// shape proves level 2, and so on: no prototype is loaded or compared
    /// (see `oxide_js_vm::ic`). Receiver and levels may be compact objects.
    pub(crate) fn proto_data_slot(
        &mut self,
        o: &ObjLayout,
        ra: V,
        site: V,
        depth: usize,
        slow: Block,
    ) -> V {
        self.proto_slot_of(o, ra, site, depth, kind::PROTO_DATA, 0, slow)
    }

    /// [`Tx::proto_data_slot`] for a site of kind `k` (a prototype data
    /// property, a prototype accessor, a setter): the address of slot
    /// `slot + delta` of the holder (`delta` 1: an accessor's setter word).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn proto_slot_of(
        &mut self,
        o: &ObjLayout,
        ra: V,
        site: V,
        depth: usize,
        k: u8,
        delta: i64,
        slow: Block,
    ) -> V {
        let is_obj = self.has_tag(ra, L::TAG_OBJECT);
        self.guard(is_obj, slow);
        let w = self.word(ra);
        let index = self.object_index(ra);
        let generation = self.object_generation(ra);
        let r = self.handle_oref(o, w, Some((index, generation)), slow, None, None, false);
        let head = self.b.ins().load(types::I64, mem(), site, 0);
        let want = self.b.ins().ireduce(types::I32, head);
        let shape = self.oref_shape(o, r, PLAIN_KINDS);
        let c1 = self.b.ins().icmp(IntCC::Equal, shape, want);
        // Kind (bits 32..40) and depth (40..44).
        let kd = self.b.ins().ushr_imm_s(head, 32);
        let kd = self.b.ins().band_imm_s(kd, 0xfff);
        let c2 = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, kd, i64::from(k) | ((depth as i64) << 8));
        let ok = self.b.ins().band(c1, c2);
        self.guard(ok, slow);
        let cur = self.chain_holder(o, r, site, depth, slow);
        let slot = self.b.ins().ushr_imm_s(head, 48);
        let slot = if delta != 0 {
            self.b.ins().iadd_imm_s(slot, delta)
        } else {
            slot
        };
        self.oref_slot(o, cur, slot, slow)
    }

    /// The last of the `depth` prototypes the site words at `site` guard
    /// for a receiver `r` whose shape is the site's (`r` itself for 0):
    /// each is live and has the shape recorded, or a jump to `slow`.
    pub(crate) fn chain_holder(
        &mut self,
        o: &ObjLayout,
        r: super::compact::ORef,
        site: V,
        depth: usize,
        slow: Block,
    ) -> super::compact::ORef {
        let mut cur = r;
        for i in 0..depth {
            // The site's object for this level (`ObjRef::to_bits`: index,
            // then generation); `cell_at` checks the generation, a compact
            // level its epoch.
            let bits = self
                .b
                .ins()
                .load(types::I64, mem(), site, (8 * (1 + i)) as i32);
            let index = self
                .b
                .ins()
                .load(types::I32, mem(), site, (8 * (1 + i)) as i32);
            let generation = self
                .b
                .ins()
                .load(types::I32, mem(), site, (8 * (1 + i) + 4) as i32);
            let po = self.handle_oref(o, bits, Some((index, generation)), slow, None, None, true);
            let shapes = self
                .b
                .ins()
                .load(types::I64, mem(), site, (8 * (5 + i / 2)) as i32);
            let shapes = if i % 2 == 0 {
                shapes
            } else {
                self.b.ins().ushr_imm_s(shapes, 32)
            };
            let want = self.b.ins().ireduce(types::I32, shapes);
            let ps = self.oref_shape(o, po, u32::MAX);
            let ok = self.b.ins().icmp(IntCC::Equal, ps, want);
            self.guard(ok, slow);
            cur = po;
        }
        cur
    }

    /// Calls fast helper `addr` (`(ctx, obj ptr, ptr, layout) -> 1 / 0`)
    /// and continues with the next instruction if it did the work, else
    /// with `miss`.
    pub(super) fn fast_helper(&mut self, pc: usize, addr: i64, obj: V, arg: V, miss: Block) {
        let layout = self.b.ins().iconst(PTR, self.obj_addr);
        self.fast_helper_with(pc, addr, [obj, arg, layout], miss);
    }

    /// [`Self::fast_helper`] with the three arguments after the context
    /// given.
    pub(super) fn fast_helper_with(&mut self, pc: usize, addr: i64, args: [V; 3], miss: Block) {
        let ctx = self.ctx();
        let callee = self.b.ins().iconst(PTR, addr);
        let inst =
            self.b
                .ins()
                .call_indirect(self.sig_fast, callee, &[ctx, args[0], args[1], args[2]]);
        self.forget_frame();
        let done = self.b.inst_results(inst)[0];
        let next = self.next_block(pc);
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
    /// site resolves to an accessor or (for stores) a missing property
    /// (the VM handles those either way, so the other tiers would only
    /// cost time and code size); loads of a missing property are answered
    /// by the fast helper. The site may change later; every tier stays correct, only
    /// slower than it could be.
    fn named_tiers(&mut self, pc: usize, obj: u32, name: u32, ic: u32, store: bool) -> bool {
        let (Some(o), Some(site_addr)) = (self.obj, self.code.ic_addr(ic)) else {
            return false;
        };
        let k = self.code.ic_kind(ic);
        if !store
            && matches!(k & !kind::X, kind::PROTO_ACCESSOR | kind::OWN_ACCESSOR)
            && getter_direct()
        {
            let depth = oxide_js_vm::ic::head_depth(self.code.ic_head(ic));
            if k == kind::PROTO_ACCESSOR && (1..=4).contains(&depth) && getter_inline() {
                // A prototype getter of a plain receiver (a class's `get
                // x()`): the guards in machine code, the getter called
                // without a lookup.
                let site = self.b.ins().iconst(PTR, site_addr);
                let slow = self.cold_block();
                let ra = self.reg_addr(obj);
                self.proto_getter_call(pc, &o, obj, name, ra, site, depth, slow);
                self.b.switch_to_block(slow);
            }
            // A getter (a DOM attribute's, say): the VM calls a native one
            // straight from the site's head (design-js-perf-plan.md J5).
            self.prop(pc, self.helpers.get_named_accessor, obj, name, ic);
            return true;
        }
        if matches!(k, kind::OWN_ACCESSOR | kind::PROTO_ACCESSOR | kind::SETTER)
            || (store && k == kind::MISSING)
            || k & kind::X != 0
        {
            // Accessors, missing properties and the extended kinds
            // (dictionary-mode or deep chains) are answered by the VM.
            return false;
        }
        let head = self.code.ic_head(ic);
        let depth = oxide_js_vm::ic::head_depth(head);
        if !store && k == kind::PROTO_DATA && (1..=4).contains(&depth) {
            // A prototype data property (a method, say): receiver and
            // chain guards inline.
            let site = self.b.ins().iconst(PTR, site_addr);
            let fast = self.cold_block();
            let ra = self.reg_addr(obj);
            let va = self.proto_data_slot(&o, ra, site, depth, fast);
            let acc = self.acc_addr();
            // Named slots are raw storage.
            self.copy(acc, va);
            self.next(pc);
            self.b.switch_to_block(fast);
        } else if matches!(k, kind::OWN_DATA | kind::EMPTY) {
            let site = self.b.ins().iconst(PTR, site_addr);
            let fast = self.cold_block();
            let ra = self.reg_addr(obj);
            let va = if store {
                let stored = Some(self.acc_addr());
                self.own_data_slot(&o, ra, site, fast, stored)
            } else if pic_inline() {
                self.own_data_slot_poly(&o, ra, site, fast)
            } else {
                self.own_data_slot(&o, ra, site, fast, None)
            };
            let acc = self.acc_addr();
            if store {
                self.copy_raw_out(va, acc);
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
        if !store && mega_fast() {
            // The megamorphic cache before the VM (V1).
            let vm_path = self.cold_block();
            let ra = self.reg_addr(obj);
            let site = self.b.ins().iconst(PTR, site_addr);
            let nm = self.pool_addr(name as usize);
            self.fast_helper_with(pc, self.helpers.get_named_mega, [ra, site, nm], vm_path);
            self.b.switch_to_block(vm_path);
        }
        self.prop(pc, slow, obj, name, ic);
        true
    }

    /// `DefineNamed`: the fast helper (a hit of the site's cached
    /// transition); the code emitted after this (the VM) runs on a miss.
    /// Only for sites that cached a transition or have not run yet.
    pub(super) fn define_named_fast(&mut self, pc: usize, obj: u32, ic: u32) {
        let (Some(_), Some(site_addr)) = (self.obj, self.code.ic_addr(ic)) else {
            return;
        };
        if !matches!(self.code.ic_kind(ic), kind::DEFINE | kind::EMPTY) {
            return;
        }
        let vm_path = self.cold_block();
        let ra = self.reg_addr(obj);
        let site = self.b.ins().iconst(PTR, site_addr);
        self.fast_helper(pc, self.helpers.define_named_fast, ra, site, vm_path);
        self.b.switch_to_block(vm_path);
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

    /// `SetKeyed`: the fast helpers (dense Array elements where the
    /// interpreter saw elements; string keys through the megamorphic
    /// cache), then the VM.
    pub(super) fn set_keyed_inline(&mut self, pc: usize, obj: u32, key: u32) -> bool {
        if self.obj.is_none() {
            return false;
        }
        let elements = self
            .code
            .may_see(pc, oxide_js_bytecode::code::JitInfo::SEEN_ELEMENT);
        if !elements && !keyed_store_fast() {
            return false;
        }
        if elements {
            let vm_path = self.cold_block();
            let ra = self.reg_addr(obj);
            let ka = self.reg_addr(key);
            self.fast_helper(pc, self.helpers.set_keyed_fast, ra, ka, vm_path);
            self.b.switch_to_block(vm_path);
        }
        if keyed_store_fast() {
            let vm_path = self.cold_block();
            let ra = self.reg_addr(obj);
            let ka = self.reg_addr(key);
            self.fast_helper(pc, self.helpers.set_keyed_str, ra, ka, vm_path);
            self.b.switch_to_block(vm_path);
        }
        self.operand_call(pc, self.helpers.set_keyed, obj, key, 0);
        true
    }
}

/// Whether `SetKeyed` tries string keys in a fast helper before the VM
/// (default; `OXJS_KEYED_STORE_FAST=0`: not, for A/B runs).
fn keyed_store_fast() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_KEYED_STORE_FAST").is_none_or(|v| v != "0"))
}

/// Whether loads at accessor sites go to `h_get_named_accessor` (default;
/// `OXJS_GETTER_DIRECT=0`: to `h_get_named`, for A/B runs).
pub(crate) fn getter_direct() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_GETTER_DIRECT").is_none_or(|v| v != "0"))
}

/// Whether own-data loads check the site's polymorphic entries in machine
/// code (default; `OXJS_PIC_INLINE=0`: the head only, for A/B runs).
pub(crate) fn pic_inline() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_PIC_INLINE").is_none_or(|v| v != "0"))
}

/// Whether prototype getters of plain receivers are guarded in machine code
/// and called through `rt::h_call_getter` (default; `OXJS_GETTER_INLINE=0`:
/// the accessor helper looks the site up, for A/B runs).
pub(crate) fn getter_inline() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_GETTER_INLINE").is_none_or(|v| v != "0"))
}

/// Whether the stubs push a getter's frame in machine code (default;
/// `OXJS_GETTER_PUSH=0`: `rt::h_call_getter` does, for A/B runs; also with
/// `OXJS_IC_VERIFY=1`, whose check is the helper's).
pub(crate) fn getter_push() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("OXJS_GETTER_PUSH").is_none_or(|v| v != "0")
            && std::env::var_os("OXJS_IC_VERIFY").is_none_or(|v| v == "0")
    })
}

/// Whether loads try the megamorphic cache in a fast helper before the VM
/// (default; `OXJS_MEGA_FAST=0`: not, for A/B runs).
pub(crate) fn mega_fast() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_MEGA_FAST").is_none_or(|v| v != "0"))
}
