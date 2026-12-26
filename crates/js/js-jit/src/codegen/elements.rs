//! Inline element access (`GetKeyed` / `SetKeyed` with a Number key):
//!
//! * dense elements of ordinary objects and Arrays: bounds and hole checks
//!   (stores: an existing element below an extensible Array's `length`,
//!   with the GC write barrier check);
//! * typed arrays of the 8-, 16- and 32-bit integer kinds, `Uint8Clamped`,
//!   `Float32` and `Float64` with a fixed length: the view must lie within
//!   its buffer, which must not be detached (see
//!   `oxide_js_vm::jit::JitIcLayout`); stores convert the Number like the
//!   VM (integers by truncation modulo 2^n, clamping with ties to even).
//!
//! Anything else (holes, out-of-bounds indices, sparse or frozen arrays,
//! length-tracking views, NaN or huge numbers stored into integer arrays,
//! other receivers) takes the fast helper, then the VM.

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{
    Block, BlockArg, InstBuilder, JumpTableData, MemFlagsData, Type, Value as V, types,
};
use oxide_js_bytecode::code::JitInfo;
use oxide_js_vm::jit::{CELL_OBJECT, ELEMENTS_DENSE};
use oxide_js_vm::object::kind_tags;
use oxide_js_vm::value::raw_layout as L;

use super::{PTR, TWO_POW_63, Tx, mem};
use crate::rt::{IcLayout, ObjLayout};

fn off(x: usize) -> i32 {
    i32::try_from(x).expect("layout offsets are small")
}

/// Typed array element bytes may be unaligned in principle.
pub(crate) fn raw() -> MemFlagsData {
    MemFlagsData::new().with_notrap()
}

/// The element kinds compiled inline, by `TypedKind` discriminant: the
/// element type and whether it is signed (`None`: not inline).
pub(crate) const KINDS: [Option<(Type, bool)>; 10] = [
    Some((types::I8, true)),
    Some((types::I8, false)),
    Some((types::I8, false)),
    Some((types::I16, true)),
    Some((types::I16, false)),
    Some((types::I32, true)),
    Some((types::I32, false)),
    None,
    Some((types::F32, true)),
    Some((types::F64, true)),
];
pub(crate) const UINT8_CLAMPED: usize = 2;

