//! x86-64: our own encoder (owner's Q2; `cranelift-assembler-x64` is
//! only the test oracle) and the [`Masm`] implementation for the System V
//! and Windows calling conventions (design-template-baseline.md §6.1).
//!
//! Fixed registers: `rbx` the frame's register 0, `r14` the accumulator's
//! address, `r15` the context block, `r12` the helper table, `r13` the
//! word `undefined`, `rbp` the frame pointer. Scratch: `rax` ([`R::W0`]),
//! `rcx` ([`R::W1`]), `rdx` ([`R::W2`]), and `r10` / `r11` inside
//! operations. The frame is 96 bytes including the return address on both
//! conventions (`rsp` 16-byte aligned at every call; Windows' shadow space
//! and fifth argument slot included).

use super::masm::{Base, Cond, Error, F, IntOp, Label, Labels, Listing, Masm, R};
use crate::rt;

pub(crate) const RAX: u8 = 0;
pub(crate) const RCX: u8 = 1;
pub(crate) const RDX: u8 = 2;
pub(crate) const RBX: u8 = 3;
pub(crate) const RSP: u8 = 4;
pub(crate) const RBP: u8 = 5;
pub(crate) const RSI: u8 = 6;
pub(crate) const RDI: u8 = 7;
pub(crate) const R8: u8 = 8;
pub(crate) const R9: u8 = 9;
pub(crate) const R11: u8 = 11;
pub(crate) const R12: u8 = 12;
pub(crate) const R13: u8 = 13;
pub(crate) const R14: u8 = 14;
pub(crate) const R15: u8 = 15;

/// Condition codes (the low nibble of `jcc`).
pub(crate) mod cc {
    pub(crate) const O: u8 = 0x0;
    pub(crate) const AE: u8 = 0x3;
    pub(crate) const E: u8 = 0x4;
    pub(crate) const NE: u8 = 0x5;
    pub(crate) const BE: u8 = 0x6;
    pub(crate) const A: u8 = 0x7;
    pub(crate) const L: u8 = 0xC;
    pub(crate) const GE: u8 = 0xD;
    pub(crate) const P: u8 = 0xA;
    pub(crate) const LE: u8 = 0xE;
    pub(crate) const G: u8 = 0xF;
}

/// A memory operand: `[base + index * 2^scale + disp]` or `[rip + disp]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mem {
    Base(u8, i32),
    Index(u8, u8, u8, i32),
    /// `disp` is filled by a fixup.
    Rip,
}

/// The encoder: pure functions appending bytes to `out`.
pub(crate) struct Enc {
    pub(crate) out: Vec<u8>,
}

fn rex(w: bool, r: u8, x: u8, b: u8) -> u8 {
    0x40 | (u8::from(w) << 3) | ((r >> 3) << 2) | ((x >> 3) << 1) | (b >> 3)
}

impl Enc {
    pub(crate) fn new() -> Enc {
        Enc { out: Vec::new() }
    }

    fn b(&mut self, x: u8) {
        self.out.push(x);
    }

    fn d32(&mut self, x: i32) {
        self.out.extend_from_slice(&x.to_le_bytes());
    }

    /// The REX prefix of an instruction with `reg` and memory or register
    /// operand `m`, if one is needed.
    fn rex_m(&mut self, w: bool, reg: u8, m: Mem) {
        let (x, b) = match m {
            Mem::Base(b, _) => (0, b),
            Mem::Index(b, i, _, _) => (i, b),
            Mem::Rip => (0, 0),
        };
        if w || reg >= 8 || x >= 8 || b >= 8 {
            self.b(rex(w, reg, x, b));
        }
    }

    fn rex_rr(&mut self, w: bool, reg: u8, rm: u8, byte_regs: bool) {
        if w || reg >= 8 || rm >= 8 || byte_regs {
            self.b(rex(w, reg, 0, rm));
        }
    }

