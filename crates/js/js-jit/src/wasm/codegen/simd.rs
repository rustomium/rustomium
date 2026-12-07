//! Fixed-width SIMD (`v128`, the `0xFD` instructions) → Cranelift vector
//! code.
//!
//! A `v128` lives in an `I8X16` variable; each instruction bitcasts its
//! operands to the lane view it works on (`I16X8`, `F32X4`, ...: free on
//! the hosts we compile for) and its result back. Operands of
//! `Op::Simd` are in consecutive slots from `a` (a `v128` takes two),
//! immediates in `FuncCode::simd`; opcode numbers are the instructions'
//! `0xFD` sub-opcodes (see `oxide_js_wasm::simd`). Memory instructions are
//! bounds-checked like scalar ones (alignment hints are ignored, accesses
//! are unaligned).
//!
//! Every instruction maps to Cranelift instructions (the same sequences
//! Wasmtime emits, which Cranelift's x64 and aarch64 backends recognize):
//! no helper calls.

use cranelift_codegen::ir::{
    ConstantData, Endianness, InstBuilder, MemFlagsData, Type, Value as V, types,
};
use oxide_js_wasm::ir::FuncCode;
use oxide_js_wasm::simd::SimdImm;
use oxide_js_wasm::types::ValType;

use super::{Tx, flags, vflags};

const I8X16: Type = types::I8X16;
const I16X8: Type = types::I16X8;
const I32X4: Type = types::I32X4;
const I64X2: Type = types::I64X2;
const F32X4: Type = types::F32X4;
const F64X2: Type = types::F64X2;

/// Whether SIMD instruction `op` (immediate `imm`) of `code` is compiled.
pub(super) fn compilable(code: &FuncCode, op: u16, imm: u32) -> bool {
    if is_mem(op) {
        return matches!(
            code.simd.get(imm as usize),
            Some(SimdImm::Mem { mem: 0, .. })
        );
    }
    supported(op)
}

fn is_mem(op: u16) -> bool {
    matches!(op, 0..=11 | 84..=93)
}

/// The instructions translated (memory ones aside).
pub(super) fn supported(op: u16) -> bool {
    matches!(op,
        12..=34 | 77..=83 | 96..=98 | 107..=115 | 118..=121 | 123 | 128 | 129
        | 139..=147 | 149..=153 | 155 | 160 | 161 | 171..=174 | 177 | 181..=185
        | 192 | 193 | 203..=206 | 209 | 213)
}

/// Bitcast flags between vector views (lane counts may differ).
fn le() -> MemFlagsData {
    MemFlagsData::new().with_endianness(Endianness::Little)
}

impl Tx<'_, '_> {
    pub(super) fn vconst(&mut self, ty: Type, bits: u128) -> V {
        let c = self
            .b
            .func
            .dfg
            .constants
            .insert(ConstantData::from(&bits.to_le_bytes()[..]));
        self.b.ins().vconst(ty, c)
    }

    /// `v` viewed as `ty`.
    fn cast(&mut self, v: V, ty: Type) -> V {
        if self.b.func.dfg.value_type(v) == ty {
            v
        } else {
            self.b.ins().bitcast(ty, le(), v)
        }
    }

    /// The `v128` in slot `s`, viewed as `ty`.
    fn vget(&mut self, s: u32, ty: Type) -> V {
        let v = self.get(s, ValType::V128);
        self.cast(v, ty)
    }

    /// Sets the `v128` in slot `s` (any view).
    fn vset(&mut self, s: u32, v: V) {
        let v = self.cast(v, I8X16);
        self.set(s, ValType::V128, v);
    }

    pub(super) fn global_get_v128(&mut self, g: u32) -> V {
        let lo_p = self.global_ptr(g);
        let gs = self
            .b
            .ins()
            .load(super::PTR, flags(), self.ctx, super::rt::OFF_GLOBALS_HI);
        let hi_p = self.b.ins().load(super::PTR, flags(), gs, (g * 8) as i32);
        let lo = self.b.ins().load(types::I64, flags(), lo_p, 0);
        let hi = self.b.ins().load(types::I64, flags(), hi_p, 0);
        let v = self.b.ins().scalar_to_vector(I64X2, lo);
        let v = self.b.ins().insertlane(v, hi, 1);
        self.cast(v, I8X16)
    }

