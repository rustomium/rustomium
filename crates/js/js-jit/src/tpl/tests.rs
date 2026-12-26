//! Encoder tests (design-template-baseline.md §10.1): x86-64 against
//! `cranelift-assembler-x64` (the oracle, owner's Q2), arm64 against
//! golden words; and the template translation of every instruction on
//! both architectures (host-independent, Q9).

use super::a64::{self, enc};
use super::x64::{self, Enc, Mem};

mod oracle {
    use cranelift_assembler_x64::{
        Amode, AmodeOffsetPlusKnownOffset, Fixed, GprMem, Imm8, Imm32, Imm64, Inst, NonRspGpr,
        Registers, Scale, Simm8, Simm32, Xmm, XmmMem, inst,
    };

    pub(super) struct Regs;
    impl Registers for Regs {
        type ReadGpr = u8;
        type ReadWriteGpr = u8;
        type WriteGpr = u8;
        type ReadXmm = u8;
        type ReadWriteXmm = u8;
        type WriteXmm = u8;
    }

    pub(super) fn bytes(i: impl Into<Inst<Regs>>) -> Vec<u8> {
        let mut v = Vec::new();
        i.into().encode(&mut v);
        v
    }

    pub(super) fn mem(base: u8, disp: i32) -> Amode<u8> {
        Amode::ImmReg {
            base,
            simm32: AmodeOffsetPlusKnownOffset {
                simm32: disp.into(),
                offset: None,
            },
            trap: None,
        }
    }

    pub(super) fn mem_index(base: u8, index: u8, scale: u8, disp: i32) -> Amode<u8> {
        Amode::ImmRegRegShift {
            base,
            index: NonRspGpr::new(index),
            scale: match scale {
                0 => Scale::One,
                1 => Scale::Two,
                2 => Scale::Four,
                _ => Scale::Eight,
            },
            simm32: disp.into(),
            trap: None,
        }
    }

    pub(super) fn load(dst: u8, m: Amode<u8>) -> Vec<u8> {
        bytes(inst::movq_rm::new(dst, GprMem::Mem(m)))
    }

    pub(super) fn store(m: Amode<u8>, src: u8) -> Vec<u8> {
        bytes(inst::movq_mr::new(GprMem::Mem(m), src))
    }

    pub(super) fn movups_load(x: u8, m: Amode<u8>) -> Vec<u8> {
        bytes(inst::movups_a::new(Xmm::new(x), XmmMem::Mem(m)))
    }

    pub(super) fn movups_store(m: Amode<u8>, x: u8) -> Vec<u8> {
        bytes(inst::movups_b::new(XmmMem::Mem(m), Xmm::new(x)))
    }

    pub(super) fn mov_rr(dst: u8, src: u8) -> Vec<u8> {
        bytes(inst::movq_mr::new(GprMem::Gpr(dst), src))
    }

    pub(super) fn mov_rr32(dst: u8, src: u8) -> Vec<u8> {
        bytes(inst::movl_mr::new(GprMem::Gpr(dst), src))
    }

    pub(super) fn lea(dst: u8, m: Amode<u8>) -> Vec<u8> {
        bytes(inst::leaq_rm::new(dst, m))
    }

    pub(super) fn movabs(dst: u8, v: u64) -> Vec<u8> {
        bytes(inst::movabsq_oi::new(dst, Imm64::new(v)))
    }

    pub(super) fn mov_r32_imm(dst: u8, v: u32) -> Vec<u8> {
        bytes(inst::movl_oi::new(dst, Imm32::new(v)))
    }

    pub(super) fn mov_r64_simm32(dst: u8, v: i32) -> Vec<u8> {
        bytes(inst::movq_mi_sxl::new(GprMem::Gpr(dst), Simm32::new(v)))
    }

    pub(super) fn mov_m32_imm(m: Amode<u8>, v: u32) -> Vec<u8> {
        bytes(inst::movl_mi::new(GprMem::Mem(m), Imm32::new(v)))
    }

    pub(super) fn movsxd(dst: u8, m: Amode<u8>) -> Vec<u8> {
        bytes(inst::movslq_rm::new(dst, GprMem::Mem(m)))
    }