    /// ModRM (and SIB, displacement) for `reg` and memory operand `m`;
    /// returns the offset of a RIP-relative displacement.
    fn modrm_m(&mut self, reg: u8, m: Mem) -> Option<usize> {
        let r = (reg & 7) << 3;
        match m {
            Mem::Rip => {
                self.b(r | 0b101);
                let at = self.out.len();
                self.d32(0);
                Some(at)
            }
            Mem::Base(base, disp) => {
                let lo = base & 7;
                let md = if disp == 0 && lo != RBP {
                    0
                } else if i8::try_from(disp).is_ok() {
                    1
                } else {
                    2
                };
                if lo == RSP {
                    self.b((md << 6) | r | 0b100);
                    self.b(0x24);
                } else {
                    self.b((md << 6) | r | lo);
                }
                self.disp(md, disp);
                None
            }
            Mem::Index(base, index, scale, disp) => {
                debug_assert!(index != RSP, "rsp is not an index");
                let lo = base & 7;
                let md = if disp == 0 && lo != RBP {
                    0
                } else if i8::try_from(disp).is_ok() {
                    1
                } else {
                    2
                };
                self.b((md << 6) | r | 0b100);
                self.b((scale << 6) | ((index & 7) << 3) | lo);
                self.disp(md, disp);
                None
            }
        }
    }

    fn disp(&mut self, md: u8, disp: i32) {
        match md {
            1 => self.b(disp as i8 as u8),
            2 => self.d32(disp),
            _ => {}
        }
    }

    fn modrm_rr(&mut self, reg: u8, rm: u8) {
        self.b(0xC0 | ((reg & 7) << 3) | (rm & 7));
    }

    /// `op reg, [m]` / `op [m], reg` with a one-byte opcode.
    fn op_m(&mut self, w: bool, op: u8, reg: u8, m: Mem) -> Option<usize> {
        self.rex_m(w, reg, m);
        self.b(op);
        self.modrm_m(reg, m)
    }

    /// `movups [m], xmm` (`store`) or `movups xmm, [m]`.
    pub(crate) fn movups(&mut self, store: bool, x: u8, m: Mem) {
        self.rex_m(false, x, m);
        self.b(0x0F);
        self.b(if store { 0x11 } else { 0x10 });
        self.modrm_m(x, m);
    }

    /// `mov r64, [m]`.
    pub(crate) fn mov_load(&mut self, dst: u8, m: Mem) -> Option<usize> {
        self.op_m(true, 0x8B, dst, m)
    }

    /// `mov [m], r64`.
    pub(crate) fn mov_store(&mut self, m: Mem, src: u8) {
        self.op_m(true, 0x89, src, m);
    }

    /// `mov r64, r64`.
    pub(crate) fn mov_rr(&mut self, dst: u8, src: u8) {
        self.rex_rr(true, src, dst, false);
        self.b(0x89);
        self.modrm_rr(src, dst);
    }

    /// `mov r32, r32` (zero-extends).
    pub(crate) fn mov_rr32(&mut self, dst: u8, src: u8) {
        self.rex_rr(false, src, dst, false);
        self.b(0x89);
        self.modrm_rr(src, dst);
    }

    /// `mov r32, imm32` (zero-extends).
    pub(crate) fn mov_r32_imm(&mut self, dst: u8, v: u32) {
        if dst >= 8 {
            self.b(rex(false, 0, 0, dst));
        }
        self.b(0xB8 | (dst & 7));
        self.d32(v as i32);
    }

    /// `mov r64, simm32` (sign-extends).
    pub(crate) fn mov_r64_simm32(&mut self, dst: u8, v: i32) {
        self.rex_rr(true, 0, dst, false);
        self.b(0xC7);
        self.modrm_rr(0, dst);
        self.d32(v);
    }

    /// `movabs r64, imm64`.
    pub(crate) fn mov_r64_imm64(&mut self, dst: u8, v: u64) {
        self.b(rex(true, 0, 0, dst));
        self.b(0xB8 | (dst & 7));
        self.out.extend_from_slice(&v.to_le_bytes());
    }

    /// The shortest of the three moves of a constant.
    pub(crate) fn mov_imm(&mut self, dst: u8, v: u64) {
        if v <= u64::from(u32::MAX) {
            self.mov_r32_imm(dst, v as u32);
        } else if let Ok(s) = i32::try_from(v as i64) {
            self.mov_r64_simm32(dst, s);
        } else {
            self.mov_r64_imm64(dst, v);
        }
    }

    /// `mov dword [m], imm32`.
    pub(crate) fn mov_m32_imm(&mut self, m: Mem, v: u32) {
        self.op_m(false, 0xC7, 0, m);
        self.d32(v as i32);
    }

