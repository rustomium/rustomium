//! Compact objects in compiled code (`docs/design-nursery.md` stage 4b).
//!
//! An object word whose handle index has `COMPACT_BIT` set names a cell
//! of the compact space, not a slot of the cell table: the cell's address
//! is `table[w >> CHUNK_SHIFT] + (w & (CHUNK_WORDS - 1)) * 8` (the chunk
//! table, see [`oxide_js_vm::jit::JitLayout`]); word 0 is the header (the
//! shape id in its low 32 bits, flags at bits 48..56), word 1 the
//! prototype, slot `i` at `cell + 16 + 8 * i`. Chunks never move, so a
//! compact cell's address stays valid across allocation and calls (only
//! the table's own address is re-read).
//!
//! The emitters here work on an [`ORef`]: the address of an object found
//! in place and its representation ([`Repr`]): a slot-table object (the
//! `JsObject` in its cell), a compact cell, or either, told apart at run
//! time by a flag (one branch per operation; the two paths join with the
//! result). Code compiled without compact objects in the VM
//! (`Source::compact` false) only ever builds [`Repr::Fat`] references, so
//! it is the code of the slot-table paths alone.

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{Block, BlockArg, InstBuilder, Type, Value as V, types};
use oxide_js_vm::jit::{CELL_OBJECT, NAMED_SHAPED};
use oxide_js_vm::object::kind_tags;
use oxide_js_vm::value::raw_layout as L;
use oxide_js_vm::{CHUNK_SHIFT, CHUNK_WORDS, COMPACT_BIT, COMPACT_FORWARDED, compact_header as H};

use super::{PTR, Tx, mem};
use crate::rt::ObjLayout;

/// Byte offset of slot 0 in a compact cell.
pub(crate) const SLOTS: i64 = 16;
/// Byte offset of the header's flag byte (little-endian header word).
const FLAGS_BYTE: i32 = (H::FLAGS_SHIFT / 8) as i32;

/// `CheckShape::kinds` of a receiver check: ordinary objects and
/// functions (`ic::receiver_ok` for the kinds compiled code reads).
pub(crate) const PLAIN_KINDS: u32 = (1 << kind_tags::ORDINARY) | (1 << kind_tags::FUNCTION);

/// How an object found in place is represented.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Repr {
    /// A slot-table object: the address is its `JsObject`.
    Fat,
    /// A compact cell: the address is its header word.
    Compact,
    /// Either; the value is a flag (`i8`), set for a compact cell.
    Either(V),
}

/// An object found in place (see the module docs).
#[derive(Clone, Copy, Debug)]
pub(crate) struct ORef {
    pub(crate) addr: V,
    pub(crate) repr: Repr,
}

/// Offset as an `i32` immediate.
fn off(x: usize) -> i32 {
    i32::try_from(x).expect("layout offsets are small")
}

impl Tx<'_, '_> {
    /// Whether this code reads and writes compact objects in place.
    pub(crate) fn compact_paths(&self) -> bool {
        self.code.compact
    }

    /// Whether object word (or handle bits) `w` names a compact cell.
    pub(crate) fn w_compact(&mut self, w: V) -> V {
        let bit = self.b.ins().band_imm_s(w, i64::from(COMPACT_BIT));
        self.b.ins().icmp_imm_s(IntCC::NotEqual, bit, 0)
    }

    /// The representation of object word (or handle bits) `w`, if known
    /// when the code is compiled (`known`: a constant's).
    pub(crate) fn repr_of(&mut self, w: V, known: Option<bool>) -> Repr {
        if !self.compact_paths() {
            return Repr::Fat;
        }
        match known {
            Some(true) => Repr::Compact,
            Some(false) => Repr::Fat,
            None => Repr::Either(self.w_compact(w)),
        }
    }