    /// `cmp r64, simm` (8 or 32 bits).
    pub(super) fn cmp_ri(r: u8, v: i32) -> Vec<u8> {
        match i8::try_from(v) {
            Ok(s) => bytes(inst::cmpq_mi_sxb::new(GprMem::Gpr(r), Simm8::new(s))),
            Err(_) => bytes(inst::cmpq_mi::new(GprMem::Gpr(r), Simm32::new(v))),
        }
    }

    pub(super) fn cmp32_ri(r: u8, v: i32) -> Vec<u8> {
        match i8::try_from(v) {
            Ok(s) => bytes(inst::cmpl_mi_sxb::new(GprMem::Gpr(r), Simm8::new(s))),
            Err(_) => bytes(inst::cmpl_mi::new(GprMem::Gpr(r), Imm32::new(v as u32))),
        }
    }

    pub(super) fn sub_ri(r: u8, v: i32) -> Vec<u8> {
        match i8::try_from(v) {
            Ok(s) => bytes(inst::subq_mi_sxb::new(GprMem::Gpr(r), Simm8::new(s))),
            Err(_) => bytes(inst::subq_mi_sxl::new(GprMem::Gpr(r), Simm32::new(v))),
        }
    }

    pub(super) fn sub_mi(m: Amode<u8>, v: i32) -> Vec<u8> {
        match i8::try_from(v) {
            Ok(s) => bytes(inst::subq_mi_sxb::new(GprMem::Mem(m), Simm8::new(s))),
            Err(_) => bytes(inst::subq_mi_sxl::new(GprMem::Mem(m), Simm32::new(v))),
        }
    }

    pub(super) fn or_ri(r: u8, v: i8) -> Vec<u8> {
        bytes(inst::orq_mi_sxb::new(GprMem::Gpr(r), Simm8::new(v)))
    }

    pub(super) fn cmp_rr(a: u8, b: u8) -> Vec<u8> {
        bytes(inst::cmpq_mr::new(GprMem::Gpr(a), b))
    }

    pub(super) fn add_rr(a: u8, b: u8) -> Vec<u8> {
        bytes(inst::addq_mr::new(GprMem::Gpr(a), b))
    }

    pub(super) fn test_rr(w: bool, a: u8) -> Vec<u8> {
        if w {
            bytes(inst::testq_mr::new(GprMem::Gpr(a), a))
        } else {
            bytes(inst::testl_mr::new(GprMem::Gpr(a), a))
        }
    }

    pub(super) fn shr(r: u8, n: u8) -> Vec<u8> {
        bytes(inst::shrq_mi::new(GprMem::Gpr(r), Imm8::new(n)))
    }

    /// ALU operation `op` (the opcodes of `Enc::alu_rr`) of 32-bit
    /// registers.
    pub(super) fn alu32_rr(op: u8, a: u8, b: u8) -> Vec<u8> {
        let a = GprMem::Gpr(a);
        match op {
            0x01 => bytes(inst::addl_mr::new(a, b)),
            0x09 => bytes(inst::orl_mr::new(a, b)),
            0x21 => bytes(inst::andl_mr::new(a, b)),
            0x29 => bytes(inst::subl_mr::new(a, b)),
            0x31 => bytes(inst::xorl_mr::new(a, b)),
            _ => bytes(inst::cmpl_mr::new(a, b)),
        }
    }

    pub(super) fn or_rr(a: u8, b: u8) -> Vec<u8> {
        bytes(inst::orq_mr::new(GprMem::Gpr(a), b))
    }

    pub(super) fn movq_xr(x: u8, r: u8) -> Vec<u8> {
        bytes(inst::movq_a::new(Xmm::new(x), GprMem::Gpr(r)))
    }

    pub(super) fn cvtsi2sd(x: u8, r: u8) -> Vec<u8> {
        bytes(inst::cvtsi2sdl_a::new(Xmm::new(x), GprMem::Gpr(r)))
    }

    pub(super) fn ucomisd(a: u8, b: u8) -> Vec<u8> {
        bytes(inst::ucomisd_a::new(Xmm::new(a), XmmMem::Xmm(b)))
    }