    /// `lea r64, [m]`.
    pub(crate) fn lea(&mut self, dst: u8, m: Mem) -> Option<usize> {
        self.op_m(true, 0x8D, dst, m)
    }

    /// `movsxd r64, dword [m]`.
    pub(crate) fn movsxd_load(&mut self, dst: u8, m: Mem) {
        self.op_m(true, 0x63, dst, m);
    }

    /// Group-1 ALU operation `digit` (`add` 0, `or` 1, `and` 4, `sub` 5,
    /// `xor` 6, `cmp` 7) of a register with an immediate.
    pub(crate) fn alu_ri(&mut self, w: bool, digit: u8, dst: u8, v: i32) {
        self.rex_rr(w, 0, dst, false);
        if let Ok(s) = i8::try_from(v) {
            self.b(0x83);
            self.modrm_rr(digit, dst);
            self.b(s as u8);
        } else {
            self.b(0x81);
            self.modrm_rr(digit, dst);
            self.d32(v);
        }
    }

    /// Group-1 ALU operation of a 64-bit memory operand with an immediate.
    pub(crate) fn alu_mi(&mut self, digit: u8, m: Mem, v: i32) {
        if let Ok(s) = i8::try_from(v) {
            self.op_m(true, 0x83, digit, m);
            self.b(s as u8);
        } else {
            self.op_m(true, 0x81, digit, m);
            self.d32(v);
        }
    }

    /// `cmp a, b` (64 bits: flags of `a - b`).
    pub(crate) fn cmp_rr(&mut self, a: u8, b: u8) {
        self.rex_rr(true, b, a, false);
        self.b(0x39);
        self.modrm_rr(b, a);
    }

    /// ALU operation `op` (`add` 0x01, `or` 0x09, `and` 0x21, `sub` 0x29,
    /// `xor` 0x31, `cmp` 0x39) of two registers.
    pub(crate) fn alu_rr(&mut self, w: bool, op: u8, dst: u8, src: u8) {
        self.rex_rr(w, src, dst, false);
        self.b(op);
        self.modrm_rr(src, dst);
    }

    /// Shift `digit` (`shl` 4, `shr` 5, `sar` 7) of a 32-bit register by
    /// `cl`.
    pub(crate) fn shift32_cl(&mut self, digit: u8, dst: u8) {
        self.rex_rr(false, 0, dst, false);
        self.b(0xD3);
        self.modrm_rr(digit, dst);
    }

    /// `shl r64, n`.
    pub(crate) fn shl_ri(&mut self, dst: u8, n: u8) {
        self.rex_rr(true, 0, dst, false);
        self.b(0xC1);
        self.modrm_rr(4, dst);
        self.b(n);
    }

    /// `setcc r8`.
    pub(crate) fn setcc(&mut self, c: u8, dst: u8) {
        self.rex_rr(false, 0, dst, dst >= 4);
        self.b(0x0F);
        self.b(0x90 | c);
        self.modrm_rr(0, dst);
    }

    /// `movq xmm, r64`.
    pub(crate) fn movq_xr(&mut self, x: u8, r: u8) {
        self.b(0x66);
        self.rex_rr(true, x, r, false);
        self.b(0x0F);
        self.b(0x6E);
        self.modrm_rr(x, r);
    }

    /// `cvtsi2sd xmm, r32` (the upper half of `x` stays as it is).
    pub(crate) fn cvtsi2sd(&mut self, x: u8, r: u8) {
        self.b(0xF2);
        self.rex_rr(false, x, r, false);
        self.b(0x0F);
        self.b(0x2A);
        self.modrm_rr(x, r);
    }

    /// `ucomisd a, b`.
    pub(crate) fn ucomisd(&mut self, a: u8, b: u8) {
        self.b(0x66);
        self.rex_rr(false, a, b, false);
        self.b(0x0F);
        self.b(0x2E);
        self.modrm_rr(a, b);
    }

    /// `movzx r32, r8` of one register.
    pub(crate) fn movzx_rr8(&mut self, r: u8) {
        self.rex_rr(false, r, r, r >= 4);
        self.b(0x0F);
        self.b(0xB6);
        self.modrm_rr(r, r);
    }