    /// The address of the compact cell named by `w` (object word or handle
    /// bits with `COMPACT_BIT`). With `slow`, a chunk index past the table
    /// (a stale handle after a heap reset) jumps there; without, `w` is
    /// known to be live.
    pub(crate) fn compact_cell(&mut self, o: &ObjLayout, w: V, slow: Option<Block>) -> V {
        let l = &o.l;
        let vm = self.vm_addr();
        let word = self.b.ins().band_imm_s(w, i64::from(!COMPACT_BIT));
        let chunk = self.b.ins().ushr_imm_s(word, i64::from(CHUNK_SHIFT));
        if let Some(slow) = slow {
            let len = self.b.ins().load(types::I64, mem(), vm, off(l.compact_len));
            let inb = self.b.ins().icmp(IntCC::UnsignedLessThan, chunk, len);
            self.guard(inb, slow);
        }
        let table = self.b.ins().load(PTR, mem(), vm, off(l.compact_table));
        let at = self.b.ins().ishl_imm_s(chunk, 3);
        let at = self.b.ins().iadd(table, at);
        let base = self.b.ins().load(PTR, mem(), at, 0);
        let o = self.b.ins().band_imm_s(word, (CHUNK_WORDS - 1) as i64);
        let o = self.b.ins().ishl_imm_s(o, 3);
        self.b.ins().iadd(base, o)
    }

    /// Whether storing a reference into compact cell `cell` needs the
    /// write barrier: the cell is old and not remembered.
    pub(crate) fn compact_needs_barrier(&mut self, cell: V) -> V {
        let f = self.b.ins().uload8(types::I32, mem(), cell, FLAGS_BYTE);
        let f = self
            .b
            .ins()
            .band_imm_s(f, i64::from(H::OLD | H::REMEMBERED));
        self.b.ins().icmp_imm_s(IntCC::Equal, f, i64::from(H::OLD))
    }

    /// Whether raw word `sw` stored into an old object must be seen by the
    /// next minor collection: an object, or a string, symbol or BigInt
    /// (the compact barrier does not look at the value's age).
    pub(crate) fn w_needs_trace(&mut self, sw: V) -> V {
        let is_obj = self.w_has_tag(sw, L::TAG_OBJECT);
        let prim = self.w_is_prim(sw);
        self.b.ins().bor(is_obj, prim)
    }

    /// Runs `fat` and `compact` for the two representations of `repr`
    /// (only one for a known representation) and joins their results
    /// (of type `ty`).
    pub(crate) fn split_repr<F, C>(&mut self, repr: Repr, ty: Type, fat: F, compact: C) -> V
    where
        F: FnOnce(&mut Self) -> V,
        C: FnOnce(&mut Self) -> V,
    {
        match repr {
            Repr::Fat => fat(self),
            Repr::Compact => compact(self),
            Repr::Either(flag) => {
                let fb = self.b.create_block();
                let cb = self.b.create_block();
                let done = self.b.create_block();
                let r = self.b.append_block_param(done, ty);
                self.b.ins().brif(flag, cb, &[], fb, &[]);
                self.b.switch_to_block(fb);
                let x = fat(self);
                self.b.ins().jump(done, &[BlockArg::Value(x)]);
                self.b.switch_to_block(cb);
                let y = compact(self);
                self.b.ins().jump(done, &[BlockArg::Value(y)]);
                self.b.switch_to_block(done);
                r
            }
        }
    }