    /// Shift `digit` (4, 5, 7) of a 32-bit register by `cl`.
    pub(super) fn shift32_cl(digit: u8, r: u8) -> Vec<u8> {
        let (r, cl) = (GprMem::Gpr(r), Fixed(1));
        match digit {
            4 => bytes(inst::shll_mc::new(r, cl)),
            5 => bytes(inst::shrl_mc::new(r, cl)),
            _ => bytes(inst::sarl_mc::new(r, cl)),
        }
    }

    pub(super) fn shl(r: u8, n: u8) -> Vec<u8> {
        bytes(inst::shlq_mi::new(GprMem::Gpr(r), Imm8::new(n)))
    }

    pub(super) fn sete(r: u8) -> Vec<u8> {
        bytes(inst::sete_m::new(GprMem::Gpr(r)))
    }

    pub(super) fn setg(r: u8) -> Vec<u8> {
        bytes(inst::setg_m::new(GprMem::Gpr(r)))
    }

    pub(super) fn movzx(a: u8, b: u8) -> Vec<u8> {
        bytes(inst::movzbl_rm::new(a, GprMem::Gpr(b)))
    }

    pub(super) fn call_m(m: Amode<u8>) -> Vec<u8> {
        bytes(inst::callq_m::new(GprMem::Mem(m)))
    }

    pub(super) fn call_r(r: u8) -> Vec<u8> {
        bytes(inst::callq_m::new(GprMem::Gpr(r)))
    }

    pub(super) fn jmp_r(r: u8) -> Vec<u8> {
        bytes(inst::jmpq_m::new(GprMem::Gpr(r)))
    }

    pub(super) fn push(r: u8) -> Vec<u8> {
        bytes(inst::pushq_o::new(r))
    }

    pub(super) fn pop(r: u8) -> Vec<u8> {
        bytes(inst::popq_o::new(r))
    }
}

fn enc(f: impl FnOnce(&mut Enc)) -> Vec<u8> {
    let mut e = Enc::new();
    f(&mut e);
    e.out
}

/// Displacement classes (§10.1): 0, ±8-bit edges, ±32-bit edges.
const DISPS: [i32; 9] = [0, 8, -8, 127, -128, 128, -129, i32::MAX, i32::MIN];
const IMMS: [i32; 8] = [0, 1, -1, 127, -128, 128, i32::MAX, i32::MIN];

#[test]
fn x64_moves_match_the_oracle() {
    for base in 0..16u8 {
        for d in DISPS {
            for r in 0..16u8 {
                let m = Mem::Base(base, d);
                assert_eq!(
                    enc(|e| {
                        e.mov_load(r, m);
                    }),
                    oracle::load(r, oracle::mem(base, d)),
                    "mov r{r}, [r{base} + {d}]"
                );
                assert_eq!(
                    enc(|e| e.mov_store(m, r)),
                    oracle::store(oracle::mem(base, d), r),
                    "mov [r{base} + {d}], r{r}"
                );
                assert_eq!(
                    enc(|e| {
                        e.lea(r, m);
                    }),
                    oracle::lea(r, oracle::mem(base, d)),
                    "lea r{r}, [r{base} + {d}]"
                );
                assert_eq!(
                    enc(|e| e.movups(false, r, m)),
                    oracle::movups_load(r, oracle::mem(base, d)),
                    "movups xmm{r}, [r{base} + {d}]"
                );
                assert_eq!(
                    enc(|e| e.movups(true, r, m)),
                    oracle::movups_store(oracle::mem(base, d), r),
                    "movups [r{base} + {d}], xmm{r}"
                );
            }
            let m = Mem::Base(base, d);
            assert_eq!(enc(|e| e.call_m(m)), oracle::call_m(oracle::mem(base, d)));
            for v in IMMS {
                assert_eq!(
                    enc(|e| e.alu_mi(5, m, v)),
                    oracle::sub_mi(oracle::mem(base, d), v)
                );
            }
            assert_eq!(
                enc(|e| e.mov_m32_imm(m, 0x1234_5678)),
                oracle::mov_m32_imm(oracle::mem(base, d), 0x1234_5678)
            );
        }
    }
}

