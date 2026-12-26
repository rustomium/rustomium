//! arm64: our own encoder and the [`Masm`] implementation
//! (design-template-baseline.md §6.7; owner's Q9: the encoder and its
//! byte tests from S2, execution at S4).
//!
//! Fixed registers: `x19` the frame's register 0, `x20` the
//! accumulator's address, `x21` the context block, `x22` the helper
//! table, `x23` the word `undefined`; `x29` / `x30` the frame record.
//! Scratch: `x0` ([`R::W0`], also a helper's result), `x9` ([`R::W1`]),
//! `x10` ([`R::W2`]), and `x16` / `x17` inside operations. `x18` is not
//! used. The frame is 64 bytes.
//!
//! Not done before S4 (see §6.7): the far form of conditional branches
//! for functions past ±1 MiB (emission fails with [`Error::Range`]
//! instead), branch-target identification, macOS's JIT write protection.

use super::masm::{Base, Cond, Error, F, IntOp, Label, Labels, Listing, Masm, R};
use crate::rt;

pub(crate) const X0: u32 = 0;
pub(crate) const X1: u32 = 1;
pub(crate) const X9: u32 = 9;
pub(crate) const X10: u32 = 10;
pub(crate) const X16: u32 = 16;
pub(crate) const X17: u32 = 17;
pub(crate) const X19: u32 = 19;
pub(crate) const X20: u32 = 20;
pub(crate) const X21: u32 = 21;
pub(crate) const X22: u32 = 22;
pub(crate) const X23: u32 = 23;
pub(crate) const FP: u32 = 29;
pub(crate) const LR: u32 = 30;
/// `sp` or `xzr`, by instruction.
pub(crate) const SP: u32 = 31;
pub(crate) const XZR: u32 = 31;

/// Condition codes.
pub(crate) mod cc {
    pub(crate) const EQ: u32 = 0;
    pub(crate) const NE: u32 = 1;
    pub(crate) const MI: u32 = 4;
    pub(crate) const VS: u32 = 6;
    pub(crate) const HI: u32 = 8;
    pub(crate) const LS: u32 = 9;
    pub(crate) const GE: u32 = 10;
    pub(crate) const LT: u32 = 11;
    pub(crate) const GT: u32 = 12;
    pub(crate) const LE: u32 = 13;
}

/// The encoder: one 32-bit word per instruction.
pub(crate) mod enc {
    use super::{SP, XZR};

    /// `ldr xt, [xn, #off]` (unsigned offset, a multiple of 8).
    pub(crate) fn ldr_uimm(t: u32, n: u32, off: u32) -> u32 {
        debug_assert!(off.is_multiple_of(8) && off / 8 < 4096);
        0xF940_0000 | ((off / 8) << 10) | (n << 5) | t
    }

    /// `ldur xt, [xn, #off]` (-256..=255).
    pub(crate) fn ldur(t: u32, n: u32, off: i32) -> u32 {
        0xF840_0000 | (((off as u32) & 0x1FF) << 12) | (n << 5) | t
    }

    /// `ldr xt, [xn, xm]`.
    pub(crate) fn ldr_reg(t: u32, n: u32, m: u32) -> u32 {
        0xF860_6800 | (m << 16) | (n << 5) | t
    }

    /// `str xt, [xn, #off]` (unsigned offset, a multiple of 8).
    pub(crate) fn str_uimm(t: u32, n: u32, off: u32) -> u32 {
        debug_assert!(off.is_multiple_of(8) && off / 8 < 4096);
        0xF900_0000 | ((off / 8) << 10) | (n << 5) | t
    }

    /// `stur xt, [xn, #off]` (-256..=255).
    pub(crate) fn stur(t: u32, n: u32, off: i32) -> u32 {
        0xF800_0000 | (((off as u32) & 0x1FF) << 12) | (n << 5) | t
    }

    /// `str xt, [xn, xm]`.
    pub(crate) fn str_reg(t: u32, n: u32, m: u32) -> u32 {
        0xF820_6800 | (m << 16) | (n << 5) | t
    }

    /// `ldrsw xt, [xn, xm, lsl #2]`.
    pub(crate) fn ldrsw_lsl2(t: u32, n: u32, m: u32) -> u32 {
        0xB8A0_7800 | (m << 16) | (n << 5) | t
    }