    pub(super) fn global_set_v128(&mut self, g: u32, v: V) {
        let lo_p = self.global_ptr(g);
        let gs = self
            .b
            .ins()
            .load(super::PTR, flags(), self.ctx, super::rt::OFF_GLOBALS_HI);
        let hi_p = self.b.ins().load(super::PTR, flags(), gs, (g * 8) as i32);
        let w = self.cast(v, I64X2);
        let lo = self.b.ins().extractlane(w, 0);
        let hi = self.b.ins().extractlane(w, 1);
        self.b.ins().store(flags(), lo, lo_p, 0);
        self.b.ins().store(flags(), hi, hi_p, 0);
    }

    pub(super) fn simd(&mut self, op: u16, d: u32, a: u32, imm: u32) {
        let imm = self.code.simd.get(imm as usize).copied();
        if is_mem(op) {
            let Some(SimdImm::Mem { offset, lane, .. }) = imm else {
                unreachable!("memory immediate");
            };
            self.simd_mem(op, d, a, offset, lane);
            return;
        }
        let lane = match imm {
            Some(SimdImm::Lane(l)) => l,
            _ => 0,
        };
        let r = match op {
            // shuffle, swizzle
            13 => {
                let Some(SimdImm::Shuffle(l)) = imm else {
                    unreachable!("shuffle immediate");
                };
                let x = self.vget(a, I8X16);
                let y = self.vget(a + 2, I8X16);
                let mask = self.b.func.dfg.immediates.push(ConstantData::from(&l[..]));
                self.b.ins().shuffle(x, y, mask)
            }
            14 => {
                let x = self.vget(a, I8X16);
                let y = self.vget(a + 2, I8X16);
                self.b.ins().swizzle(x, y)
            }
            // splats
            15..=20 => {
                let (t, ty, narrow) = match op {
                    15 => (ValType::I32, I8X16, Some(types::I8)),
                    16 => (ValType::I32, I16X8, Some(types::I16)),
                    17 => (ValType::I32, I32X4, None),
                    18 => (ValType::I64, I64X2, None),
                    19 => (ValType::F32, F32X4, None),
                    _ => (ValType::F64, F64X2, None),
                };
                let mut s = self.get(a, t);
                if let Some(n) = narrow {
                    s = self.b.ins().ireduce(n, s);
                }
                self.b.ins().splat(ty, s)
            }
            // extract lanes
            21 | 22 | 24 | 25 | 27 | 29 | 31 | 33 => {
                let (ty, rt_) = match op {
                    21 | 22 => (I8X16, ValType::I32),
                    24 | 25 => (I16X8, ValType::I32),
                    27 => (I32X4, ValType::I32),
                    29 => (I64X2, ValType::I64),
                    31 => (F32X4, ValType::F32),
                    _ => (F64X2, ValType::F64),
                };
                let x = self.vget(a, ty);
                let mut r = self.b.ins().extractlane(x, lane);
                match op {
                    21 | 24 => r = self.b.ins().sextend(types::I32, r),
                    22 | 25 => r = self.b.ins().uextend(types::I32, r),
                    _ => {}
                }
                self.set(d, rt_, r);
                return;
            }
            // replace lanes
            23 | 26 | 28 | 30 | 32 | 34 => {
                let (ty, t, narrow) = match op {
                    23 => (I8X16, ValType::I32, Some(types::I8)),
                    26 => (I16X8, ValType::I32, Some(types::I16)),
                    28 => (I32X4, ValType::I32, None),
                    30 => (I64X2, ValType::I64, None),
                    32 => (F32X4, ValType::F32, None),
                    _ => (F64X2, ValType::F64, None),
                };
                let x = self.vget(a, ty);
                let mut s = self.get(a + 2, t);
                if let Some(n) = narrow {
                    s = self.b.ins().ireduce(n, s);
                }
                self.b.ins().insertlane(x, s, lane)
            }
            // bitwise
            77 => {
                let x = self.vget(a, I8X16);
                self.b.ins().bnot(x)
            }
            78..=81 => {
                let x = self.vget(a, I8X16);
                let y = self.vget(a + 2, I8X16);
                match op {
                    78 => self.b.ins().band(x, y),
                    79 => self.b.ins().band_not(x, y),
                    80 => self.b.ins().bor(x, y),
                    _ => self.b.ins().bxor(x, y),
                }
            }
            82 => {
                let x = self.vget(a, I8X16);
                let y = self.vget(a + 2, I8X16);
                let c = self.vget(a + 4, I8X16);
                self.b.ins().bitselect(c, x, y)
            }
            83 => {
                let x = self.vget(a, I8X16);
                let r = self.b.ins().vany_true(x);
                let r = self.b.ins().uextend(types::I32, r);
                self.set(d, ValType::I32, r);
                return;
            }
            // lane-wise integer unary
            96 | 128 | 160 | 192 => {
                let x = self.vget(a, int_view(op));
                self.b.ins().iabs(x)
            }
            97 | 129 | 161 | 193 => {
                let x = self.vget(a, int_view(op));
                self.b.ins().ineg(x)
            }
            98 => {
                let x = self.vget(a, I8X16);
                self.b.ins().popcnt(x)
            }
            // shifts (the count is taken modulo the lane width)
            107..=109 | 139..=141 | 171..=173 | 203..=205 => {
                let ty = int_view(op);
                let x = self.vget(a, ty);
                let n = self.get(a + 2, ValType::I32);
                let n = self.b.ins().band_imm_u(n, i64::from(ty.lane_bits() - 1));
                match (op - 107) % 32 {
                    0 => self.b.ins().ishl(x, n),
                    1 => self.b.ins().sshr(x, n),
                    _ => self.b.ins().ushr(x, n),
                }
            }
            // lane-wise integer binary
            110..=115
            | 118..=121
            | 123
            | 142..=147
            | 149..=153
            | 155
            | 174
            | 177
            | 181..=185
            | 206
            | 209
            | 213 => {
                let ty = int_view(op);
                let x = self.vget(a, ty);
                let y = self.vget(a + 2, ty);
                let i = self.b.ins();
                match (op - 110) % 32 {
                    0 => i.iadd(x, y),
                    1 => i.sadd_sat(x, y),
                    2 => i.uadd_sat(x, y),
                    3 => i.isub(x, y),
                    4 => i.ssub_sat(x, y),
                    5 => i.usub_sat(x, y),
                    8 => i.smin(x, y),
                    9 => i.umin(x, y),
                    10 => i.smax(x, y),
                    11 => i.umax(x, y),
                    13 => i.avg_round(x, y),
                    7 => i.imul(x, y),
                    _ => unreachable!("integer op {op}"),
                }
            }
            _ => unreachable!("SIMD op {op} not compiled"),
        };
        self.vset(d, r);
    }