    /// `add dst, src` (64 bits).
    pub(crate) fn add_rr(&mut self, dst: u8, src: u8) {
        self.rex_rr(true, src, dst, false);
        self.b(0x01);
        self.modrm_rr(src, dst);
    }

    /// `test a, a` (64 or 32 bits).
    pub(crate) fn test_rr(&mut self, w: bool, a: u8) {
        self.rex_rr(w, a, a, false);
        self.b(0x85);
        self.modrm_rr(a, a);
    }

    /// `shr r64, n`.
    pub(crate) fn shr_ri(&mut self, dst: u8, n: u8) {
        self.rex_rr(true, 0, dst, false);
        self.b(0xC1);
        self.modrm_rr(5, dst);
        self.b(n);
    }

    /// `jmp rel32`; returns the displacement's offset.
    pub(crate) fn jmp32(&mut self) -> usize {
        self.b(0xE9);
        let at = self.out.len();
        self.d32(0);
        at
    }

    /// `jcc rel32`; returns the displacement's offset.
    pub(crate) fn jcc32(&mut self, c: u8) -> usize {
        self.b(0x0F);
        self.b(0x80 | c);
        let at = self.out.len();
        self.d32(0);
        at
    }

    /// `jmp rel8` (displacement `d` from the end of the instruction).
    pub(crate) fn jmp8(&mut self, d: i8) {
        self.b(0xEB);
        self.b(d as u8);
    }

    /// `jcc rel8`.
    pub(crate) fn jcc8(&mut self, c: u8, d: i8) {
        self.b(0x70 | c);
        self.b(d as u8);
    }

    /// `call [m]`.
    pub(crate) fn call_m(&mut self, m: Mem) {
        self.op_m(false, 0xFF, 2, m);
    }

    /// `call r64`.
    pub(crate) fn call_r(&mut self, r: u8) {
        self.rex_rr(false, 0, r, false);
        self.b(0xFF);
        self.modrm_rr(2, r);
    }

    /// `jmp r64`.
    pub(crate) fn jmp_r(&mut self, r: u8) {
        self.rex_rr(false, 0, r, false);
        self.b(0xFF);
        self.modrm_rr(4, r);
    }

    pub(crate) fn push(&mut self, r: u8) {
        if r >= 8 {
            self.b(0x41);
        }
        self.b(0x50 | (r & 7));
    }

    pub(crate) fn pop(&mut self, r: u8) {
        if r >= 8 {
            self.b(0x41);
        }
        self.b(0x58 | (r & 7));
    }

    pub(crate) fn ret(&mut self) {
        self.b(0xC3);
    }
}

/// The calling convention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Abi {
    SysV,
    Win64,
}

impl Abi {
    /// The host's.
    pub(crate) fn host() -> Abi {
        if cfg!(windows) { Abi::Win64 } else { Abi::SysV }
    }

    /// Argument registers; Windows passes the fifth on the stack.
    fn args(self) -> &'static [u8] {
        match self {
            Abi::SysV => &[RDI, RSI, RDX, RCX, R8, R9],
            Abi::Win64 => &[RCX, RDX, R8, R9],
        }
    }
}

/// Bytes the prologue subtracts from `rsp` after its pushes (Windows: 32
/// of shadow space and the fifth argument; then the slots below; 16-byte
/// alignment on both).
const FRAME_EXTRA: i32 = 72;
/// Frame slots (from `rsp`) of the fixed registers a stub call clobbers
/// and that cannot be reloaded from the context block.
const SLOT_CTX: i32 = 40;
const SLOT_TABLE: i32 = 48;
const SLOT_UNDEF: i32 = 56;
/// The stubs' argument registers (`stubs::STUB_CC`: System V's on every
/// host).
const STUB_ARGS: [u8; 5] = [RDI, RSI, RDX, RCX, R8];

/// The x86-64 [`Masm`].
pub(crate) struct X64 {
    e: Enc,
    abi: Abi,
    labels: Labels,
    /// `(displacement offset, label)`: 32-bit displacements relative to
    /// the end of the displacement.
    fixups: Vec<(usize, Label)>,
    /// `(entry offset, table start, label)` of dispatch tables.
    table_fixups: Vec<(usize, usize, Label)>,
    list: Listing,
    /// The call being set up is a stub call ([`Masm::begin_call`]).
    stub_call: bool,
    /// Windows callee-saved registers the stubs may write, which the
    /// prologue saves: `rsi` and `rdi` (`Some`) and the `xmm6`-`xmm15` in
    /// the mask (bit `n - 6`).
    win_saves: Option<u16>,
}