    /// `mov xd, xm` (`orr xd, xzr, xm`; not for `sp`).
    pub(crate) fn mov(d: u32, m: u32) -> u32 {
        0xAA00_03E0 | (m << 16) | d
    }

    /// `mov wd, wm` (zero-extends).
    pub(crate) fn mov32(d: u32, m: u32) -> u32 {
        0x2A00_03E0 | (m << 16) | d
    }

    /// `movz xd, #imm, lsl #(16 * hw)`.
    pub(crate) fn movz(d: u32, imm: u16, hw: u32) -> u32 {
        0xD280_0000 | (hw << 21) | (u32::from(imm) << 5) | d
    }

    /// `movk xd, #imm, lsl #(16 * hw)`.
    pub(crate) fn movk(d: u32, imm: u16, hw: u32) -> u32 {
        0xF280_0000 | (hw << 21) | (u32::from(imm) << 5) | d
    }

    /// `movn xd, #imm, lsl #(16 * hw)`.
    pub(crate) fn movn(d: u32, imm: u16, hw: u32) -> u32 {
        0x9280_0000 | (hw << 21) | (u32::from(imm) << 5) | d
    }

    /// `add xd, xn, #imm` (`sp` allowed as `d` and `n`).
    pub(crate) fn add_imm(d: u32, n: u32, imm: u32) -> u32 {
        debug_assert!(imm < 4096);
        0x9100_0000 | (imm << 10) | (n << 5) | d
    }

    /// `sub xd, xn, #imm`.
    pub(crate) fn sub_imm(d: u32, n: u32, imm: u32) -> u32 {
        debug_assert!(imm < 4096);
        0xD100_0000 | (imm << 10) | (n << 5) | d
    }

    /// `subs xd, xn, #imm`.
    pub(crate) fn subs_imm(d: u32, n: u32, imm: u32) -> u32 {
        debug_assert!(imm < 4096);
        0xF100_0000 | (imm << 10) | (n << 5) | d
    }

    /// `subs xd, xn, xm`.
    pub(crate) fn subs(d: u32, n: u32, m: u32) -> u32 {
        0xEB00_0000 | (m << 16) | (n << 5) | d
    }

    /// `cmp xn, #imm`.
    pub(crate) fn cmp_imm(n: u32, imm: u32) -> u32 {
        subs_imm(XZR, n, imm)
    }

    /// `cmn xn, #imm` (compares with `-imm`).
    pub(crate) fn cmn_imm(n: u32, imm: u32) -> u32 {
        debug_assert!(imm < 4096);
        0xB100_001F | (imm << 10) | (n << 5)
    }

    /// `cmp xn, xm`.
    pub(crate) fn cmp(n: u32, m: u32) -> u32 {
        subs(XZR, n, m)
    }

    /// `cmp wn, #imm`.
    pub(crate) fn cmp32_imm(n: u32, imm: u32) -> u32 {
        debug_assert!(imm < 4096);
        0x7100_001F | (imm << 10) | (n << 5)
    }

    /// `cmp wn, wm`.
    pub(crate) fn cmp32(n: u32, m: u32) -> u32 {
        0x6B00_001F | (m << 16) | (n << 5)
    }

    /// `tst xn, xn` / `tst wn, wn`.
    pub(crate) fn tst(n: u32, wide: bool) -> u32 {
        let base = if wide { 0xEA00_001F } else { 0x6A00_001F };
        base | (n << 16) | (n << 5)
    }

    /// `add xd, xn, xm`.
    pub(crate) fn add(d: u32, n: u32, m: u32) -> u32 {
        0x8B00_0000 | (m << 16) | (n << 5) | d
    }

    /// `orr xd, xn, xm`.
    pub(crate) fn orr(d: u32, n: u32, m: u32) -> u32 {
        0xAA00_0000 | (m << 16) | (n << 5) | d
    }