    fn simd_mem(&mut self, op: u16, d: u32, a: u32, offset: u32, lane: u8) {
        let size = match op {
            0 | 11 => 16,
            1..=6 | 10 | 93 => 8,
            7 | 84 | 88 => 1,
            8 | 85 | 89 => 2,
            9 | 86 | 90 | 92 => 4,
            _ => 8,
        };
        let p = self.mem_addr(a, offset, size);
        let mf = flags();
        let r = match op {
            0 => self.b.ins().load(I8X16, vflags(), p, 0),
            1 => self.b.ins().sload8x8(vflags(), p, 0),
            2 => self.b.ins().uload8x8(vflags(), p, 0),
            3 => self.b.ins().sload16x4(vflags(), p, 0),
            4 => self.b.ins().uload16x4(vflags(), p, 0),
            5 => self.b.ins().sload32x2(vflags(), p, 0),
            6 => self.b.ins().uload32x2(vflags(), p, 0),
            7..=10 => {
                let (t, ty) = lane_types(op - 7);
                let s = self.b.ins().load(t, mf, p, 0);
                self.b.ins().splat(ty, s)
            }
            11 => {
                let v = self.vget(a + 1, I8X16);
                self.b.ins().store(vflags(), v, p, 0);
                return;
            }
            84..=87 => {
                let (t, ty) = lane_types(op - 84);
                let s = self.b.ins().load(t, mf, p, 0);
                let v = self.vget(a + 1, ty);
                self.b.ins().insertlane(v, s, lane)
            }
            88..=91 => {
                let (_, ty) = lane_types(op - 88);
                let v = self.vget(a + 1, ty);
                let s = self.b.ins().extractlane(v, lane);
                self.b.ins().store(mf, s, p, 0);
                return;
            }
            92 => {
                let s = self.b.ins().load(types::I32, mf, p, 0);
                self.b.ins().scalar_to_vector(I32X4, s)
            }
            _ => {
                let s = self.b.ins().load(types::I64, mf, p, 0);
                self.b.ins().scalar_to_vector(I64X2, s)
            }
        };
        self.vset(d, r);
    }
}

/// Scalar and vector types of lane size `1 << k` bytes.
fn lane_types(k: u16) -> (Type, Type) {
    match k {
        0 => (types::I8, I8X16),
        1 => (types::I16, I16X8),
        2 => (types::I32, I32X4),
        _ => (types::I64, I64X2),
    }
}

/// The integer view of the `i8x16` (96..=127), `i16x8` (128..=159),
/// `i32x4` (160..=191) and `i64x2` (192..=223) instruction groups.
fn int_view(op: u16) -> Type {
    match op {
        0..=127 => I8X16,
        128..=159 => I16X8,
        160..=191 => I32X4,
        _ => I64X2,
    }
}