    /// The object named by handle bits `bits` (an object word, or
    /// `ObjRef::to_bits`; the tag is not looked at), or a jump to `slow`
    /// if the handle is not live: a slot-table cell of the generation, or
    /// a compact cell in the table (with `epoch`, also of the handle's
    /// epoch: for handles that nothing keeps alive, like a site's
    /// prototype objects). With `stored`, also jumps to `slow` if storing
    /// that value needs the write barrier (see [`Tx::value_object`]).
    /// `ig`: the slot-table handle's index and generation (`i32`s), if
    /// read already (else taken from `bits`, an object word).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handle_oref(
        &mut self,
        o: &ObjLayout,
        bits: V,
        ig: Option<(V, V)>,
        slow: Block,
        known: Option<bool>,
        stored: Option<V>,
        epoch: bool,
    ) -> ORef {
        let repr = self.repr_of(bits, known);
        if !self.code.follow_forwarded && !matches!(repr, Repr::Fat) {
            return self.handle_oref_unfollowed(o, bits, ig, slow, repr, stored, epoch);
        }
        if let Repr::Fat = repr {
            let (index, generation) = match ig {
                Some(x) => x,
                None => self.word_handle(bits),
            };
            let addr = self.cell_at(o, index, generation, CELL_OBJECT, o.l.object, slow, stored);
            return ORef { addr, repr };
        }
        // A compact cell forwarded to a slot-table cell (it outgrew its
        // capacity) is followed: the reference is then the slot-table
        // object's, and the flag of the result says which one it is.
        let fb = self.b.create_block();
        let index_p = self.b.append_block_param(fb, types::I32);
        let gen_p = self.b.append_block_param(fb, types::I32);
        let cb = self.b.create_block();
        let done = self.b.create_block();
        let addr = self.b.append_block_param(done, PTR);
        let flag = self.b.append_block_param(done, types::I8);
        match repr {
            Repr::Either(f) => {
                let (index, generation) = match ig {
                    Some(x) => x,
                    None => self.word_handle(bits),
                };
                self.b.ins().brif(
                    f,
                    cb,
                    &[],
                    fb,
                    &[BlockArg::Value(index), BlockArg::Value(generation)],
                );
            }
            _ => {
                self.b.ins().jump(cb, &[]);
            }
        }
        self.b.switch_to_block(cb);
        let cell = self.compact_cell(o, bits, Some(slow));
        if epoch {
            let h = self.b.ins().load(types::I64, mem(), cell, 0);
            let e = self.b.ins().ushr_imm_s(h, i64::from(H::EPOCH_SHIFT));
            let e = self.b.ins().band_imm_s(e, 0xFFFF);
            let g = self.b.ins().ushr_imm_s(bits, 32);
            let g = self.b.ins().band_imm_s(g, 0xFFFF);
            let ok = self.b.ins().icmp(IntCC::Equal, e, g);
            self.guard(ok, slow);
        }
        let (fwd, next) = self.compact_forward(cell);
        let (fi, fg) = self.word_handle(next);
        let nb = self.b.create_block();
        self.b.ins().brif(
            fwd,
            fb,
            &[BlockArg::Value(fi), BlockArg::Value(fg)],
            nb,
            &[],
        );
        self.b.switch_to_block(nb);
        if let Some(sv) = stored {
            let needs = self.compact_needs_barrier(cell);
            let sw = self.word(sv);
            let tr = self.w_needs_trace(sw);
            let dirty = self.b.ins().band(needs, tr);
            let clean = self.b.ins().icmp_imm_s(IntCC::Equal, dirty, 0);
            self.guard(clean, slow);
        }
        let one = self.b.ins().iconst(types::I8, 1);
        self.b
            .ins()
            .jump(done, &[BlockArg::Value(cell), BlockArg::Value(one)]);
        self.b.switch_to_block(fb);
        let ob = self.cell_at(o, index_p, gen_p, CELL_OBJECT, o.l.object, slow, stored);
        let zero = self.b.ins().iconst(types::I8, 0);
        self.b
            .ins()
            .jump(done, &[BlockArg::Value(ob), BlockArg::Value(zero)]);
        self.b.switch_to_block(done);
        ORef {
            addr,
            repr: Repr::Either(flag),
        }
    }

    /// [`Tx::handle_oref`] for code that does not follow forwarded cells
    /// (a forwarded cell then has no shape and fails the guards).
    #[allow(clippy::too_many_arguments)]
    fn handle_oref_unfollowed(
        &mut self,
        o: &ObjLayout,
        bits: V,
        ig: Option<(V, V)>,
        slow: Block,
        repr: Repr,
        stored: Option<V>,
        epoch: bool,
    ) -> ORef {
        let addr = self.split_repr(
            repr,
            PTR,
            |t| {
                let (index, generation) = match ig {
                    Some(x) => x,
                    None => t.word_handle(bits),
                };
                t.cell_at(o, index, generation, CELL_OBJECT, o.l.object, slow, stored)
            },
            |t| {
                let cell = t.compact_cell(o, bits, Some(slow));
                let mut ok = None;
                if epoch {
                    let h = t.b.ins().load(types::I64, mem(), cell, 0);
                    let e = t.b.ins().ushr_imm_s(h, i64::from(H::EPOCH_SHIFT));
                    let e = t.b.ins().band_imm_s(e, 0xFFFF);
                    let g = t.b.ins().ushr_imm_s(bits, 32);
                    let g = t.b.ins().band_imm_s(g, 0xFFFF);
                    ok = Some(t.b.ins().icmp(IntCC::Equal, e, g));
                }
                if let Some(sv) = stored {
                    let needs = t.compact_needs_barrier(cell);
                    let sw = t.word(sv);
                    let tr = t.w_needs_trace(sw);
                    let dirty = t.b.ins().band(needs, tr);
                    let clean = t.b.ins().icmp_imm_s(IntCC::Equal, dirty, 0);
                    ok = Some(match ok {
                        Some(a) => t.b.ins().band(a, clean),
                        None => clean,
                    });
                }
                if let Some(ok) = ok {
                    t.guard(ok, slow);
                }
                cell
            },
        );
        ORef { addr, repr }
    }

    /// Whether compact cell `cell` is forwarded (a flag), and its second
    /// word (the slot-table object's word when it is).
    pub(crate) fn compact_forward(&mut self, cell: V) -> (V, V) {
        let shape = self.b.ins().load(types::I32, mem(), cell, 0);
        let fwd = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, shape, i64::from(COMPACT_FORWARDED as i32));
        let next = self.b.ins().load(types::I64, mem(), cell, 8);
        (fwd, next)
    }

    /// Runs `fat` on the slot-table object word and `compact` on the
    /// compact cell of live object word `w` (a dominating check), and
    /// joins their results (of type `ty`). A forwarded compact cell takes
    /// the `fat` path with its slot-table object's word, as
    /// [`Tx::handle_oref`] does, so the two always agree on the object.
    pub(crate) fn split_live<F, C>(
        &mut self,
        o: &ObjLayout,
        w: V,
        known: Option<bool>,
        ty: Type,
        fat: F,
        compact: C,
    ) -> V
    where
        F: FnOnce(&mut Self, V) -> V,
        C: FnOnce(&mut Self, V) -> V,
    {
        let repr = self.repr_of(w, known);
        if let Repr::Fat = repr {
            return fat(self, w);
        }
        if !self.code.follow_forwarded {
            // A dominating guard passed on the compact header: not
            // forwarded.
            return self.split_repr(
                repr,
                ty,
                |t| fat(t, w),
                |t| {
                    let cell = t.compact_cell(o, w, None);
                    compact(t, cell)
                },
            );
        }
        let fb = self.b.create_block();
        let wp = self.b.append_block_param(fb, types::I64);
        let cb = self.b.create_block();
        let done = self.b.create_block();
        let r = self.b.append_block_param(done, ty);
        match repr {
            Repr::Either(f) => {
                self.b.ins().brif(f, cb, &[], fb, &[BlockArg::Value(w)]);
            }
            _ => {
                self.b.ins().jump(cb, &[]);
            }
        }
        self.b.switch_to_block(cb);
        let cell = self.compact_cell(o, w, None);
        let (fwd, next) = self.compact_forward(cell);
        let nb = self.b.create_block();
        self.b
            .ins()
            .brif(fwd, fb, &[BlockArg::Value(next)], nb, &[]);
        self.b.switch_to_block(nb);
        let y = compact(self, cell);
        self.b.ins().jump(done, &[BlockArg::Value(y)]);
        self.b.switch_to_block(fb);
        let x = fat(self, wp);
        self.b.ins().jump(done, &[BlockArg::Value(x)]);
        self.b.switch_to_block(done);
        r
    }

    /// The object referenced by word `w`, or a jump to `slow` if it is not
    /// an object or not live (see [`Tx::handle_oref`]).
    pub(crate) fn word_oref(
        &mut self,
        o: &ObjLayout,
        w: V,
        slow: Block,
        known: Option<bool>,
        stored: Option<V>,
    ) -> ORef {
        let t = self.b.ins().ushr_imm_s(w, i64::from(L::TAG_SHIFT));
        let is_obj = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, t, L::TAG_OBJECT as i64);
        self.guard(is_obj, slow);
        self.handle_oref(o, w, None, slow, known, stored, false)
    }

    /// The shape of object `r` (an `i32`) if it is in shaped mode and its
    /// kind tag is in `kinds` (as `CheckShape::kinds`, `u32::MAX`: any),
    /// else -1 (never a shape id). A compact object is ordinary; a
    /// forwarded or dead compact cell has no shape.
    pub(crate) fn oref_shape(&mut self, o: &ObjLayout, r: ORef, kinds: u32) -> V {
        let compact_ok = kinds == u32::MAX || kinds & (1 << kind_tags::ORDINARY) != 0;
        let ob = r.addr;
        self.split_repr(
            r.repr,
            types::I32,
            |t| {
                let l = &o.l;
                let ntag = t.b.ins().uload8(types::I32, mem(), ob, off(l.named));
                let shaped =
                    t.b.ins()
                        .icmp_imm_s(IntCC::Equal, ntag, i64::from(NAMED_SHAPED));
                let ok = match t.kind_in(o, ob, kinds) {
                    Some(k) => t.b.ins().band(shaped, k),
                    None => shaped,
                };
                let shape =
                    t.b.ins()
                        .load(types::I32, mem(), ob, off(l.named + l.named_shape));
                let none = t.b.ins().iconst(types::I32, -1);
                t.b.ins().select(ok, shape, none)
            },
            |t| {
                if !compact_ok {
                    return t.b.ins().iconst(types::I32, -1);
                }
                let shape = t.b.ins().load(types::I32, mem(), ob, 0);
                let real = t.b.ins().icmp_imm_s(
                    IntCC::UnsignedLessThan,
                    shape,
                    i64::from(COMPACT_FORWARDED as i32),
                );
                let none = t.b.ins().iconst(types::I32, -1);
                t.b.ins().select(real, shape, none)
            },
        )
    }

    /// The shape word of object `r`, known to be in shaped mode (a
    /// dominating check), as an `i32`.
    pub(crate) fn oref_shape_known(&mut self, o: &ObjLayout, r: ORef) -> V {
        let ob = r.addr;
        let at = o.l.named + o.l.named_shape;
        self.split_repr(
            r.repr,
            types::I32,
            |t| t.b.ins().load(types::I32, mem(), ob, off(at)),
            |t| t.b.ins().load(types::I32, mem(), ob, 0),
        )
    }

    /// The address of slot word `slot` (an `i64`) of object `r`, whose
    /// shape (checked before) has it (see [`Tx::data_slot_addr`]).
    pub(crate) fn oref_slot(&mut self, o: &ObjLayout, r: ORef, slot: V, slow: Block) -> V {
        let ob = r.addr;
        self.split_repr(
            r.repr,
            PTR,
            |t| t.data_slot_addr(o, ob, slot, slow),
            |t| {
                let byte = t.b.ins().ishl_imm_s(slot, 3);
                let a = t.b.ins().iadd(ob, byte);
                t.b.ins().iadd_imm_s(a, SLOTS)
            },
        )
    }

    /// [`Tx::oref_slot`] for a slot number known when the code is compiled.
    pub(crate) fn oref_slot_const(&mut self, o: &ObjLayout, r: ORef, slot: u64, slow: Block) -> V {
        let ob = r.addr;
        self.split_repr(
            r.repr,
            PTR,
            |t| t.data_slot_addr_const(o, ob, slot, slow),
            |t| t.b.ins().iadd_imm_s(ob, SLOTS + 8 * slot as i64),
        )
    }

    /// Continues if object `r` is in shaped mode with one of `shapes` and
    /// its kind tag is in `kinds`, else jumps to `slow` (see
    /// [`Tx::guard_shapes`]).
    pub(crate) fn guard_shapes_ref(
        &mut self,
        o: &ObjLayout,
        r: ORef,
        shapes: &[u32],
        kinds: u32,
        slow: Block,
    ) {
        if let Repr::Fat = r.repr {
            self.guard_shapes(o, r.addr, shapes, kinds, slow);
            return;
        }
        let shape = self.oref_shape(o, r, kinds);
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
        match any {
            Some(a) => self.guard(a, slow),
            None => {
                let real = self.b.ins().icmp_imm_s(IntCC::NotEqual, shape, -1);
                self.guard(real, slow);
            }
        }
    }

    /// The slot word of `cases` (shape, slot) selected by the shape of
    /// object `r` (one of them, checked before), as an `i64`.
    pub(crate) fn select_slot_ref(&mut self, o: &ObjLayout, r: ORef, cases: &[(u32, u64)]) -> V {
        if let Repr::Fat = r.repr {
            return self.select_slot(o, r.addr, cases);
        }
        let shape = self.oref_shape_known(o, r);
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

    /// The address of slot word `slot` of the live object of word `w`
    /// whose shape a dominating check proved to have it (JSIR's field
    /// operations): one branch on the representation.
    pub(crate) fn known_slot_const(
        &mut self,
        o: &ObjLayout,
        w: V,
        known: Option<bool>,
        slot: u64,
        fail: Block,
    ) -> V {
        self.split_live(
            o,
            w,
            known,
            PTR,
            |t, w| {
                let ob = t.word_known_object(o, w);
                t.data_slot_addr_const(o, ob, slot, fail)
            },
            |t, cell| t.b.ins().iadd_imm_s(cell, SLOTS + 8 * slot as i64),
        )
    }

    /// The live object of word `w` (a dominating check), for operations
    /// that look at it more than once.
    pub(crate) fn word_known_oref(&mut self, o: &ObjLayout, w: V, known: Option<bool>) -> ORef {
        if let Repr::Fat = self.repr_of(w, known) {
            let addr = self.word_known_object(o, w);
            return ORef {
                addr,
                repr: Repr::Fat,
            };
        }
        if !self.code.follow_forwarded {
            let repr = self.repr_of(w, known);
            let addr = self.split_repr(
                repr,
                PTR,
                |t| t.word_known_object(o, w),
                |t| t.compact_cell(o, w, None),
            );
            return ORef { addr, repr };
        }
        // As `split_live`, with the representation of the result.
        let fb = self.b.create_block();
        let wp = self.b.append_block_param(fb, types::I64);
        let cb = self.b.create_block();
        let done = self.b.create_block();
        let addr = self.b.append_block_param(done, PTR);
        let flag = self.b.append_block_param(done, types::I8);
        match self.repr_of(w, known) {
            Repr::Either(f) => {
                self.b.ins().brif(f, cb, &[], fb, &[BlockArg::Value(w)]);
            }
            _ => {
                self.b.ins().jump(cb, &[]);
            }
        }
        self.b.switch_to_block(cb);
        let cell = self.compact_cell(o, w, None);
        let (fwd, next) = self.compact_forward(cell);
        let nb = self.b.create_block();
        self.b
            .ins()
            .brif(fwd, fb, &[BlockArg::Value(next)], nb, &[]);
        self.b.switch_to_block(nb);
        let one = self.b.ins().iconst(types::I8, 1);
        self.b
            .ins()
            .jump(done, &[BlockArg::Value(cell), BlockArg::Value(one)]);
        self.b.switch_to_block(fb);
        let ob = self.word_known_object(o, wp);
        let zero = self.b.ins().iconst(types::I8, 0);
        self.b
            .ins()
            .jump(done, &[BlockArg::Value(ob), BlockArg::Value(zero)]);
        self.b.switch_to_block(done);
        ORef {
            addr,
            repr: Repr::Either(flag),
        }
    }
}