    /// Data-processing instruction `op` (a register form: `adds`
    /// 0x2B00_0000, `subs` 0x6B00_0000, `and` 0x0A00_0000, `orr`
    /// 0x2A00_0000, `eor` 0x4A00_0000, `lsl` 0x1AC0_2000, `lsr`
    /// 0x1AC0_2400, `asr` 0x1AC0_2800) `wd, wn, wm`.
    pub(crate) fn op32(op: u32, d: u32, n: u32, m: u32) -> u32 {
        op | (m << 16) | (n << 5) | d
    }

    /// `orr xd, xn, xm, lsl #s`.
    pub(crate) fn orr_lsl(d: u32, n: u32, m: u32, s: u32) -> u32 {
        orr(d, n, m) | (s << 10)
    }

    /// `fmov dd, xn`.
    pub(crate) fn fmov_dx(d: u32, n: u32) -> u32 {
        0x9E67_0000 | (n << 5) | d
    }

    /// `scvtf dd, wn`.
    pub(crate) fn scvtf_dw(d: u32, n: u32) -> u32 {
        0x1E62_0000 | (n << 5) | d
    }

    /// `fcmp dn, dm`.
    pub(crate) fn fcmp(n: u32, m: u32) -> u32 {
        0x1E60_2000 | (m << 16) | (n << 5)
    }

    /// `cset xd, c`.
    pub(crate) fn cset(d: u32, c: u32) -> u32 {
        0x9A9F_07E0 | ((c ^ 1) << 12) | d
    }

    /// `lsr xd, xn, #s` (`ubfm xd, xn, #s, #63`).
    pub(crate) fn lsr_imm(d: u32, n: u32, s: u32) -> u32 {
        0xD340_FC00 | (s << 16) | (n << 5) | d
    }

    /// `b` by `off` bytes; `None` out of range.
    pub(crate) fn b(off: i64) -> Option<u32> {
        let w = off / 4;
        (off % 4 == 0 && (-(1 << 25)..(1 << 25)).contains(&w))
            .then_some(0x1400_0000 | (w as u32 & 0x03FF_FFFF))
    }

    /// `b.cond` by `off` bytes; `None` out of range (±1 MiB).
    pub(crate) fn b_cond(c: u32, off: i64) -> Option<u32> {
        let w = off / 4;
        (off % 4 == 0 && (-(1 << 18)..(1 << 18)).contains(&w))
            .then_some(0x5400_0000 | ((w as u32 & 0x7FFFF) << 5) | c)
    }

    /// `adr xd, off`; `None` out of range.
    pub(crate) fn adr(d: u32, off: i64) -> Option<u32> {
        ((-(1 << 20))..(1 << 20)).contains(&off).then(|| {
            let o = off as u32;
            0x1000_0000 | ((o & 3) << 29) | (((o >> 2) & 0x7FFFF) << 5) | d
        })
    }

    /// `blr xn`.
    pub(crate) fn blr(n: u32) -> u32 {
        0xD63F_0000 | (n << 5)
    }

    /// `br xn`.
    pub(crate) fn br(n: u32) -> u32 {
        0xD61F_0000 | (n << 5)
    }

    pub(crate) fn ret() -> u32 {
        0xD65F_03C0
    }

    /// `stp xa, xb, [sp, #off]!` (pre-index).
    pub(crate) fn stp_pre(a: u32, b2: u32, off: i32) -> u32 {
        0xA980_0000 | ((((off / 8) as u32) & 0x7F) << 15) | (b2 << 10) | (SP << 5) | a
    }

    /// `ldp xa, xb, [sp], #off` (post-index).
    pub(crate) fn ldp_post(a: u32, b2: u32, off: i32) -> u32 {
        0xA8C0_0000 | ((((off / 8) as u32) & 0x7F) << 15) | (b2 << 10) | (SP << 5) | a
    }

    /// `stp xa, xb, [sp, #off]`.
    pub(crate) fn stp(a: u32, b2: u32, off: i32) -> u32 {
        0xA900_0000 | ((((off / 8) as u32) & 0x7F) << 15) | (b2 << 10) | (SP << 5) | a
    }

    /// `ldp xa, xb, [sp, #off]`.
    pub(crate) fn ldp(a: u32, b2: u32, off: i32) -> u32 {
        0xA940_0000 | ((((off / 8) as u32) & 0x7F) << 15) | (b2 << 10) | (SP << 5) | a
    }
}