#[test]
fn x64_registers_match_the_oracle() {
    for a in 0..16u8 {
        for b in 0..16u8 {
            assert_eq!(
                enc(|e| e.mov_rr(a, b)),
                oracle::mov_rr(a, b),
                "mov r{a}, r{b}"
            );
            assert_eq!(
                enc(|e| e.mov_rr32(a, b)),
                oracle::mov_rr32(a, b),
                "mov r{a}d, r{b}d"
            );
            assert_eq!(
                enc(|e| e.cmp_rr(a, b)),
                oracle::cmp_rr(a, b),
                "cmp r{a}, r{b}"
            );
            assert_eq!(
                enc(|e| e.add_rr(a, b)),
                oracle::add_rr(a, b),
                "add r{a}, r{b}"
            );
            for op in [0x01, 0x09, 0x21, 0x29, 0x31, 0x39] {
                assert_eq!(
                    enc(|e| e.alu_rr(false, op, a, b)),
                    oracle::alu32_rr(op, a, b),
                    "{op:#x} r{a}d, r{b}d"
                );
            }
            assert_eq!(
                enc(|e| e.alu_rr(true, 0x09, a, b)),
                oracle::or_rr(a, b),
                "or r{a}, r{b}"
            );
            assert_eq!(
                enc(|e| e.movq_xr(a, b)),
                oracle::movq_xr(a, b),
                "movq xmm{a}, r{b}"
            );
            assert_eq!(
                enc(|e| e.cvtsi2sd(a, b)),
                oracle::cvtsi2sd(a, b),
                "cvtsi2sd xmm{a}, r{b}d"
            );
            assert_eq!(
                enc(|e| e.ucomisd(a, b)),
                oracle::ucomisd(a, b),
                "ucomisd xmm{a}, xmm{b}"
            );
        }
        assert_eq!(
            enc(|e| e.movzx_rr8(a)),
            oracle::movzx(a, a),
            "movzx r{a}d, r{a}b"
        );
        for v in IMMS {
            assert_eq!(
                enc(|e| e.alu_ri(true, 7, a, v)),
                oracle::cmp_ri(a, v),
                "cmp r{a}, {v}"
            );
            assert_eq!(
                enc(|e| e.alu_ri(false, 7, a, v)),
                oracle::cmp32_ri(a, v),
                "cmp r{a}d, {v}"
            );
            assert_eq!(
                enc(|e| e.alu_ri(true, 5, a, v)),
                oracle::sub_ri(a, v),
                "sub r{a}, {v}"
            );
        }
        for v in [0i8, 1, 127, -128] {
            assert_eq!(
                enc(|e| e.alu_ri(true, 1, a, i32::from(v))),
                oracle::or_ri(a, v)
            );
        }
        for w in [true, false] {
            assert_eq!(enc(|e| e.test_rr(w, a)), oracle::test_rr(w, a), "test r{a}");
        }
        for n in [1u8, 31, 48, 63] {
            assert_eq!(enc(|e| e.shr_ri(a, n)), oracle::shr(a, n), "shr r{a}, {n}");
            assert_eq!(enc(|e| e.shl_ri(a, n)), oracle::shl(a, n), "shl r{a}, {n}");
        }
        for digit in [4, 5, 7] {
            assert_eq!(
                enc(|e| e.shift32_cl(digit, a)),
                oracle::shift32_cl(digit, a),
                "shift {digit} r{a}d, cl"
            );
        }
        assert_eq!(
            enc(|e| e.setcc(x64::cc::E, a)),
            oracle::sete(a),
            "sete r{a}"
        );
        assert_eq!(
            enc(|e| e.setcc(x64::cc::G, a)),
            oracle::setg(a),
            "setg r{a}"
        );
        for v in [
            0u64,
            1,
            0x7FFF_FFFF,
            0xFFFF_FFFF,
            0x1_0000_0000,
            u64::MAX,
            0xFFFA_0000_0000_0000,
        ] {
            assert_eq!(
                enc(|e| e.mov_r64_imm64(a, v)),
                oracle::movabs(a, v),
                "movabs r{a}, {v:#x}"
            );
        }
        for v in [0u32, 1, 0x8000_0000, u32::MAX] {
            assert_eq!(enc(|e| e.mov_r32_imm(a, v)), oracle::mov_r32_imm(a, v));
        }
        for v in IMMS {
            assert_eq!(
                enc(|e| e.mov_r64_simm32(a, v)),
                oracle::mov_r64_simm32(a, v)
            );
        }
        assert_eq!(enc(|e| e.call_r(a)), oracle::call_r(a), "call r{a}");
        assert_eq!(enc(|e| e.jmp_r(a)), oracle::jmp_r(a), "jmp r{a}");
        assert_eq!(enc(|e| e.push(a)), oracle::push(a), "push r{a}");
        assert_eq!(enc(|e| e.pop(a)), oracle::pop(a), "pop r{a}");
    }
}

