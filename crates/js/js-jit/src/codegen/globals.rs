//! Inline caches for global variables (`LdaGlobal` / `StaGlobal`) and
//! closure variables (`LdaEnv` / `StaEnv`).
//!
//! Global sites (see `oxide_js_vm::ic`) are checked and read in machine
//! code for the kind the site had when the code was compiled (the kind is
//! re-checked at run time; another kind takes the fast helper, then the
//! VM):
//!
//! * a global lexical binding (`let`/`const`/`class`): the realm's binding
//!   vector, index from the site, a TDZ check (stores: not `const`);
//! * a property of the global object in shaped mode: shape and lexical
//!   binding count guards, then the slot;
//! * a property of the global object in dictionary mode (the common case
//!   for scripts with many global `var`s and functions): lexical binding
//!   count and dictionary epoch guards (the epoch changes whenever a
//!   cached entry could become stale), then the entry's slot (stores: a
//!   writable data entry).
//!
//! The site's realm must be the realm of the running frame. Stores into
//! the global object apply the GC write barrier check (the barrier itself
//! is left to the slower tiers).
//!
//! Closure variables walk the environment chain from the frame's
//! environment by the instruction's depth, checking every handle, and
//! read or write the slot of the declarative record (module records with
//! imports are left to the VM).

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{Block, InstBuilder, Value as V, types};
use oxide_js_vm::ic::kind;
use oxide_js_vm::jit::{CELL_ENV, CELL_OBJECT, ENV_DECL, NAMED_DICT, SLOT_DATA};
use oxide_js_vm::value::raw_layout as L;

use super::{PTR, Tx, mem};
use crate::rt::{self, IcLayout, ObjLayout};

fn off(x: usize) -> i32 {
    i32::try_from(x).expect("layout offsets are small")
}

impl Tx<'_, '_> {
    /// The address of a field of the running frame's record, at `field`
    /// within the record (the context block points at its `this`).
    pub(super) fn frame_field(&mut self, o: &ObjLayout, field: usize) -> V {
        let this = self.ctx_load(PTR, rt::OFF_THIS);
        self.b
            .ins()
            .iadd_imm_s(this, field as i64 - o.f.frame_this as i64)
    }

    /// `LdaGlobal` / `StaGlobal` inline for the site's kind at compile
    /// time; on any miss continues in a new block (the caller emits the
    /// slower tiers there). Returns false if nothing was emitted.
    pub(super) fn global_inline(&mut self, pc: usize, ic: u32, store: bool) -> bool {
        let (Some(o), Some(site_addr)) = (self.obj, self.code.ic_addr(ic)) else {
            return false;
        };
        let Some(icl) = o.ic else {
            return false;
        };
        let k = self.code.ic_kind(ic);
        if !matches!(
            k,
            kind::GLOBAL_LEX | kind::GLOBAL_SHAPED | kind::GLOBAL_DICT
        ) {
            return false;
        }
        let miss = self.cold_block();
        let site = self.b.ins().iconst(PTR, site_addr);
        let va = self.global_slot(&o, &icl, site, k, store, miss);
        let acc = self.acc_addr();
        // Lexical bindings and properties of the global object are raw
        // storage (lexical bindings live in the realm, which every
        // collection traces: no write barrier).
        if store {
            self.copy_raw_out(va, acc);
        } else {
            self.copy(acc, va);
        }
        self.next(pc);
        self.b.switch_to_block(miss);
        true
    }