/// How a branch's word is completed at [`A64::finish`].
#[derive(Debug, Clone, Copy)]
enum Fix {
    B,
    BCond(u32),
    Adr(u32),
}

/// The arm64 [`Masm`].
pub(crate) struct A64 {
    words: Vec<u32>,
    labels: Labels,
    fixups: Vec<(usize, Label, Fix)>,
    /// `(entry word, table start in bytes, label)`.
    table_fixups: Vec<(usize, usize, Label)>,
    list: Listing,
    /// The call being set up is a stub call ([`Masm::begin_call`]).
    stub_call: bool,
}

/// Frame size and the slots (from `sp`) of the fixed registers a stub call
/// clobbers that cannot be reloaded from the context block.
const FRAME: i32 = 96;
const SLOT_CTX: i32 = 64;
const SLOT_TABLE: i32 = 72;

fn reg(r: R) -> u32 {
    match r {
        R::W0 => X0,
        R::W1 => X9,
        R::W2 => X10,
    }
}

fn freg(f: F) -> u32 {
    match f {
        F::F0 => 0,
        F::F1 => 1,
    }
}

fn base(b: Base) -> u32 {
    match b {
        Base::Regs => X19,
        Base::Acc => X20,
        Base::Ctx => X21,
        Base::R(r) => reg(r),
    }
}

fn cond(c: Cond) -> u32 {
    match c {
        Cond::Eq => cc::EQ,
        Cond::Ne => cc::NE,
        Cond::Le => cc::LE,
        Cond::Lt => cc::LT,
        Cond::Gt => cc::GT,
        Cond::Ge => cc::GE,
        Cond::Overflow => cc::VS,
        Cond::BelowEq => cc::LS,
        Cond::Above => cc::HI,
    }
}

impl A64 {
    pub(crate) fn new(listing: bool, capacity: usize) -> A64 {
        A64 {
            words: Vec::with_capacity(capacity / 4),
            labels: Labels::default(),
            fixups: Vec::new(),
            table_fixups: Vec::new(),
            list: Listing {
                on: listing,
                text: String::new(),
            },
            stub_call: false,
        }
    }

    fn w(&mut self, x: u32) {
        self.words.push(x);
    }

    fn note(&mut self, f: impl FnOnce() -> String) {
        let off = self.words.len() * 4;
        self.list.line(off, f);
    }

    /// `d = v` in one to four instructions.
    fn imm(&mut self, d: u32, v: u64) {
        let halves = [
            v as u16,
            (v >> 16) as u16,
            (v >> 32) as u16,
            (v >> 48) as u16,
        ];
        let ones = halves.iter().filter(|&&h| h == 0xFFFF).count();
        let zeros = halves.iter().filter(|&&h| h == 0).count();
        if ones > zeros {
            // movn, then movk for the halves that are not all ones.
            let first = halves.iter().position(|&h| h != 0xFFFF).unwrap_or(0);
            self.w(enc::movn(d, !halves[first], first as u32));
            for (i, &h) in halves.iter().enumerate() {
                if i != first && h != 0xFFFF {
                    self.w(enc::movk(d, h, i as u32));
                }
            }
        } else {
            let first = halves.iter().position(|&h| h != 0).unwrap_or(0);
            self.w(enc::movz(d, halves[first], first as u32));
            for (i, &h) in halves.iter().enumerate() {
                if i != first && h != 0 {
                    self.w(enc::movk(d, h, i as u32));
                }
            }
        }
    }

    /// `t = [n + off]` or `[n + off] = t`.
    fn mem(&mut self, store: bool, t: u32, n: u32, off: i32) {
        if off >= 0 && off % 8 == 0 && off / 8 < 4096 {
            let o = off as u32;
            self.w(if store {
                enc::str_uimm(t, n, o)
            } else {
                enc::ldr_uimm(t, n, o)
            });
        } else if (-256..256).contains(&off) {
            self.w(if store {
                enc::stur(t, n, off)
            } else {
                enc::ldur(t, n, off)
            });
        } else {
            self.imm(X16, off as i64 as u64);
            self.w(if store {
                enc::str_reg(t, n, X16)
            } else {
                enc::ldr_reg(t, n, X16)
            });
        }
    }