#[test]
fn x64_indexed_loads_match_the_oracle() {
    for base in 0..16u8 {
        for index in (0..16u8).filter(|&i| i != x64::RSP) {
            for scale in 0..4u8 {
                for d in [0, 8, -129, 4096] {
                    assert_eq!(
                        enc(|e| e.movsxd_load(x64::RAX, Mem::Index(base, index, scale, d))),
                        oracle::movsxd(x64::RAX, oracle::mem_index(base, index, scale, d)),
                        "movsxd rax, [r{base} + r{index} << {scale} + {d}]"
                    );
                }
            }
        }
    }
}

#[test]
fn x64_branches_and_constants() {
    // Golden bytes for the forms the oracle has no plain constructor for.
    assert_eq!(
        enc(|e| {
            e.jmp32();
        }),
        [0xE9, 0, 0, 0, 0]
    );
    assert_eq!(
        enc(|e| {
            e.jcc32(x64::cc::NE);
        }),
        [0x0F, 0x85, 0, 0, 0, 0]
    );
    assert_eq!(enc(|e| e.jmp8(-2)), [0xEB, 0xFE]);
    assert_eq!(enc(|e| e.jcc8(x64::cc::LE, 5)), [0x7E, 0x05]);
    assert_eq!(enc(|e| e.ret()), [0xC3]);
    // `lea r11, [rip + 0]`.
    assert_eq!(
        enc(|e| {
            e.lea(x64::R11, Mem::Rip);
        }),
        [0x4C, 0x8D, 0x1D, 0, 0, 0, 0]
    );
    // The shortest constant move.
    assert_eq!(enc(|e| e.mov_imm(x64::RAX, 5)), [0xB8, 5, 0, 0, 0]);
    assert_eq!(
        enc(|e| e.mov_imm(x64::RAX, u64::MAX)),
        [0x48, 0xC7, 0xC0, 0xFF, 0xFF, 0xFF, 0xFF]
    );
}