impl Tx<'_, '_> {
    /// The array index held by the Number at `a` (an `i64`), or a jump to
    /// `miss`.
    pub(crate) fn index_at(&mut self, a: V, miss: Block) -> V {
        if !oxide_js_vm::value::int32_words() {
            return self.double_index_at(a, miss);
        }
        // An int32 word, nearly always: no conversion. As 64 bits
        // `tag | index` it is below `tag | 2^31` when not negative.
        let w = self.word(a);
        let tag = (L::TAG_INT32 << L::TAG_SHIFT) as i64;
        let i = self.b.ins().bxor_imm_s(w, tag);
        let int = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThan, i, 1i64 << 31);
        let done = self.b.create_block();
        let r = self.b.append_block_param(done, types::I64);
        let other = self.cold_block();
        self.b
            .ins()
            .brif(int, done, &[BlockArg::Value(i)], other, &[]);
        self.b.switch_to_block(other);
        let i = self.double_index_at(a, miss);
        self.b.ins().jump(done, &[BlockArg::Value(i)]);
        self.b.switch_to_block(done);
        r
    }

    /// [`Tx::index_at`] through the `f64` of the Number.
    fn double_index_at(&mut self, a: V, miss: Block) -> V {
        let f = self.checked_number(a, miss);
        let i = self.b.ins().fcvt_to_sint_sat(types::I64, f);
        let back = self.b.ins().fcvt_from_sint(types::F64, i);
        let exact = self.b.ins().fcmp(FloatCC::Equal, back, f);
        let nonneg = self
            .b
            .ins()
            .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, i, 0);
        let ok = self.b.ins().band(exact, nonneg);
        self.guard(ok, miss);
        i
    }

    /// `GetKeyed` inline paths; on a miss continues in a new block.
    pub(super) fn get_keyed_paths(&mut self, pc: usize, obj: u32) {
        let Some(o) = self.obj else {
            return;
        };
        if !self.code.may_see(pc, JitInfo::SEEN_ELEMENT) {
            // Only string (or symbol) keys while interpreted: the VM.
            return;
        }
        let miss = self.cold_block();
        let ra = self.reg_addr(obj);
        let ob = self.value_object(&o, ra, miss, None);
        let acc = self.acc_addr();
        let i = self.index_at(acc, miss);
        let k = self.b.ins().uload8(types::I32, mem(), ob, off(o.l.kind));
        let dense = self.b.create_block();
        let other = self.b.create_block();
        let ord = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::ORDINARY));
        let arr = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::ARRAY));
        let plain = self.b.ins().bor(ord, arr);
        self.b.ins().brif(plain, dense, &[], other, &[]);
        self.b.switch_to_block(dense);
        let e = self.dense_element(&o, ob, i, miss);
        let acc = self.acc_addr();
        // Elements are raw storage.
        self.copy(acc, e);
        self.next(pc);
        self.b.switch_to_block(other);
        // Typed arrays inline only where the interpreter saw one.
        let typed = self.code.may_see(pc, JitInfo::SEEN_TYPED_ARRAY);
        match o.ic.filter(|_| typed) {
            Some(icl) => {
                let ta =
                    self.b
                        .ins()
                        .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::TYPED_ARRAY));
                self.guard(ta, miss);
                let (tk, addr) = self.typed_element(&o, &icl, ob, i, miss);
                let done = self.b.create_block();
                let r = self.b.append_block_param(done, types::F64);
                let blocks: Vec<Block> = KINDS.iter().map(|_| self.b.create_block()).collect();
                self.kind_switch(tk, &blocks, miss);
                for (n, kind) in KINDS.iter().enumerate() {
                    self.b.switch_to_block(blocks[n]);
                    let Some((ty, signed)) = *kind else {
                        self.b.ins().jump(miss, &[]);
                        continue;
                    };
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
                // The accumulator holds the key, a Number.
                let acc = self.acc_addr();
                self.store_number_raw(acc, r);
                self.next(pc);
            }
            None => {
                self.b.ins().jump(miss, &[]);
            }
        }
        self.b.switch_to_block(miss);
    }

    /// `SetKeyed` inline paths; on a miss continues in a new block.
    pub(super) fn set_keyed_paths(&mut self, pc: usize, obj: u32, key: u32) {
        let Some(o) = self.obj else {
            return;
        };
        if !self.code.may_see(pc, JitInfo::SEEN_ELEMENT) {
            return;
        }
        let miss = self.cold_block();
        let ra = self.reg_addr(obj);
        let acc = self.acc_addr();
        let ob = self.value_object(&o, ra, miss, Some(acc));
        let ka = self.reg_addr(key);
        let i = self.index_at(ka, miss);
        let k = self.b.ins().uload8(types::I32, mem(), ob, off(o.l.kind));
        let dense = self.b.create_block();
        let other = self.b.create_block();
        let arr = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::ARRAY));
        self.b.ins().brif(arr, dense, &[], other, &[]);
        self.b.switch_to_block(dense);
        let ext = self
            .b
            .ins()
            .uload8(types::I32, mem(), ob, off(o.l.extensible));
        let ext = self.b.ins().icmp_imm_s(IntCC::NotEqual, ext, 0);
        let len = self
            .b
            .ins()
            .load(types::I32, mem(), ob, off(o.l.kind + o.l.array_length));
        let len = self.b.ins().uextend(types::I64, len);
        let below = self.b.ins().icmp(IntCC::UnsignedLessThan, i, len);
        let ok = self.b.ins().band(ext, below);
        self.guard(ok, miss);
        let e = self.dense_element(&o, ob, i, miss);
        let acc = self.acc_addr();
        self.copy_raw_out(e, acc);
        self.next(pc);
        self.b.switch_to_block(other);
        // Typed arrays inline only where the interpreter saw one.
        let typed = self.code.may_see(pc, JitInfo::SEEN_TYPED_ARRAY);
        match o.ic.filter(|_| typed) {
            Some(icl) => {
                let ta =
                    self.b
                        .ins()
                        .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::TYPED_ARRAY));
                self.guard(ta, miss);
                let acc = self.acc_addr();
                let f = self.checked_number(acc, miss);
                let (tk, addr) = self.typed_element(&o, &icl, ob, i, miss);
                let blocks: Vec<Block> = KINDS.iter().map(|_| self.b.create_block()).collect();
                self.kind_switch(tk, &blocks, miss);
                let next = self.next_block(pc);
                for (n, kind) in KINDS.iter().enumerate() {
                    self.b.switch_to_block(blocks[n]);
                    let Some((ty, _)) = *kind else {
                        self.b.ins().jump(miss, &[]);
                        continue;
                    };
                    if ty == types::F64 {
                        self.b.ins().store(raw(), f, addr, 0);
                    } else if ty == types::F32 {
                        let x = self.b.ins().fdemote(types::F32, f);
                        self.b.ins().store(raw(), x, addr, 0);
                    } else if n == UINT8_CLAMPED {
                        // NaN and non-positive values give 0.
                        let zero = self.b.ins().f64const(0.0);
                        let pos = self.b.ins().fcmp(FloatCC::GreaterThan, f, zero);
                        let max = self.b.ins().f64const(255.0);
                        let c = self.b.ins().fmin(f, max);
                        let c = self.b.ins().nearest(c);
                        let c = self.b.ins().select(pos, c, zero);
                        let x = self.b.ins().fcvt_to_uint_sat(types::I32, c);
                        let x = self.b.ins().ireduce(types::I8, x);
                        self.b.ins().store(raw(), x, addr, 0);
                    } else {
                        // ToInt32 and friends: truncation modulo 2^n for
                        // magnitudes below 2^63 (others go to the VM).
                        let a = self.b.ins().fabs(f);
                        let lim = self.b.ins().f64const(TWO_POW_63);
                        let small = self.b.ins().fcmp(FloatCC::LessThan, a, lim);
                        self.guard(small, miss);
                        let x = self.b.ins().fcvt_to_sint_sat(types::I64, f);
                        let x = self.b.ins().ireduce(ty, x);
                        self.b.ins().store(raw(), x, addr, 0);
                    }
                    self.b.ins().jump(next, &[]);
                }
            }
            None => {
                self.b.ins().jump(miss, &[]);
            }
        }
        self.b.switch_to_block(miss);
    }

    /// Jumps to `blocks[tk]` (`tk`: an `i32` element kind), or to `miss`.
    pub(crate) fn kind_switch(&mut self, tk: V, blocks: &[Block], miss: Block) {
        let default = self.b.func.dfg.block_call(miss, &[]);
        let table: Vec<_> = blocks
            .iter()
            .map(|&b| self.b.func.dfg.block_call(b, &[]))
            .collect();
        let jt = self
            .b
            .create_jump_table(JumpTableData::new(default, &table));
        self.b.ins().br_table(tk, jt);
    }

    /// The address of dense element `i` (present) of object `ob`, or a
    /// jump to `miss`.
    pub(crate) fn dense_element(&mut self, o: &ObjLayout, ob: V, i: V, miss: Block) -> V {
        let e = self.b.ins().iadd_imm_s(ob, o.l.elements as i64);
        let t = self.b.ins().uload8(types::I32, mem(), e, 0);
        let is_dense = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, t, i64::from(ELEMENTS_DENSE));
        self.guard(is_dense, miss);
        let v = self.b.ins().iadd_imm_s(e, o.l.dense as i64);
        let len = self.b.ins().load(types::I64, mem(), v, o.vec_len);
        let inb = self.b.ins().icmp(IntCC::UnsignedLessThan, i, len);
        self.guard(inb, miss);
        let ptr = self.b.ins().load(PTR, mem(), v, o.vec_ptr);
        let byte = self.b.ins().imul_imm_s(i, L::SIZE as i64);
        let a = self.b.ins().iadd(ptr, byte);
        let t = self.word(a);
        let present = self.b.ins().icmp_imm_s(IntCC::NotEqual, t, L::EMPTY as i64);
        self.guard(present, miss);
        a
    }

    /// The dense view of object `ob` (JSIR's `DenseView`, design-jsir.md
    /// §14.30): the address of dense element 0, or a jump to `miss`: not
    /// an ordinary object or Array with dense elements, more than
    /// `i32::MAX` elements; `store`: not an extensible Array whose elements
    /// are no longer than its `length`.
    pub(crate) fn dense_view(&mut self, o: &ObjLayout, ob: V, store: bool, miss: Block) -> V {
        let k = self.b.ins().uload8(types::I32, mem(), ob, off(o.l.kind));
        let arr = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::ARRAY));
        let mut ok = if store {
            arr
        } else {
            let ord = self
                .b
                .ins()
                .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::ORDINARY));
            self.b.ins().bor(ord, arr)
        };
        if store {
            let ext = self
                .b
                .ins()
                .uload8(types::I32, mem(), ob, off(o.l.extensible));
            let ext = self.b.ins().icmp_imm_s(IntCC::NotEqual, ext, 0);
            ok = self.b.ins().band(ok, ext);
        }
        let e = self.b.ins().iadd_imm_s(ob, o.l.elements as i64);
        let t = self.b.ins().uload8(types::I32, mem(), e, 0);
        let is_dense = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, t, i64::from(ELEMENTS_DENSE));
        ok = self.b.ins().band(ok, is_dense);
        // The kind and the tag first: the length is read only from an
        // Array's dense elements.
        self.guard(ok, miss);
        let v = self.b.ins().iadd_imm_s(e, o.l.dense as i64);
        let len = self.b.ins().load(types::I64, mem(), v, o.vec_len);
        let mut fits =
            self.b
                .ins()
                .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, len, i64::from(i32::MAX));
        if store {
            let alen = self
                .b
                .ins()
                .load(types::I32, mem(), ob, off(o.l.kind + o.l.array_length));
            let alen = self.b.ins().uextend(types::I64, alen);
            let c = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, len, alen);
            fits = self.b.ins().band(fits, c);
        }
        self.guard(fits, miss);
        self.b.ins().load(PTR, mem(), v, o.vec_ptr)
    }

    /// Jumps to `miss` unless object `ob` (whose dense view passed) is an
    /// Array whose dense elements are as long as its `length` (JSIR's
    /// `CheckPacked`).
    pub(crate) fn check_packed(&mut self, o: &ObjLayout, ob: V, miss: Block) {
        let k = self.b.ins().uload8(types::I32, mem(), ob, off(o.l.kind));
        let arr = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::ARRAY));
        let alen = self
            .b
            .ins()
            .load(types::I32, mem(), ob, off(o.l.kind + o.l.array_length));
        let alen = self.b.ins().uextend(types::I64, alen);
        let v = self
            .b
            .ins()
            .iadd_imm_s(ob, (o.l.elements + o.l.dense) as i64);
        let len = self.b.ins().load(types::I64, mem(), v, o.vec_len);
        let same = self.b.ins().icmp(IntCC::Equal, len, alen);
        let ok = self.b.ins().band(arr, same);
        self.guard(ok, miss);
    }

    /// The length (an `i32`) of the dense elements of object `ob`, whose
    /// dense view passed.
    pub(crate) fn dense_len(&mut self, o: &ObjLayout, ob: V) -> V {
        let v = self
            .b
            .ins()
            .iadd_imm_s(ob, (o.l.elements + o.l.dense) as i64);
        let len = self.b.ins().load(types::I64, mem(), v, o.vec_len);
        self.b.ins().ireduce(types::I32, len)
    }

    /// The view of typed array `ob` (JSIR's `TypedView`, design-jsir.md
    /// §14.29): the address of element 0, or a jump to `miss`
    /// (length-tracking view, detached buffer, view out of its buffer's
    /// bounds, more than `i32::MAX` elements, an unknown kind). The checks
    /// of [`Tx::typed_element`] without the index.
    pub(crate) fn typed_view(&mut self, o: &ObjLayout, icl: &IcLayout, ob: V, miss: Block) -> V {
        let il = &icl.l;
        let tp = self
            .b
            .ins()
            .load(PTR, mem(), ob, off(o.l.kind + o.f.kind_box));
        let tk = self.b.ins().uload8(types::I32, mem(), tp, off(il.ta_kind));
        let lt = self
            .b
            .ins()
            .uload8(types::I32, mem(), tp, off(il.ta_length) + icl.optu_tag);
        let fixed = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, lt, i64::from(icl.optu_some));
        let small = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThan, tk, KINDS.len() as i64);
        let ok = self.b.ins().band(fixed, small);
        self.guard(ok, miss);
        let len = self
            .b
            .ins()
            .load(types::I64, mem(), tp, off(il.ta_length) + icl.optu_value);
        let int = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, len, i64::from(i32::MAX));
        self.guard(int, miss);
        let offset = self.b.ins().load(types::I64, mem(), tp, off(il.ta_offset));
        let bi = self.b.ins().load(types::I32, mem(), tp, off(il.ta_buffer));
        let bg = self
            .b
            .ins()
            .load(types::I32, mem(), tp, off(il.ta_buffer) + 4);
        let bo = self.cell_at(o, bi, bg, CELL_OBJECT, o.l.object, miss, None);
        let bk = self.b.ins().uload8(types::I32, mem(), bo, off(o.l.kind));
        let is_buf = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, bk, i64::from(kind_tags::ARRAY_BUFFER));
        self.guard(is_buf, miss);
        let bp = self
            .b
            .ins()
            .load(PTR, mem(), bo, off(o.l.kind + o.f.kind_box));
        let ptr = self.b.ins().load(PTR, mem(), bp, off(il.ab_addr));
        let blen = self.b.ins().load(types::I64, mem(), bp, off(il.ab_len));
        let ok = self.b.ins().icmp_imm_s(IntCC::NotEqual, ptr, 0);
        self.guard(ok, miss);
        let shift = self.kind_shift(tk);
        let span = self.b.ins().ishl(len, shift);
        let end = self.b.ins().iadd(offset, span);
        let within = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, end, blen);
        self.guard(within, miss);
        self.b.ins().iadd(ptr, offset)
    }

    /// The element count (an `i32`) or kind (an `i32`, `kind`) of typed
    /// array `ob`, whose view passed ([`Tx::typed_view`]).
    pub(crate) fn typed_meta(&mut self, o: &ObjLayout, icl: &IcLayout, ob: V, kind: bool) -> V {
        let il = &icl.l;
        let tp = self
            .b
            .ins()
            .load(PTR, mem(), ob, off(o.l.kind + o.f.kind_box));
        if kind {
            return self.b.ins().uload8(types::I32, mem(), tp, off(il.ta_kind));
        }
        let len = self
            .b
            .ins()
            .load(types::I64, mem(), tp, off(il.ta_length) + icl.optu_value);
        self.b.ins().ireduce(types::I32, len)
    }

    /// log2 of the element size of kind `tk` (an `i32` below
    /// `KINDS.len()`), as an `i64`.
    pub(crate) fn kind_shift(&mut self, tk: V) -> V {
        // By kind (0..=9): 0 0 0 1 1 2 2 1 2 3.
        let tk64 = self.b.ins().uextend(types::I64, tk);
        let sh = self.b.ins().imul_imm_s(tk64, 2);
        let table = self
            .b
            .ins()
            .iconst(types::I64, 0b11_10_01_10_10_01_01_00_00_00);
        let shift = self.b.ins().ushr(table, sh);
        self.b.ins().band_imm_s(shift, 3)
    }

    /// For typed array `ob` and index `i`: its element kind (an `i32`) and
    /// the address of element `i`, or a jump to `miss` (length-tracking
    /// view, detached buffer, view out of its buffer's bounds, index out of
    /// bounds). The element size is taken from the kind.
    pub(crate) fn typed_element(
        &mut self,
        o: &ObjLayout,
        icl: &IcLayout,
        ob: V,
        i: V,
        miss: Block,
    ) -> (V, V) {
        let il = &icl.l;
        let tp = self
            .b
            .ins()
            .load(PTR, mem(), ob, off(o.l.kind + o.f.kind_box));
        let tk = self.b.ins().uload8(types::I32, mem(), tp, off(il.ta_kind));
        let lt = self
            .b
            .ins()
            .uload8(types::I32, mem(), tp, off(il.ta_length) + icl.optu_tag);
        let fixed = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, lt, i64::from(icl.optu_some));
        let small = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThan, tk, KINDS.len() as i64);
        let ok = self.b.ins().band(fixed, small);
        self.guard(ok, miss);
        let len = self
            .b
            .ins()
            .load(types::I64, mem(), tp, off(il.ta_length) + icl.optu_value);
        let inb = self.b.ins().icmp(IntCC::UnsignedLessThan, i, len);
        self.guard(inb, miss);
        let offset = self.b.ins().load(types::I64, mem(), tp, off(il.ta_offset));
        let bi = self.b.ins().load(types::I32, mem(), tp, off(il.ta_buffer));
        let bg = self
            .b
            .ins()
            .load(types::I32, mem(), tp, off(il.ta_buffer) + 4);
        let bo = self.cell_at(o, bi, bg, CELL_OBJECT, o.l.object, miss, None);
        let bk = self.b.ins().uload8(types::I32, mem(), bo, off(o.l.kind));
        let is_buf = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, bk, i64::from(kind_tags::ARRAY_BUFFER));
        self.guard(is_buf, miss);
        let bp = self
            .b
            .ins()
            .load(PTR, mem(), bo, off(o.l.kind + o.f.kind_box));
        // Present (not detached): a non-zero address.
        let ptr = self.b.ins().load(PTR, mem(), bp, off(il.ab_addr));
        let blen = self.b.ins().load(types::I64, mem(), bp, off(il.ab_len));
        let ok = self.b.ins().icmp_imm_s(IntCC::NotEqual, ptr, 0);
        self.guard(ok, miss);
        // log2 of the element size by kind (0..=9): 0 0 0 1 1 2 2 1 2 3.
        let tk64 = self.b.ins().uextend(types::I64, tk);
        let sh = self.b.ins().imul_imm_s(tk64, 2);
        let table = self
            .b
            .ins()
            .iconst(types::I64, 0b11_10_01_10_10_01_01_00_00_00);
        let shift = self.b.ins().ushr(table, sh);
        let shift = self.b.ins().band_imm_s(shift, 3);
        // The view lies within the buffer: offset + len << shift <= blen
        // (lengths are far below 2^61, so this does not overflow).
        let span = self.b.ins().ishl(len, shift);
        let end = self.b.ins().iadd(offset, span);
        let within = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, end, blen);
        self.guard(within, miss);
        let at = self.b.ins().ishl(i, shift);
        let at = self.b.ins().iadd(at, offset);
        let addr = self.b.ins().iadd(ptr, at);
        (tk, addr)
    }
}