    fn branch(&mut self, f: Fix, l: Label) {
        self.fixups.push((self.words.len(), l, f));
        self.w(0);
    }

    fn arg_reg(i: usize) -> u32 {
        assert!(i < 8, "arm64 passes eight arguments in registers");
        i as u32
    }

    /// `cmp n, #v` for any `v` (through `x17`).
    fn cmp_any(&mut self, n: u32, v: i64) {
        if (0..4096).contains(&v) {
            self.w(enc::cmp_imm(n, v as u32));
        } else if (-4095..0).contains(&v) {
            self.w(enc::cmn_imm(n, (-v) as u32));
        } else {
            self.imm(X17, v as u64);
            self.w(enc::cmp(n, X17));
        }
    }
}

impl Masm for A64 {
    fn new_label(&mut self) -> Label {
        self.labels.new_label()
    }

    fn bind(&mut self, l: Label) {
        let off = self.words.len() * 4;
        self.labels.bind(l, off);
        self.note(|| format!("L{}:", l.0));
    }

    fn prologue(&mut self, table: u64) {
        self.note(|| format!("prologue (table {table:#x})"));
        self.w(enc::stp_pre(FP, LR, -FRAME));
        self.w(enc::add_imm(FP, SP, 0));
        self.w(enc::stp(X19, X20, 16));
        self.w(enc::stp(X21, X22, 32));
        self.w(enc::stp(X23, XZR, 48));
        self.w(enc::mov(X21, X0));
        self.w(enc::mov32(X10, X1));
        self.mem(false, X19, X21, rt::OFF_REGS);
        self.mem(false, X20, X21, rt::OFF_ACC);
        self.imm(X22, table);
        self.imm(X23, oxide_js_vm::value::raw_layout::UNDEFINED);
        self.w(enc::str_uimm(X21, SP, SLOT_CTX as u32));
        self.w(enc::stp(X22, X23, SLOT_TABLE));
    }

    fn epilogue(&mut self) {
        self.note(|| "epilogue".into());
        self.w(enc::ldp(X23, XZR, 48));
        self.w(enc::ldp(X21, X22, 32));
        self.w(enc::ldp(X19, X20, 16));
        self.w(enc::ldp_post(FP, LR, FRAME));
        self.w(enc::ret());
    }

    fn dispatch(&mut self, n: u32, table: Label, bad: Label) {
        self.note(|| format!("dispatch {n}"));
        if n < 4096 {
            self.w(enc::cmp32_imm(X10, n));
        } else {
            self.imm(X17, u64::from(n));
            self.w(enc::cmp32(X10, X17));
        }
        self.branch(Fix::BCond(cc::HI), bad);
        self.branch(Fix::Adr(X16), table);
        self.w(enc::ldrsw_lsl2(X17, X16, X10));
        self.w(enc::add(X16, X16, X17));
        self.w(enc::br(X16));
    }

    fn dispatch_table(&mut self, table: Label, entries: &[Label]) {
        let start = self.words.len() * 4;
        self.labels.bind(table, start);
        self.note(|| format!("table L{} ({} entries)", table.0, entries.len()));
        for &l in entries {
            self.table_fixups.push((self.words.len(), start, l));
            self.w(0);
        }
    }

    fn load(&mut self, dst: R, b: Base, disp: i32) {
        self.note(|| format!("load {dst:?}, [{b:?} + {disp}]"));
        self.mem(false, reg(dst), base(b), disp);
    }

    fn store(&mut self, b: Base, disp: i32, src: R) {
        self.note(|| format!("store [{b:?} + {disp}], {src:?}"));
        self.mem(true, reg(src), base(b), disp);
    }

    fn store_undef(&mut self, b: Base, disp: i32) {
        self.note(|| format!("store [{b:?} + {disp}], undefined"));
        self.mem(true, X23, base(b), disp);
    }

    fn mov_imm(&mut self, dst: R, v: u64) {
        self.note(|| format!("mov {dst:?}, {v:#x}"));
        self.imm(reg(dst), v);
    }

    fn mov32(&mut self, dst: R, src: R) {
        self.note(|| format!("mov32 {dst:?}, {src:?}"));
        self.w(enc::mov32(reg(dst), reg(src)));
    }