/// `xmm6`-`xmm15` in `mask` (bit `n - 6`).
fn vectors(mask: u16) -> impl Iterator<Item = u8> {
    (6..16u8).filter(move |n| mask & (1 << (n - 6)) != 0)
}

fn reg(r: R) -> u8 {
    match r {
        R::W0 => RAX,
        R::W1 => RCX,
        R::W2 => RDX,
    }
}

fn freg(f: F) -> u8 {
    match f {
        F::F0 => 0,
        F::F1 => 1,
    }
}

fn base(b: Base) -> u8 {
    match b {
        Base::Regs => RBX,
        Base::Acc => R14,
        Base::Ctx => R15,
        Base::R(r) => reg(r),
    }
}

fn cond(c: Cond) -> u8 {
    match c {
        Cond::Eq => cc::E,
        Cond::Ne => cc::NE,
        Cond::Le => cc::LE,
        Cond::Lt => cc::L,
        Cond::Gt => cc::G,
        Cond::Ge => cc::GE,
        Cond::Overflow => cc::O,
        Cond::BelowEq => cc::BE,
        Cond::Above => cc::A,
    }
}

impl X64 {
    pub(crate) fn new(abi: Abi, listing: bool, capacity: usize) -> X64 {
        let mut e = Enc::new();
        e.out.reserve(capacity);
        X64 {
            e,
            abi,
            labels: Labels::default(),
            fixups: Vec::new(),
            table_fixups: Vec::new(),
            list: Listing {
                on: listing,
                text: String::new(),
            },
            stub_call: false,
            win_saves: None,
        }
    }

    /// Stubs (`stubs::STUB_CC`) are called: on Windows the prologue saves
    /// the callee-saved registers they may write (`vectors`: which of
    /// `xmm6`-`xmm15`, bit `n - 6`).
    pub(crate) fn with_stubs(mut self, vectors: u16) -> X64 {
        if self.abi == Abi::Win64 {
            self.win_saves = Some(vectors);
        }
        self
    }

    /// Bytes the prologue subtracts from `rsp` after its pushes.
    fn frame_extra(&self) -> i32 {
        FRAME_EXTRA + self.win_saves.map_or(0, |m| 16 * m.count_ones() as i32)
    }

    fn note(&mut self, f: impl FnOnce() -> String) {
        let off = self.e.out.len();
        self.list.line(off, f);
    }

    /// A jump to `l`: rel8 backwards when it reaches, else rel32 with a
    /// fixup.
    fn branch(&mut self, c: Option<u8>, l: Label) {
        if let Some(t) = self.labels.get(l) {
            let short = 2;
            let d = t as i64 - (self.e.out.len() as i64 + short);
            if let Ok(d8) = i8::try_from(d) {
                match c {
                    Some(c) => self.e.jcc8(c, d8),
                    None => self.e.jmp8(d8),
                }
                return;
            }
        }
        let at = match c {
            Some(c) => self.e.jcc32(c),
            None => self.e.jmp32(),
        };
        self.fixups.push((at, l));
    }

    fn arg(&mut self, i: usize) -> Option<u8> {
        if self.stub_call {
            return STUB_ARGS.get(i).copied();
        }
        self.abi.args().get(i).copied()
    }
}

impl Masm for X64 {
    fn new_label(&mut self) -> Label {
        self.labels.new_label()
    }

    fn bind(&mut self, l: Label) {
        let off = self.e.out.len();
        self.labels.bind(l, off);
        self.note(|| format!("L{}:", l.0));
    }

