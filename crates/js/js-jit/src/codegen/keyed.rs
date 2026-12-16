//! String keys in machine code (the shared stubs): `o[key]` and
//! `o.hasOwnProperty(key)` answered by the VM's keyed megamorphic cache
//! (the module docs of [`oxide_js_vm::ic`]), which compiled code probes in
//! place.
//!
//! The table maps (shape, key string by identity) to a resolution in an
//! inline-cache site's words. It holds only string keys that are not array
//! indices, and keeps its key strings alive, so an entry whose key is this
//! very string answers for it. The probe compares the receiver's shape and
//! the key with the two entries they can be at; a load then goes on as at
//! a site with the entry's words (the chain guards of prototype data and
//! of missing properties included), `hasOwnProperty` needs only the kind.
//! Everything else (dictionary-mode, exotic and host receivers, accessors,
//! the extended kinds, keys not in the table) is left to the light helpers
//! (`rt::h_get_keyed_str`, `rt::h_call_intrinsic`), which fill the table.

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{AbiParam, Block, BlockArg, InstBuilder, Value as V, types};
use oxide_js_vm::ic::{self, kind};
use oxide_js_vm::object::kind_tags;
use oxide_js_vm::value::raw_layout as L;

use super::compact::{ORef, PLAIN_KINDS};
use super::{PTR, Tx, mem};
use crate::rt::{ObjLayout, StrLayout};

/// Whether the stubs probe the keyed megamorphic cache (default;
/// `OXJS_KEYED_PROBE=0`: the light helpers only, for A/B runs).
pub(crate) fn keyed_probe() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_KEYED_PROBE").is_none_or(|v| v != "0"))
}

/// `OXJS_IC_VERIFY=1`: every hit of the probe is checked by the VM.
fn verify() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_IC_VERIFY").is_some_and(|v| v != "0"))
}