    fn undef_plus(&mut self, dst: R, k: i32) {
        self.note(|| format!("{dst:?} = undefined + {k}"));
        debug_assert!((0..4096).contains(&k));
        self.w(enc::add_imm(reg(dst), X23, k as u32));
    }

    fn shr(&mut self, a: R, n: u8) {
        self.note(|| format!("lsr {a:?}, {n}"));
        self.w(enc::lsr_imm(reg(a), reg(a), u32::from(n)));
    }

    fn or_imm(&mut self, a: R, v: u8) {
        self.note(|| format!("orr {a:?}, {v}"));
        self.w(enc::movz(X16, u16::from(v), 0));
        self.w(enc::orr(reg(a), reg(a), X16));
    }

    fn tag(&mut self, dst: R, src: R) {
        self.note(|| format!("{dst:?} = {src:?} >> 48"));
        self.w(enc::lsr_imm(reg(dst), reg(src), 48));
    }

    fn with_tag(&mut self, a: R, t: R) {
        self.note(|| format!("{a:?} |= {t:?} << 48"));
        self.w(enc::orr_lsl(reg(a), reg(a), reg(t), 48));
    }

    fn int_op(&mut self, op: IntOp, a: R, b: R) {
        self.note(|| format!("{op:?}32 {a:?}, {b:?}"));
        let word = match op {
            IntOp::Add => 0x2B00_0000,
            IntOp::Sub => 0x6B00_0000,
            IntOp::And => 0x0A00_0000,
            IntOp::Or => 0x2A00_0000,
            IntOp::Xor => 0x4A00_0000,
            IntOp::Shl => 0x1AC0_2000,
            IntOp::Shr => 0x1AC0_2400,
            IntOp::Sar => 0x1AC0_2800,
        };
        self.w(enc::op32(word, reg(a), reg(a), reg(b)));
    }

    fn cmp32(&mut self, a: R, b: R) {
        self.note(|| format!("cmp32 {a:?}, {b:?}"));
        self.w(enc::cmp32(reg(a), reg(b)));
    }

    fn cmp32_imm(&mut self, a: R, v: i32) {
        self.note(|| format!("cmp32 {a:?}, {v}"));
        if (0..4096).contains(&v) {
            self.w(enc::cmp32_imm(reg(a), v as u32));
        } else {
            self.imm(X17, u64::from(v as u32));
            self.w(enc::cmp32(reg(a), X17));
        }
    }

    fn f_bits(&mut self, dst: F, src: R) {
        self.note(|| format!("{dst:?} = bits {src:?}"));
        self.w(enc::fmov_dx(freg(dst), reg(src)));
    }

    fn f_int(&mut self, dst: F, src: R) {
        self.note(|| format!("{dst:?} = int {src:?}"));
        self.w(enc::scvtf_dw(freg(dst), reg(src)));
    }

    fn f_jump(&mut self, c: Cond, a: F, b: F, l: Label) {
        self.note(|| format!("jump L{} if {a:?} {c:?} {b:?}", l.0));
        // An unordered result sets C and V: `mi` and `ls` are the orders
        // below that are false for it.
        let cc = match c {
            Cond::Eq => cc::EQ,
            Cond::Lt => cc::MI,
            Cond::Le => cc::LS,
            Cond::Gt => cc::GT,
            Cond::Ge => cc::GE,
            _ => unreachable!("not a comparison of doubles"),
        };
        self.w(enc::fcmp(freg(a), freg(b)));
        self.branch(Fix::BCond(cc), l);
    }

    fn bool_word(&mut self, dst: R, c: Cond) {
        self.note(|| format!("{dst:?} = bool {c:?}"));
        let d = reg(dst);
        self.w(enc::cset(d, cond(c)));
        self.w(enc::add(d, d, X23));
        self.w(enc::add_imm(d, d, 2));
    }

    fn cmp(&mut self, a: R, b: R) {
        self.note(|| format!("cmp {a:?}, {b:?}"));
        self.w(enc::cmp(reg(a), reg(b)));
    }