    fn prologue(&mut self, table: u64) {
        self.note(|| format!("prologue (table {table:#x})"));
        let extra = self.frame_extra();
        let e = &mut self.e;
        e.push(RBP);
        e.mov_rr(RBP, RSP);
        for r in [RBX, R12, R13, R14, R15] {
            e.push(r);
        }
        // Two more pushes keep the alignment.
        if self.win_saves.is_some() {
            e.push(RSI);
            e.push(RDI);
        }
        e.alu_ri(true, 5, RSP, extra);
        for (i, x) in vectors(self.win_saves.unwrap_or(0)).enumerate() {
            e.movups(true, x, Mem::Base(RSP, FRAME_EXTRA + 16 * i as i32));
        }
        let (ctx, pc) = match self.abi {
            Abi::SysV => (RDI, RSI),
            Abi::Win64 => (RCX, RDX),
        };
        e.mov_rr(R15, ctx);
        e.mov_rr32(RDX, pc);
        e.mov_load(RBX, Mem::Base(R15, rt::OFF_REGS));
        e.mov_load(R14, Mem::Base(R15, rt::OFF_ACC));
        e.mov_r64_imm64(R12, table);
        e.mov_r64_imm64(R13, oxide_js_vm::value::raw_layout::UNDEFINED);
        e.mov_store(Mem::Base(RSP, SLOT_CTX), R15);
        e.mov_store(Mem::Base(RSP, SLOT_TABLE), R12);
        e.mov_store(Mem::Base(RSP, SLOT_UNDEF), R13);
    }

    fn epilogue(&mut self) {
        self.note(|| "epilogue".into());
        let extra = self.frame_extra();
        let e = &mut self.e;
        for (i, x) in vectors(self.win_saves.unwrap_or(0)).enumerate() {
            e.movups(false, x, Mem::Base(RSP, FRAME_EXTRA + 16 * i as i32));
        }
        e.alu_ri(true, 0, RSP, extra);
        if self.win_saves.is_some() {
            e.pop(RDI);
            e.pop(RSI);
        }
        for r in [R15, R14, R13, R12, RBX, RBP] {
            e.pop(r);
        }
        e.ret();
    }

    fn dispatch(&mut self, n: u32, table: Label, bad: Label) {
        self.note(|| format!("dispatch {n}"));
        self.e.alu_ri(false, 7, RDX, n as i32);
        self.branch(Some(cc::A), bad);
        let at = self.e.lea(R11, Mem::Rip).expect("rip-relative");
        self.fixups.push((at, table));
        self.e.movsxd_load(RAX, Mem::Index(R11, RDX, 2, 0));
        self.e.add_rr(RAX, R11);
        self.e.jmp_r(RAX);
    }

    fn dispatch_table(&mut self, table: Label, entries: &[Label]) {
        while !self.e.out.len().is_multiple_of(4) {
            self.e.out.push(0xCC);
        }
        let start = self.e.out.len();
        self.labels.bind(table, start);
        self.note(|| format!("table L{} ({} entries)", table.0, entries.len()));
        for &l in entries {
            let at = self.e.out.len();
            self.e.d32(0);
            self.table_fixups.push((at, start, l));
        }
    }

    fn load(&mut self, dst: R, b: Base, disp: i32) {
        self.note(|| format!("load {dst:?}, [{b:?} + {disp}]"));
        self.e.mov_load(reg(dst), Mem::Base(base(b), disp));
    }

    fn store(&mut self, b: Base, disp: i32, src: R) {
        self.note(|| format!("store [{b:?} + {disp}], {src:?}"));
        self.e.mov_store(Mem::Base(base(b), disp), reg(src));
    }

    fn store_undef(&mut self, b: Base, disp: i32) {
        self.note(|| format!("store [{b:?} + {disp}], undefined"));
        self.e.mov_store(Mem::Base(base(b), disp), R13);
    }

    fn mov_imm(&mut self, dst: R, v: u64) {
        self.note(|| format!("mov {dst:?}, {v:#x}"));
        self.e.mov_imm(reg(dst), v);
    }

    fn mov32(&mut self, dst: R, src: R) {
        self.note(|| format!("mov32 {dst:?}, {src:?}"));
        self.e.mov_rr32(reg(dst), reg(src));
    }

    fn undef_plus(&mut self, dst: R, k: i32) {
        self.note(|| format!("{dst:?} = undefined + {k}"));
        self.e.lea(reg(dst), Mem::Base(R13, k));
    }

    fn shr(&mut self, a: R, n: u8) {
        self.note(|| format!("shr {a:?}, {n}"));
        self.e.shr_ri(reg(a), n);
    }