impl Tx<'_, '_> {
    /// `o[key]` for the string key at `ka` and the receiver at `ra`: the
    /// value goes to the accumulator and the instruction ends; anything the
    /// table does not answer continues at `miss`, nothing done.
    pub(super) fn keyed_probe_load(&mut self, o: &ObjLayout, ra: V, ka: V, miss: Block) {
        let Some((r, e, head)) = self.keyed_entry(o, ra, ka, PLAIN_KINDS, miss) else {
            self.b.ins().jump(miss, &[]);
            return;
        };
        let kd = self.b.ins().ushr_imm_s(head, 32);
        let kd = self.b.ins().band_imm_s(kd, 0xfff);
        let found = self.b.create_block();
        let value = self.b.append_block_param(found, types::I64);
        // Own data: the kind with depth 0.
        let own = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, kd, i64::from(kind::OWN_DATA));
        let own_blk = self.b.create_block();
        let chain = self.b.create_block();
        self.b.ins().brif(own, own_blk, &[], chain, &[]);
        self.b.switch_to_block(own_blk);
        let slot = self.b.ins().ushr_imm_s(head, 48);
        let va = self.oref_slot(o, r, slot, miss);
        let v = self.load_word(va);
        self.b.ins().jump(found, &[BlockArg::Value(v)]);
        // Missing and prototype data, by the length of the chain.
        self.b.switch_to_block(chain);
        for (k, depths) in [(kind::MISSING, 0..=4usize), (kind::PROTO_DATA, 1..=4)] {
            for depth in depths {
                let want = i64::from(k) | ((depth as i64) << 8);
                let hit = self.b.ins().icmp_imm_s(IntCC::Equal, kd, want);
                let (blk, rest) = (self.b.create_block(), self.b.create_block());
                self.b.ins().brif(hit, blk, &[], rest, &[]);
                self.b.switch_to_block(blk);
                let holder = self.chain_holder(o, r, e, depth, miss);
                let v = if k == kind::MISSING {
                    self.b.ins().iconst(types::I64, L::UNDEFINED as i64)
                } else {
                    let slot = self.b.ins().ushr_imm_s(head, 48);
                    let va = self.oref_slot(o, holder, slot, miss);
                    self.load_word(va)
                };
                self.b.ins().jump(found, &[BlockArg::Value(v)]);
                self.b.switch_to_block(rest);
            }
        }
        self.b.ins().jump(miss, &[]);
        self.b.switch_to_block(found);
        if verify() {
            self.verify_keyed(ra, ka, value, false);
        }
        let acc = self.acc_addr();
        self.store_word0(acc, value);
        self.next(0);
    }

    /// `Object.prototype.hasOwnProperty` of the receiver at `ra` for the
    /// string key at `ka`: a Boolean goes to the accumulator and the
    /// instruction ends, or `miss`, nothing done.
    pub(super) fn keyed_probe_has_own(&mut self, o: &ObjLayout, ra: V, ka: V, miss: Block) {
        // Ordinary objects only, as `Vm::has_own_str`.
        let kinds = 1 << kind_tags::ORDINARY;
        let Some((_, _, head)) = self.keyed_entry(o, ra, ka, kinds, miss) else {
            self.b.ins().jump(miss, &[]);
            return;
        };
        // An own property (data or accessor), or a resolution that says
        // there is none: on the prototype chain, or nowhere. The shape
        // compared is no dictionary's, so the extended kinds count too.
        let k = self.b.ins().ushr_imm_s(head, 32);
        let k = self.b.ins().band_imm_s(k, i64::from(!kind::X));
        let is = |tx: &mut Self, ks: &[u8]| {
            let mask = ks.iter().fold(0i64, |m, &k| m | (1 << k));
            let one = tx.b.ins().iconst(types::I64, 1);
            let bit = tx.b.ins().ishl(one, k);
            let hit = tx.b.ins().band_imm_s(bit, mask);
            tx.b.ins().icmp_imm_s(IntCC::NotEqual, hit, 0)
        };
        let own = is(self, &[kind::OWN_DATA, kind::OWN_ACCESSOR]);
        let absent = is(
            self,
            &[
                kind::PROTO_DATA,
                kind::PROTO_ACCESSOR,
                kind::MISSING,
                kind::ABSENT,
            ],
        );
        let known = self.b.ins().bor(own, absent);
        self.guard(known, miss);
        let t = self.b.ins().iconst(types::I64, L::TRUE as i64);
        let f = self.b.ins().iconst(types::I64, L::FALSE as i64);
        let v = self.b.ins().select(own, t, f);
        if verify() {
            self.verify_keyed(ra, ka, v, true);
        }
        let acc = self.acc_addr();
        self.store_word0(acc, v);
        self.next(0);
    }

    /// The entry of the keyed megamorphic cache for the receiver at `ra`
    /// (an object of one of `kinds` in shaped mode) and the string at `ka`:
    /// the receiver, the address of the entry's site words and the head
    /// word. Jumps to `miss` without one; `None` if the table cannot be
    /// read in place.
    fn keyed_entry(
        &mut self,
        o: &ObjLayout,
        ra: V,
        ka: V,
        kinds: u32,
        miss: Block,
    ) -> Option<(ORef, V, V)> {
        let sl: StrLayout = o.strs?;
        let kl = sl.keyed.filter(|_| keyed_probe())?;
        let kw = self.word(ka);
        let is_str = self.w_has_tag(kw, L::TAG_STRING);
        self.guard(is_str, miss);
        let (r, shape) = self.shaped_receiver(o, ra, kinds, miss);
        let table = self.cache_table(o, kl.table, miss);
        let vm = self.vm_addr();
        // The key string's `Rc` pointer, from its primitive table entry.
        let strs = self.b.ins().load(PTR, mem(), vm, sl.entries + o.vec_ptr);
        let i = self.b.ins().band_imm_s(kw, 0xFFFF_FFFF);
        let byte = self.b.ins().imul_imm_s(i, sl.entry_size);
        let at = self.b.ins().iadd(strs, byte);
        let rc = self.b.ins().load(PTR, mem(), at, sl.entry_str);
        // `ic::keyed_index`.
        let sh = self.b.ins().uextend(types::I64, shape);
        let h1 = self.b.ins().imul_imm_s(sh, ic::KEYED_HASH_SHAPE as i64);
        let addr = self.b.ins().iadd_imm_s(rc, sl.addr);
        let h2 = self.b.ins().imul_imm_s(addr, ic::KEYED_HASH_KEY as i64);
        let h = self.b.ins().bxor(h1, h2);
        let i = self.b.ins().ushr_imm_s(h, i64::from(ic::KEYED_HASH_SHIFT));
        let hit = self.b.create_block();
        let entry = self.b.append_block_param(hit, PTR);
        let head = self.b.append_block_param(hit, types::I64);
        for way in 0..2 {
            let i = if way == 0 {
                i
            } else {
                self.b.ins().bxor_imm_s(i, 1)
            };
            let byte = self.b.ins().imul_imm_s(i, kl.entry as i64);
            let e = self.b.ins().iadd(table, byte);
            let name = self.b.ins().load(PTR, mem(), e, kl.name as i32);
            let hd = self.b.ins().load(types::I64, mem(), e, kl.ic as i32);
            let hs = self.b.ins().ireduce(types::I32, hd);
            let a = self.b.ins().icmp(IntCC::Equal, name, rc);
            let b = self.b.ins().icmp(IntCC::Equal, hs, shape);
            let ok = self.b.ins().band(a, b);
            let site = self.b.ins().iadd_imm_s(e, kl.ic as i64);
            let next = if way == 0 {
                self.b.create_block()
            } else {
                miss
            };
            self.b.ins().brif(
                ok,
                hit,
                &[BlockArg::Value(site), BlockArg::Value(hd)],
                next,
                &[],
            );
            if way == 0 {
                self.b.switch_to_block(next);
            }
        }
        self.b.switch_to_block(hit);
        Some((r, entry, head))
    }

    /// The object at `ra`, of one of `kinds` in shaped mode, and its shape,
    /// or a jump to `miss`.
    fn shaped_receiver(&mut self, o: &ObjLayout, ra: V, kinds: u32, miss: Block) -> (ORef, V) {
        let w = self.word(ra);
        let is_obj = self.w_has_tag(w, L::TAG_OBJECT);
        self.guard(is_obj, miss);
        let r = self.handle_oref(o, w, None, miss, None, None, false);
        let shape = self.oref_shape(o, r, kinds);
        let shaped = self.b.ins().icmp_imm_s(IntCC::NotEqual, shape, -1);
        self.guard(shaped, miss);
        (r, shape)
    }

    /// The entries of the cache whose `Vec` is at offset `at` of the VM, or
    /// a jump to `miss` while it is empty (else it has all of them).
    fn cache_table(&mut self, o: &ObjLayout, at: usize, miss: Block) -> V {
        let vm = self.vm_addr();
        let len = self
            .b
            .ins()
            .load(types::I64, mem(), vm, at as i32 + o.vec_len);
        let filled = self.b.ins().icmp_imm_s(IntCC::NotEqual, len, 0);
        self.guard(filled, miss);
        self.b.ins().load(PTR, mem(), vm, at as i32 + o.vec_ptr)
    }

    /// Has the VM check a hit (`rt::h_verify_keyed`); a wrong one leaves
    /// the stub with the panic's exit code.
    fn verify_keyed(&mut self, ra: V, ka: V, v: V, has: bool) {
        let cc = self.b.func.dfg.signatures[self.sig_prop].call_conv;
        let mut s = cranelift_codegen::ir::Signature::new(cc);
        s.params
            .extend([PTR, PTR, PTR, types::I64, types::I64].map(AbiParam::new));
        s.returns.push(AbiParam::new(types::I64));
        let s = self.b.import_signature(s);
        let has = self.b.ins().iconst(types::I64, i64::from(has));
        let ctx = self.ctx();
        let r = self
            .call(s, self.helpers.verify_keyed, &[ctx, ra, ka, v, has])
            .expect("the check returns a value");
        let ok = self.b.ins().icmp_imm_s(IntCC::Equal, r, 1);
        let (go, bad) = (self.b.create_block(), self.cold_block());
        self.b.ins().brif(ok, go, &[], bad, &[]);
        self.b.switch_to_block(bad);
        self.ret(r);
        self.b.switch_to_block(go);
    }
}