    fn cmp_imm(&mut self, a: R, v: i32) {
        self.note(|| format!("cmp {a:?}, {v}"));
        self.cmp_any(reg(a), i64::from(v));
    }

    fn cmp_undef(&mut self, a: R) {
        self.note(|| format!("cmp {a:?}, undefined"));
        self.w(enc::cmp(reg(a), X23));
    }

    fn test(&mut self, a: R, wide: bool) {
        self.note(|| format!("tst {a:?}"));
        self.w(enc::tst(reg(a), wide));
    }

    fn sub_mem(&mut self, b: Base, disp: i32, v: u32) {
        self.note(|| format!("sub [{b:?} + {disp}], {v}"));
        let n = base(b);
        self.mem(false, X17, n, disp);
        if v < 4096 {
            self.w(enc::subs_imm(X17, X17, v));
        } else {
            self.imm(X16, u64::from(v));
            self.w(enc::subs(X17, X17, X16));
        }
        // The store does not change the flags.
        self.mem(true, X17, n, disp);
    }

    fn jump(&mut self, l: Label) {
        self.note(|| format!("b L{}", l.0));
        self.branch(Fix::B, l);
    }

    fn jump_if(&mut self, c: Cond, l: Label) {
        self.note(|| format!("b.{c:?} L{}", l.0));
        self.branch(Fix::BCond(cond(c)), l);
    }

    fn arg_ctx(&mut self, i: usize) {
        self.w(enc::mov(Self::arg_reg(i), X21));
    }

    fn arg_imm(&mut self, i: usize, v: u64) {
        self.imm(Self::arg_reg(i), v);
    }

    fn arg_reg_addr(&mut self, i: usize, disp: i32) {
        let r = Self::arg_reg(i);
        if (0..4096).contains(&disp) {
            self.w(enc::add_imm(r, X19, disp as u32));
        } else {
            self.imm(X17, disp as i64 as u64);
            self.w(enc::add(r, X19, X17));
        }
    }

    fn begin_call(&mut self, stub: bool) {
        // The stubs' arguments are AAPCS64's on arm64 too. They may also
        // write x24-x27 and the vector registers, callee-saved for the
        // entry's caller: the prologue must save those before the
        // template baseline runs on arm64 (it is x86-64 only for now).
        self.stub_call = stub;
    }

    fn call_table(&mut self, entry: u32) {
        self.note(|| format!("call table[{entry}]"));
        self.mem(false, X16, X22, (entry * 8) as i32);
        self.w(enc::blr(X16));
        if std::mem::take(&mut self.stub_call) {
            self.w(enc::ldr_uimm(X21, SP, SLOT_CTX as u32));
            self.w(enc::ldp(X22, X23, SLOT_TABLE));
            self.mem(false, X20, X21, rt::OFF_ACC);
            self.mem(false, X19, X21, rt::OFF_REGS);
        }
    }

    fn call_entry(&mut self, b: R, disp: i32, pc: u32) {
        self.note(|| format!("call [{b:?} + {disp}] (ctx, {pc})"));
        self.mem(false, X16, reg(b), disp);
        self.arg_ctx(0);
        self.arg_imm(1, u64::from(pc));
        self.w(enc::blr(X16));
    }

    fn reload_regs(&mut self) {
        self.mem(false, X19, X21, rt::OFF_REGS);
    }

    fn comment(&mut self, text: &dyn Fn() -> String) {
        self.list.comment(text);
    }

    fn finish(mut self) -> Result<(Vec<u8>, Option<String>), Error> {
        for &(at, l, f) in &self.fixups {
            let t = self.labels.get(l).ok_or(Error::Unbound)?;
            let off = t as i64 - (at * 4) as i64;
            self.words[at] = match f {
                Fix::B => enc::b(off),
                Fix::BCond(c) => enc::b_cond(c, off),
                Fix::Adr(d) => enc::adr(d, off),
            }
            .ok_or(Error::Range)?;
        }
        for &(at, start, l) in &self.table_fixups {
            let t = self.labels.get(l).ok_or(Error::Unbound)?;
            self.words[at] = (t as i64 - start as i64) as i32 as u32;
        }
        let bytes = self.words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let listing = self.list.on.then_some(self.list.text);
        Ok((bytes, listing))
    }
}