#[test]
fn a64_golden_words() {
    let cases: &[(u32, u32, &str)] = &[
        (enc::ret(), 0xD65F_03C0, "ret"),
        (
            enc::add_imm(a64::FP, a64::SP, 0),
            0x9100_03FD,
            "mov x29, sp",
        ),
        (
            enc::stp_pre(a64::FP, a64::LR, -16),
            0xA9BF_7BFD,
            "stp x29, x30, [sp, #-16]!",
        ),
        (
            enc::ldp_post(a64::FP, a64::LR, 16),
            0xA8C1_7BFD,
            "ldp x29, x30, [sp], #16",
        ),
        (
            enc::stp(a64::X19, a64::X20, 16),
            0xA901_53F3,
            "stp x19, x20, [sp, #16]",
        ),
        (
            enc::ldp(a64::X19, a64::X20, 16),
            0xA941_53F3,
            "ldp x19, x20, [sp, #16]",
        ),
        (enc::blr(a64::X16), 0xD63F_0200, "blr x16"),
        (enc::br(a64::X16), 0xD61F_0200, "br x16"),
        (enc::ldr_uimm(0, 1, 8), 0xF940_0420, "ldr x0, [x1, #8]"),
        (enc::str_uimm(0, 1, 0), 0xF900_0020, "str x0, [x1]"),
        (enc::ldur(0, 1, -8), 0xF85F_8020, "ldur x0, [x1, #-8]"),
        (enc::stur(0, 1, -8), 0xF81F_8020, "stur x0, [x1, #-8]"),
        (enc::ldr_reg(0, 1, 16), 0xF870_6820, "ldr x0, [x1, x16]"),
        (enc::str_reg(0, 1, 16), 0xF830_6820, "str x0, [x1, x16]"),
        (
            enc::ldrsw_lsl2(17, 16, 10),
            0xB8AA_7A11,
            "ldrsw x17, [x16, x10, lsl #2]",
        ),
        (enc::movz(0, 1, 0), 0xD280_0020, "movz x0, #1"),
        (
            enc::movk(0, 0xFFFF, 3),
            0xF2FF_FFE0,
            "movk x0, #0xffff, lsl #48",
        ),
        (enc::movn(0, 0, 0), 0x9280_0000, "movn x0, #0"),
        (enc::cmp_imm(0, 4), 0xF100_101F, "cmp x0, #4"),
        (enc::cmn_imm(0, 1), 0xB100_041F, "cmn x0, #1"),
        (enc::cmp(0, 9), 0xEB09_001F, "cmp x0, x9"),
        (enc::cmp32_imm(10, 7), 0x7100_1D5F, "cmp w10, #7"),
        (enc::cmp32(10, 17), 0x6B11_015F, "cmp w10, w17"),
        (enc::tst(0, true), 0xEA00_001F, "tst x0, x0"),
        (enc::tst(0, false), 0x6A00_001F, "tst w0, w0"),
        (enc::mov(0, 1), 0xAA01_03E0, "mov x0, x1"),
        (enc::mov32(10, 1), 0x2A01_03EA, "mov w10, w1"),
        (enc::lsr_imm(0, 0, 48), 0xD370_FC00, "lsr x0, x0, #48"),
        (enc::add_imm(0, 1, 8), 0x9100_2020, "add x0, x1, #8"),
        (enc::sub_imm(0, 1, 8), 0xD100_2020, "sub x0, x1, #8"),
        (enc::subs_imm(0, 0, 1), 0xF100_0400, "subs x0, x0, #1"),
        (enc::subs(17, 17, 16), 0xEB10_0231, "subs x17, x17, x16"),
        (enc::add(16, 16, 17), 0x8B11_0210, "add x16, x16, x17"),
        (enc::orr(0, 0, 16), 0xAA10_0000, "orr x0, x0, x16"),
        (
            enc::orr_lsl(0, 0, 10, 48),
            0xAA0A_C000,
            "orr x0, x0, x10, lsl #48",
        ),
        (
            enc::op32(0x2B00_0000, 0, 0, 9),
            0x2B09_0000,
            "adds w0, w0, w9",
        ),
        (
            enc::op32(0x1AC0_2000, 0, 0, 9),
            0x1AC9_2000,
            "lsl w0, w0, w9",
        ),
        (enc::fmov_dx(1, 9), 0x9E67_0121, "fmov d1, x9"),
        (enc::scvtf_dw(1, 9), 0x1E62_0121, "scvtf d1, w9"),
        (enc::fcmp(0, 1), 0x1E61_2000, "fcmp d0, d1"),
        (enc::cset(0, a64::cc::EQ), 0x9A9F_17E0, "cset x0, eq"),
        (enc::cset(9, a64::cc::GT), 0x9A9F_D7E9, "cset x9, gt"),
    ];
    for &(got, want, what) in cases {
        assert_eq!(got, want, "{what}: {got:#010x} != {want:#010x}");
    }
    assert_eq!(enc::b(8), Some(0x1400_0002));
    assert_eq!(enc::b(-4), Some(0x17FF_FFFF));
    assert_eq!(enc::b_cond(0, 8), Some(0x5400_0040));
    assert_eq!(enc::b_cond(13, -4), Some(0x54FF_FFED));
    assert_eq!(enc::b_cond(0, 1 << 20), None);
    assert_eq!(enc::adr(16, 0), Some(0x1000_0010));
    assert_eq!(enc::adr(16, 4), Some(0x1000_0030));
    assert_eq!(enc::adr(16, 1), Some(0x3000_0010));
}