    fn or_imm(&mut self, a: R, v: u8) {
        self.note(|| format!("or {a:?}, {v}"));
        self.e.alu_ri(true, 1, reg(a), i32::from(v));
    }

    fn tag(&mut self, dst: R, src: R) {
        self.note(|| format!("{dst:?} = {src:?} >> 48"));
        self.e.mov_rr(reg(dst), reg(src));
        self.e.shr_ri(reg(dst), 48);
    }

    fn with_tag(&mut self, a: R, t: R) {
        self.note(|| format!("{a:?} |= {t:?} << 48"));
        self.e.shl_ri(reg(t), 48);
        self.e.alu_rr(true, 0x09, reg(a), reg(t));
    }

    fn int_op(&mut self, op: IntOp, a: R, b: R) {
        self.note(|| format!("{op:?}32 {a:?}, {b:?}"));
        let (a, b) = (reg(a), reg(b));
        match op {
            IntOp::Add => self.e.alu_rr(false, 0x01, a, b),
            IntOp::Sub => self.e.alu_rr(false, 0x29, a, b),
            IntOp::And => self.e.alu_rr(false, 0x21, a, b),
            IntOp::Or => self.e.alu_rr(false, 0x09, a, b),
            IntOp::Xor => self.e.alu_rr(false, 0x31, a, b),
            IntOp::Shl | IntOp::Sar | IntOp::Shr => {
                debug_assert_eq!(b, RCX, "the shift count is in cl");
                let digit = match op {
                    IntOp::Shl => 4,
                    IntOp::Shr => 5,
                    _ => 7,
                };
                self.e.shift32_cl(digit, a);
                // A 32-bit shift by 0 may leave the upper half as it was.
                self.e.mov_rr32(a, a);
            }
        }
    }

    fn cmp32(&mut self, a: R, b: R) {
        self.note(|| format!("cmp32 {a:?}, {b:?}"));
        self.e.alu_rr(false, 0x39, reg(a), reg(b));
    }

    fn cmp32_imm(&mut self, a: R, v: i32) {
        self.note(|| format!("cmp32 {a:?}, {v}"));
        self.e.alu_ri(false, 7, reg(a), v);
    }

    fn f_bits(&mut self, dst: F, src: R) {
        self.note(|| format!("{dst:?} = bits {src:?}"));
        self.e.movq_xr(freg(dst), reg(src));
    }

    fn f_int(&mut self, dst: F, src: R) {
        self.note(|| format!("{dst:?} = int {src:?}"));
        self.e.cvtsi2sd(freg(dst), reg(src));
    }

    fn f_jump(&mut self, c: Cond, a: F, b: F, l: Label) {
        self.note(|| format!("jump L{} if {a:?} {c:?} {b:?}", l.0));
        let (a, b) = (freg(a), freg(b));
        // An unordered result sets the zero, carry and parity flags: only
        // `ja` and `jae` are false for it, so `<` swaps its operands.
        match c {
            Cond::Eq => {
                let no = self.new_label();
                self.e.ucomisd(a, b);
                self.branch(Some(cc::P), no);
                self.branch(Some(cc::E), l);
                self.bind(no);
            }
            Cond::Lt | Cond::Le => {
                self.e.ucomisd(b, a);
                let cc = if c == Cond::Lt { cc::A } else { cc::AE };
                self.branch(Some(cc), l);
            }
            Cond::Gt | Cond::Ge => {
                self.e.ucomisd(a, b);
                let cc = if c == Cond::Gt { cc::A } else { cc::AE };
                self.branch(Some(cc), l);
            }
            _ => unreachable!("not a comparison of doubles"),
        }
    }

    fn bool_word(&mut self, dst: R, c: Cond) {
        self.note(|| format!("{dst:?} = bool {c:?}"));
        let d = reg(dst);
        self.e.setcc(cond(c), d);
        self.e.movzx_rr8(d);
        // `false` is `undefined + 2`, `true` the word after it; `lea`
        // keeps the flags.
        self.e.lea(d, Mem::Index(R13, d, 0, 2));
    }

    fn cmp(&mut self, a: R, b: R) {
        self.note(|| format!("cmp {a:?}, {b:?}"));
        self.e.cmp_rr(reg(a), reg(b));
    }