    /// The address of the value of the global the site (of kind `k`)
    /// caches, or a jump to `miss`.
    pub(crate) fn global_slot(
        &mut self,
        o: &ObjLayout,
        icl: &IcLayout,
        site: V,
        k: u8,
        store: bool,
        miss: Block,
    ) -> V {
        let il = &icl.l;
        let head = self.b.ins().load(types::I64, mem(), site, 0);
        let hk = self.b.ins().ushr_imm_s(head, 32);
        let hk = self.b.ins().band_imm_s(hk, 0xff);
        let c1 = self.b.ins().icmp_imm_s(IntCC::Equal, hk, i64::from(k));
        let srealm = self.b.ins().load(types::I64, mem(), site, 8);
        let fr = self.frame_field(o, o.f.frame_realm);
        let realm = self.b.ins().load(types::I32, mem(), fr, 0);
        let realm = self.b.ins().uextend(types::I64, realm);
        let c2 = self.b.ins().icmp(IntCC::Equal, srealm, realm);
        let vm = self.vm_addr();
        let nrealms = self
            .b
            .ins()
            .load(types::I64, mem(), vm, off(il.realms) + o.vec_len);
        let c3 = self.b.ins().icmp(IntCC::UnsignedLessThan, realm, nrealms);
        let a = self.b.ins().band(c1, c2);
        let ok = self.b.ins().band(a, c3);
        self.guard(ok, miss);
        let rptr = self
            .b
            .ins()
            .load(PTR, mem(), vm, off(il.realms) + o.vec_ptr);
        let roff = self.b.ins().imul_imm_s(realm, il.realm_size as i64);
        let r = self.b.ins().iadd(rptr, roff);
        let i = self.b.ins().load(types::I64, mem(), site, 16);
        let lex = self.b.ins().iadd_imm_s(r, il.realm_lex as i64);
        let lex_len = self.b.ins().load(types::I64, mem(), lex, o.vec_len);
        if k == kind::GLOBAL_LEX {
            let inb = self.b.ins().icmp(IntCC::UnsignedLessThan, i, lex_len);
            self.guard(inb, miss);
            let lptr = self.b.ins().load(PTR, mem(), lex, o.vec_ptr);
            let boff = self.b.ins().imul_imm_s(i, il.lex_size as i64);
            let b = self.b.ins().iadd(lptr, boff);
            let v = self.b.ins().iadd_imm_s(b, il.lex_value as i64);
            let t = self.word(v);
            let mut ok = self.b.ins().icmp_imm_s(IntCC::NotEqual, t, L::EMPTY as i64);
            if store {
                let c = self.b.ins().uload8(types::I32, mem(), b, off(il.lex_const));
                let var = self.b.ins().icmp_imm_s(IntCC::Equal, c, 0);
                ok = self.b.ins().band(ok, var);
            }
            self.guard(ok, miss);
            return v;
        }
        // A property of the global object: no lexical binding added since.
        let want = self.b.ins().load(types::I64, mem(), site, 32);
        let same = self.b.ins().icmp(IntCC::Equal, lex_len, want);
        self.guard(same, miss);
        let gi = self
            .b
            .ins()
            .load(types::I32, mem(), r, off(il.realm_global));
        let gg = self
            .b
            .ins()
            .load(types::I32, mem(), r, off(il.realm_global) + 4);
        let acc = store.then(|| self.acc_addr());
        let go = self.cell_at(o, gi, gg, CELL_OBJECT, o.l.object, miss, acc);
        let w3 = self.b.ins().load(types::I64, mem(), site, 24);
        let w3 = self.b.ins().ireduce(types::I32, w3);
        if k == kind::GLOBAL_SHAPED {
            let ok = self.has_shape(o, go, w3);
            self.guard(ok, miss);
            return self.data_slot_addr(o, go, i, miss);
        }
        let ntag = self.b.ins().uload8(types::I32, mem(), go, off(o.l.named));
        let dict = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, ntag, i64::from(NAMED_DICT));
        self.guard(dict, miss);
        let dp = self.b.ins().load(PTR, mem(), go, off(o.l.named) + 8);
        let epoch = self.b.ins().load(types::I32, mem(), dp, off(il.dict_epoch));
        let c1 = self.b.ins().icmp(IntCC::Equal, epoch, w3);
        let entries = self.b.ins().iadd_imm_s(dp, il.dict_entries as i64);
        let n = self.b.ins().load(types::I64, mem(), entries, o.vec_len);
        let c2 = self.b.ins().icmp(IntCC::UnsignedLessThan, i, n);
        let ok = self.b.ins().band(c1, c2);
        self.guard(ok, miss);
        let eptr = self.b.ins().load(PTR, mem(), entries, o.vec_ptr);
        let eoff = self.b.ins().imul_imm_s(i, il.dict_entry as i64);
        let e = self.b.ins().iadd(eptr, eoff);
        let st = self.b.ins().uload8(types::I32, mem(), e, off(il.dict_slot));
        let mut ok = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, st, i64::from(SLOT_DATA));
        if store {
            let a = self
                .b
                .ins()
                .uload8(types::I32, mem(), e, off(il.dict_attrs));
            let w = self
                .b
                .ins()
                .band_imm_s(a, i64::from(oxide_js_vm::shape::attrs::WRITABLE));
            let w = self.b.ins().icmp_imm_s(IntCC::NotEqual, w, 0);
            ok = self.b.ins().band(ok, w);
        }
        self.guard(ok, miss);
        self.b
            .ins()
            .iadd_imm_s(e, (il.dict_slot + o.l.slot_value) as i64)
    }

    /// `LdaEnv` / `StaEnv` inline. Returns false if nothing was emitted;
    /// otherwise continues in a new block on a miss (the caller emits the
    /// helper call there).
    pub(super) fn env_inline(&mut self, pc: usize, depth: u32, slot: u32, store: bool) -> bool {
        let Some(o) = self.obj else {
            return false;
        };
        let Some(icl) = o.ic else {
            return false;
        };
        if depth > 8 {
            return false;
        }
        let il = icl.l;
        let miss = self.cold_block();
        let ep = self.frame_field(&o, o.f.frame_env);
        let mut index = self.b.ins().load(types::I32, mem(), ep, 0);
        let mut generation = self.b.ins().load(types::I32, mem(), ep, 4);
        let acc = self.acc_addr();
        let mut e = None;
        for d in 0..=depth {
            let stored = (store && d == depth).then_some(acc);
            let cur = self.cell_at(&o, index, generation, CELL_ENV, il.env, miss, stored);
            if d == depth {
                e = Some(cur);
                break;
            }
            let p = self.b.ins().iadd_imm_s(cur, il.env_parent as i64);
            let t = self.b.ins().uload8(types::I32, mem(), p, o.opt_tag);
            let some = self
                .b
                .ins()
                .icmp_imm_s(IntCC::Equal, t, i64::from(o.opt_some));
            self.guard(some, miss);
            index = self.b.ins().load(types::I32, mem(), p, o.opt_index);
            generation = self.b.ins().load(types::I32, mem(), p, o.opt_generation);
        }
        let e = e.expect("the loop sets the environment");
        let k = self.b.ins().iadd_imm_s(e, il.env_kind as i64);
        let t = self.b.ins().uload8(types::I32, mem(), k, 0);
        let decl = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, t, i64::from(ENV_DECL));
        let imports = self
            .b
            .ins()
            .load(types::I64, mem(), k, off(il.env_imports) + o.vec_len);
        let none = self.b.ins().icmp_imm_s(IntCC::Equal, imports, 0);
        let slots = self.b.ins().iadd_imm_s(k, il.env_slots as i64);
        let n = self.b.ins().load(types::I64, mem(), slots, o.vec_len);
        // A stub's slot is its parameter (see `Driver::Stub`).
        let dyn_slot = match &self.drv {
            super::Driver::Stub(c) => Some(c.b),
            _ => None,
        };
        let dyn_slot = dyn_slot.map(|v| self.b.ins().uextend(types::I64, v));
        let inb = match dyn_slot {
            Some(sv) => self.b.ins().icmp(IntCC::UnsignedGreaterThan, n, sv),
            None => self
                .b
                .ins()
                .icmp_imm_s(IntCC::UnsignedGreaterThan, n, i64::from(slot)),
        };
        let a = self.b.ins().band(decl, none);
        let ok = self.b.ins().band(a, inb);
        self.guard(ok, miss);
        let sptr = self.b.ins().load(PTR, mem(), slots, o.vec_ptr);
        let va = match dyn_slot {
            Some(sv) => {
                let off = self.b.ins().ishl_imm_s(sv, 3);
                self.b.ins().iadd(sptr, off)
            }
            None => self
                .b
                .ins()
                .iadd_imm_s(sptr, i64::from(slot) * L::SIZE as i64),
        };
        let acc = self.acc_addr();
        // Environment slots are raw storage.
        if store {
            self.copy_raw_out(va, acc);
        } else {
            self.copy(acc, va);
        }
        self.next(pc);
        self.b.switch_to_block(miss);
        true
    }
}