/// Translates a function using every template on both architectures.
#[test]
fn templates_translate_on_both_architectures() {
    use crate::codegen::ConstKind;
    use oxide_js_bytecode::code::{BinOp, Insn};
    let insns = vec![
        Insn::LdaUndefined,
        Insn::LdaNull,
        Insn::LdaTrue,
        Insn::LdaFalse,
        Insn::LdaHole,
        Insn::LdaInt(-7),
        Insn::LdaConst(0),
        Insn::LdaConst(1),
        Insn::Star(3),
        Insn::Ldar(3),
        Insn::Mov { src: 3, dst: 40 },
        Insn::LdaThisArg,
        Insn::LdaArg(2),
        Insn::ThrowIfHole(0),
        Insn::JumpIfTrue(20),
        Insn::JumpIfFalse(0),
        Insn::JumpIfNullish(21),
        Insn::JumpIfNotUndefined(22),
        Insn::JumpIfObject(23),
        Insn::JumpIfNotHole(24),
        Insn::JumpIfIntEq {
            reg: 2,
            value: 0,
            target: 25,
        },
        Insn::GetNamed {
            obj: 1,
            name: 0,
            ic: 0,
        },
        Insn::SetNamed {
            obj: 1,
            name: 0,
            ic: 0,
        },
        Insn::LdaGlobal { name: 0, ic: 0 },
        Insn::GetKeyed { obj: 1, ic: 0 },
        Insn::SetKeyed { obj: 1, key: 2 },
        Insn::LdaEnv { depth: 2, slot: 1 },
        Insn::StaEnv { depth: 20, slot: 1 },
        Insn::Call {
            callee: 1,
            this: 2,
            args: 3,
            argc: 1,
        },
        Insn::Binary {
            op: BinOp::Add,
            lhs: 1,
        },
        Insn::BinaryInt {
            op: BinOp::Shl,
            lhs: 1,
            imm: -3,
        },
        Insn::Binary {
            op: BinOp::Exp,
            lhs: 1,
        },
        Insn::BinaryReg {
            op: BinOp::StrictNotEq,
            lhs: 1,
            rhs: 2,
        },
        Insn::BinaryReg {
            op: BinOp::UShr,
            lhs: 1,
            rhs: 2,
        },
        Insn::BinaryInt {
            op: BinOp::LtEq,
            lhs: 1,
            imm: 5000,
        },
        Insn::JumpIfFalse(3),
        Insn::Unary(oxide_js_bytecode::code::UnOp::Inc),
        Insn::Unary(oxide_js_bytecode::code::UnOp::TypeOf),
        Insn::LdaGlobal { name: 0, ic: 0 },
        Insn::Jump(5),
        Insn::Yield,
        Insn::DefineNamed {
            obj: 1,
            name: 0,
            ic: 0,
        },
        Insn::Return,
    ];
    let consts = vec![ConstKind::Number(1.5), ConstKind::Number(f64::NAN)];
    let input = super::templates::Input {
        insns: &insns,
        handlers: &[],
        consts: &consts,
        ics: (0x1000, 1),
        keyed: (0x2000, 1),
        pool: 0x3000,
        calls: 0x4000,
        slot: 0x5000,
        table: 0x6000,
        ops: true,
        stubs: &[true; 128],
        layout: 0x7000,
        ic_kinds: &[oxide_js_vm::ic::kind::EMPTY],
        trace: true,
        int32: true,
    };
    let x = super::templates::translate(x64::X64::new(x64::Abi::SysV, true, 0), &input)
        .expect("x86-64 translation");
    let w = super::templates::translate(
        x64::X64::new(x64::Abi::Win64, false, 0).with_stubs(0b1000_0011),
        &input,
    )
    .expect("Windows translation");
    let a = super::templates::translate(a64::A64::new(true, 0), &input).expect("arm64 translation");
    assert!(x.1.as_deref().is_some_and(|l| l.contains("Return")));
    assert!(a.1.as_deref().is_some_and(|l| l.contains("Return")));
    assert_eq!(a.0.len() % 4, 0);
    // The dispatch table: one entry per instruction and the return.
    assert!(x.0.len() > 4 * (insns.len() + 1));
    assert!(w.0.len() > 4 * (insns.len() + 1));
}