    fn cmp_imm(&mut self, a: R, v: i32) {
        self.note(|| format!("cmp {a:?}, {v}"));
        self.e.alu_ri(true, 7, reg(a), v);
    }

    fn cmp_undef(&mut self, a: R) {
        self.note(|| format!("cmp {a:?}, undefined"));
        self.e.cmp_rr(reg(a), R13);
    }

    fn test(&mut self, a: R, wide: bool) {
        self.note(|| format!("test{} {a:?}", if wide { "" } else { "32" }));
        self.e.test_rr(wide, reg(a));
    }

    fn sub_mem(&mut self, b: Base, disp: i32, v: u32) {
        self.note(|| format!("sub [{b:?} + {disp}], {v}"));
        self.e.alu_mi(5, Mem::Base(base(b), disp), v as i32);
    }

    fn jump(&mut self, l: Label) {
        self.note(|| format!("jmp L{}", l.0));
        self.branch(None, l);
    }

    fn jump_if(&mut self, c: Cond, l: Label) {
        self.note(|| format!("j{c:?} L{}", l.0));
        self.branch(Some(cond(c)), l);
    }

    fn arg_ctx(&mut self, i: usize) {
        match self.arg(i) {
            Some(r) => self.e.mov_rr(r, R15),
            None => self.e.mov_store(Mem::Base(RSP, 32), R15),
        }
    }

    fn arg_imm(&mut self, i: usize, v: u64) {
        match self.arg(i) {
            Some(r) => self.e.mov_imm(r, v),
            None => {
                // Windows' fifth argument (only 32-bit values are passed
                // there: the pc).
                debug_assert!(v <= u64::from(u32::MAX));
                self.e.mov_m32_imm(Mem::Base(RSP, 32), v as u32);
            }
        }
    }

    fn arg_reg_addr(&mut self, i: usize, disp: i32) {
        let r = self.arg(i).expect("a register argument");
        self.e.lea(r, Mem::Base(RBX, disp));
    }

    fn begin_call(&mut self, stub: bool) {
        self.stub_call = stub;
    }

    fn call_table(&mut self, entry: u32) {
        self.note(|| format!("call table[{entry}]"));
        self.e.call_m(Mem::Base(R12, (entry * 8) as i32));
        if std::mem::take(&mut self.stub_call) {
            // Everything was clobbered: the fixed registers again.
            let e = &mut self.e;
            e.mov_load(R15, Mem::Base(RSP, SLOT_CTX));
            e.mov_load(R12, Mem::Base(RSP, SLOT_TABLE));
            e.mov_load(R13, Mem::Base(RSP, SLOT_UNDEF));
            e.mov_load(R14, Mem::Base(R15, rt::OFF_ACC));
            e.mov_load(RBX, Mem::Base(R15, rt::OFF_REGS));
        }
    }

    fn call_entry(&mut self, b: R, disp: i32, pc: u32) {
        self.note(|| format!("call [{b:?} + {disp}] (ctx, {pc})"));
        self.e.mov_load(R11, Mem::Base(reg(b), disp));
        self.arg_ctx(0);
        self.arg_imm(1, u64::from(pc));
        self.e.call_r(R11);
    }

    fn reload_regs(&mut self) {
        self.e.mov_load(RBX, Mem::Base(R15, rt::OFF_REGS));
    }

    fn comment(&mut self, text: &dyn Fn() -> String) {
        self.list.comment(text);
    }

    fn finish(mut self) -> Result<(Vec<u8>, Option<String>), Error> {
        for &(at, l) in &self.fixups {
            let t = self.labels.get(l).ok_or(Error::Unbound)?;
            let d = t as i64 - (at as i64 + 4);
            let d = i32::try_from(d).map_err(|_| Error::Range)?;
            self.e.out[at..at + 4].copy_from_slice(&d.to_le_bytes());
        }
        for &(at, start, l) in &self.table_fixups {
            let t = self.labels.get(l).ok_or(Error::Unbound)?;
            let d = i32::try_from(t as i64 - start as i64).map_err(|_| Error::Range)?;
            self.e.out[at..at + 4].copy_from_slice(&d.to_le_bytes());
        }
        let listing = self.list.on.then_some(self.list.text);
        Ok((self.e.out, listing))
    }
}
