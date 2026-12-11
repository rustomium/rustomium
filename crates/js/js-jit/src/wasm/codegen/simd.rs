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

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{
    ConstantData, Endianness, InstBuilder, MemFlagsData, Type, Value as V, types,
};
use oxide_js_wasm::ir::FuncCode;
use oxide_js_wasm::simd::SimdImm;
use oxide_js_wasm::types::ValType;

use super::{Tx, flags};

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
            Some(SimdImm::Mem {
                mem: 0,
                wide: false,
                ..
            })
        );
    }
    supported(op)
}

fn is_mem(op: u16) -> bool {
    matches!(op, 0..=11 | 84..=93)
}

/// The instructions translated (memory ones aside).
pub(super) fn supported(op: u16) -> bool {
    // Every instruction: the gaps are unassigned opcodes.
    matches!(op,
        12..=83 | 94..=153 | 155..=161 | 163 | 164 | 167..=174 | 177 | 181..=186
        | 188..=193 | 195 | 196 | 199..=206 | 209 | 213..=225 | 227..=237 | 239..=275)
}

/// Which of Cranelift's x86-64 lookalike instructions the host lowers to
/// one instruction. Relaxed SIMD has the x86-64 results on every host
/// (the interpreter's, see `oxide_js_wasm::simd`): these instructions
/// where they are native, the same results built from portable
/// instructions otherwise.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Relaxed {
    x64: bool,
    pshufb: bool,
    pmulhrsw: bool,
    pmaddubsw: bool,
    blendv: bool,
    /// `relaxed_madd` is fused ([`oxide_js_wasm::simd::relaxed_fma`]).
    fma: bool,
}

/// Tests: build relaxed SIMD from portable instructions on x86-64 too.
#[cfg(test)]
pub(crate) static PORTABLE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn portable() -> bool {
    #[cfg(test)]
    {
        PORTABLE.load(std::sync::atomic::Ordering::Relaxed)
    }
    #[cfg(not(test))]
    {
        false
    }
}

impl Relaxed {
    pub(crate) fn of(isa: &dyn cranelift_codegen::isa::TargetIsa) -> Self {
        let x64 = cfg!(target_arch = "x86_64") && !portable();
        Self {
            x64,
            pshufb: x64 && isa.has_x86_pshufb_lowering(),
            pmulhrsw: x64 && isa.has_x86_pmulhrsw_lowering(),
            pmaddubsw: x64 && isa.has_x86_pmaddubsw_lowering(),
            // The same answer for the three types it is used with.
            blendv: x64 && isa.has_blendv_lowering(I8X16),
            fma: oxide_js_wasm::simd::relaxed_fma(),
        }
    }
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
            // integer comparisons
            35..=64 | 214..=219 => {
                use IntCC::*;
                let (ty, cc) = if op >= 214 {
                    let cc = [
                        Equal,
                        NotEqual,
                        SignedLessThan,
                        SignedGreaterThan,
                        SignedLessThanOrEqual,
                        SignedGreaterThanOrEqual,
                    ][usize::from(op - 214)];
                    (I64X2, cc)
                } else {
                    let cc = [
                        Equal,
                        NotEqual,
                        SignedLessThan,
                        UnsignedLessThan,
                        SignedGreaterThan,
                        UnsignedGreaterThan,
                        SignedLessThanOrEqual,
                        UnsignedLessThanOrEqual,
                        SignedGreaterThanOrEqual,
                        UnsignedGreaterThanOrEqual,
                    ][usize::from((op - 35) % 10)];
                    ([I8X16, I16X8, I32X4][usize::from((op - 35) / 10)], cc)
                };
                let x = self.vget(a, ty);
                let y = self.vget(a + 2, ty);
                self.b.ins().icmp(cc, x, y)
            }
            // float comparisons
            65..=76 => {
                use FloatCC::*;
                let ty = if op < 71 { F32X4 } else { F64X2 };
                let cc = [
                    Equal,
                    NotEqual,
                    LessThan,
                    GreaterThan,
                    LessThanOrEqual,
                    GreaterThanOrEqual,
                ][usize::from((op - 65) % 6)];
                let x = self.vget(a, ty);
                let y = self.vget(a + 2, ty);
                self.b.ins().fcmp(cc, x, y)
            }
            // float unary
            103..=106 | 116 | 117 | 122 | 148 | 224 | 225 | 227 | 236 | 237 | 239 => {
                let ty = match op {
                    103..=106 | 224..=227 => F32X4,
                    _ => F64X2,
                };
                let x = self.vget(a, ty);
                let i = self.b.ins();
                match op {
                    103 | 116 => i.ceil(x),
                    104 | 117 => i.floor(x),
                    105 | 122 => i.trunc(x),
                    106 | 148 => i.nearest(x),
                    224 | 236 => i.fabs(x),
                    225 | 237 => i.fneg(x),
                    _ => i.sqrt(x),
                }
            }
            // float binary
            228..=235 | 240..=247 => {
                let ty = if op < 236 { F32X4 } else { F64X2 };
                let x = self.vget(a, ty);
                let y = self.vget(a + 2, ty);
                match (op - 228) % 12 {
                    0 => self.b.ins().fadd(x, y),
                    1 => self.b.ins().fsub(x, y),
                    2 => self.b.ins().fmul(x, y),
                    3 => self.b.ins().fdiv(x, y),
                    4 => self.b.ins().fmin(x, y),
                    5 => self.b.ins().fmax(x, y),
                    // pmin: y < x ? y : x; pmax: x < y ? y : x (the
                    // shapes Cranelift turns into minps/maxps).
                    6 => {
                        let c = self.b.ins().fcmp(FloatCC::LessThan, y, x);
                        let c = self.cast(c, ty);
                        self.b.ins().bitselect(c, y, x)
                    }
                    _ => {
                        let c = self.b.ins().fcmp(FloatCC::LessThan, x, y);
                        let c = self.cast(c, ty);
                        self.b.ins().bitselect(c, y, x)
                    }
                }
            }
            // conversions
            94 => {
                let x = self.vget(a, F64X2);
                self.b.ins().fvdemote(x)
            }
            95 => {
                let x = self.vget(a, F32X4);
                self.b.ins().fvpromote_low(x)
            }
            248 | 249 => {
                let x = self.vget(a, F32X4);
                if op == 248 {
                    self.b.ins().fcvt_to_sint_sat(I32X4, x)
                } else {
                    self.b.ins().fcvt_to_uint_sat(I32X4, x)
                }
            }
            250 | 251 => {
                let x = self.vget(a, I32X4);
                if op == 250 {
                    self.b.ins().fcvt_from_sint(F32X4, x)
                } else {
                    self.b.ins().fcvt_from_uint(F32X4, x)
                }
            }
            252 | 253 => {
                let x = self.vget(a, F64X2);
                let zero = self.vconst(I64X2, 0);
                if op == 252 {
                    let c = self.b.ins().fcvt_to_sint_sat(I64X2, x);
                    self.b.ins().snarrow(c, zero)
                } else {
                    let c = self.b.ins().fcvt_to_uint_sat(I64X2, x);
                    self.b.ins().uunarrow(c, zero)
                }
            }
            254 | 255 => {
                let x = self.vget(a, I32X4);
                if op == 254 {
                    let w = self.b.ins().swiden_low(x);
                    self.b.ins().fcvt_from_sint(F64X2, w)
                } else {
                    let w = self.b.ins().uwiden_low(x);
                    self.b.ins().fcvt_from_uint(F64X2, w)
                }
            }
            // narrowing (signed inputs, saturated)
            101 | 102 | 133 | 134 => {
                let ty = if op < 133 { I16X8 } else { I32X4 };
                let x = self.vget(a, ty);
                let y = self.vget(a + 2, ty);
                if op % 2 == 1 {
                    self.b.ins().snarrow(x, y)
                } else {
                    self.b.ins().unarrow(x, y)
                }
            }
            // extending: low/high, signed/unsigned
            135..=138 | 167..=170 | 199..=202 => {
                let (ty, k) = match op {
                    135..=138 => (I8X16, op - 135),
                    167..=170 => (I16X8, op - 167),
                    _ => (I32X4, op - 199),
                };
                let x = self.vget(a, ty);
                self.widen(x, k)
            }
            // extended multiplication
            156..=159 | 188..=191 | 220..=223 => {
                let (ty, k) = match op {
                    156..=159 => (I8X16, op - 156),
                    188..=191 => (I16X8, op - 188),
                    _ => (I32X4, op - 220),
                };
                let x = self.vget(a, ty);
                let y = self.vget(a + 2, ty);
                let wx = self.widen(x, k);
                let wy = self.widen(y, k);
                self.b.ins().imul(wx, wy)
            }
            // i32x4.dot_i16x8_s: the shape Cranelift turns into pmaddwd.
            186 => {
                let x = self.vget(a, I16X8);
                let y = self.vget(a + 2, I16X8);
                let xl = self.b.ins().swiden_low(x);
                let yl = self.b.ins().swiden_low(y);
                let lo = self.b.ins().imul(xl, yl);
                let xh = self.b.ins().swiden_high(x);
                let yh = self.b.ins().swiden_high(y);
                let hi = self.b.ins().imul(xh, yh);
                self.b.ins().iadd_pairwise(lo, hi)
            }
            // all_true, bitmask
            99 | 131 | 163 | 195 => {
                let x = self.vget(a, int_view(op));
                let r = self.b.ins().vall_true(x);
                let r = self.b.ins().uextend(types::I32, r);
                self.set(d, ValType::I32, r);
                return;
            }
            100 | 132 | 164 | 196 => {
                let x = self.vget(a, int_view(op));
                let r = self.b.ins().vhigh_bits(types::I32, x);
                self.set(d, ValType::I32, r);
                return;
            }
            // extadd_pairwise (the shape Cranelift turns into pmaddubsw /
            // pmaddwd with constant ones)
            124..=127 => {
                let ty = if op < 126 { I8X16 } else { I16X8 };
                let x = self.vget(a, ty);
                let signed = op.is_multiple_of(2);
                let lo = self.widen(x, if signed { 0 } else { 2 });
                let hi = self.widen(x, if signed { 1 } else { 3 });
                self.b.ins().iadd_pairwise(lo, hi)
            }
            130 => {
                let x = self.vget(a, I16X8);
                let y = self.vget(a + 2, I16X8);
                self.b.ins().sqmul_round_sat(x, y)
            }
            256..=275 => self.relaxed(op, a),
            _ => unreachable!("SIMD op {op} not compiled"),
        };
        self.vset(d, r);
    }

    /// Relaxed SIMD instruction `op` on operands from `a`, with the
    /// interpreter's (x86-64) results.
    fn relaxed(&mut self, op: u16, a: u32) -> V {
        let rx = self.info.relaxed;
        match op {
            // swizzle as pshufb: index lanes with the top bit set give 0,
            // the others use their low four bits.
            256 => {
                let x = self.vget(a, I8X16);
                let y = self.vget(a + 2, I8X16);
                if rx.pshufb {
                    self.b.ins().x86_pshufb(x, y)
                } else {
                    let m = self.vconst(I8X16, 0x8F8F_8F8F_8F8F_8F8F_8F8F_8F8F_8F8F_8F8F);
                    let y = self.b.ins().band(y, m);
                    self.b.ins().swizzle(x, y)
                }
            }
            // trunc f32x4_s, f64x2_s_zero as cvttps2dq / cvttpd2dq: i32::MIN
            // for NaN and out-of-range lanes.
            257 | 259 => {
                let f64x2 = op == 259;
                let x = self.vget(a, if f64x2 { F64X2 } else { F32X4 });
                if rx.x64 {
                    if f64x2 {
                        let c = self.b.ins().x86_cvtt2dq(I64X2, x);
                        let zero = self.vconst(I64X2, 0);
                        return self.b.ins().snarrow(c, zero);
                    }
                    let c = self.b.ins().x86_cvtt2dq(I32X4, x);
                    return c;
                }
                let (lo, hi) = if f64x2 {
                    let lo = self.vconst(F64X2, splat64((-2147483649.0f64).to_bits()));
                    let hi = self.vconst(F64X2, splat64(2147483648.0f64.to_bits()));
                    (lo, hi)
                } else {
                    let lo = self.vconst(F32X4, splat32((-2147483648.0f32).to_bits()));
                    let hi = self.vconst(F32X4, splat32(2147483648.0f32.to_bits()));
                    (lo, hi)
                };
                let (cl, ch) = if f64x2 {
                    (FloatCC::GreaterThan, FloatCC::LessThan)
                } else {
                    (FloatCC::GreaterThanOrEqual, FloatCC::LessThan)
                };
                let above = self.b.ins().fcmp(cl, x, lo);
                let below = self.b.ins().fcmp(ch, x, hi);
                let ok = self.b.ins().band(above, below);
                let min = self.vconst(I32X4, splat32(0x8000_0000));
                let (c, ok) = if f64x2 {
                    let c = self.b.ins().fcvt_to_sint_sat(I64X2, x);
                    let zero = self.vconst(I64X2, 0);
                    let c = self.b.ins().snarrow(c, zero);
                    // The mask's two 64-bit lanes as the low two 32-bit
                    // ones; the high two all ones (they keep `c`'s zeros).
                    let ok = self.cast(ok, I8X16);
                    let ones = self.vconst(I8X16, u128::MAX);
                    let mut l = [16u8; 16];
                    l[..4].copy_from_slice(&[0, 1, 2, 3]);
                    l[4..8].copy_from_slice(&[8, 9, 10, 11]);
                    let lanes = self.b.func.dfg.immediates.push(ConstantData::from(&l[..]));
                    let ok = self.b.ins().shuffle(ok, ones, lanes);
                    (c, self.cast(ok, I32X4))
                } else {
                    (self.b.ins().fcvt_to_sint_sat(I32X4, x), ok)
                };

                self.b.ins().bitselect(ok, c, min)
            }
            // The unsigned truncations saturate.
            258 => {
                let x = self.vget(a, F32X4);

                self.b.ins().fcvt_to_uint_sat(I32X4, x)
            }
            260 => {
                let x = self.vget(a, F64X2);
                let zero = self.vconst(I64X2, 0);
                let c = self.b.ins().fcvt_to_uint_sat(I64X2, x);

                self.b.ins().uunarrow(c, zero)
            }
            // madd / nmadd: fused when the host has FMA.
            261..=264 => {
                let ty = if op < 263 { F32X4 } else { F64X2 };
                let x = self.vget(a, ty);
                let y = self.vget(a + 2, ty);
                let z = self.vget(a + 4, ty);
                let x = if op.is_multiple_of(2) {
                    self.b.ins().fneg(x)
                } else {
                    x
                };

                if rx.fma {
                    self.b.ins().fma(x, y, z)
                } else {
                    let m = self.b.ins().fmul(x, y);
                    self.b.ins().fadd(m, z)
                }
            }
            // laneselect: by the top bit of each mask lane (pblendvb,
            // blendvps, blendvpd); bitwise for i16x8.
            265..=268 => {
                let ty = [I8X16, I16X8, I32X4, I64X2][usize::from(op - 265)];
                let x = self.vget(a, ty);
                let y = self.vget(a + 2, ty);
                let c = self.vget(a + 4, ty);

                if op == 266 {
                    self.b.ins().bitselect(c, x, y)
                } else if rx.blendv {
                    self.b.ins().blendv(c, x, y)
                } else {
                    let bits = i64::from(ty.lane_bits()) - 1;
                    let c = self.b.ins().sshr_imm_u(c, bits);
                    self.b.ins().bitselect(c, x, y)
                }
            }
            // min / max as minps / maxps: `a < b ? a : b`, `a > b ? a : b`
            // (the shapes Cranelift turns into those instructions).
            269..=272 => {
                let ty = if op < 271 { F32X4 } else { F64X2 };
                let x = self.vget(a, ty);
                let y = self.vget(a + 2, ty);
                let c = if op % 2 == 1 {
                    self.b.ins().fcmp(FloatCC::LessThan, x, y)
                } else {
                    self.b.ins().fcmp(FloatCC::LessThan, y, x)
                };
                let c = self.cast(c, ty);

                self.b.ins().bitselect(c, x, y)
            }
            // q15mulr as pmulhrsw: wraps where sqmul_round_sat saturates
            // (i16::MIN * i16::MIN).
            273 => {
                let x = self.vget(a, I16X8);
                let y = self.vget(a + 2, I16X8);

                if rx.pmulhrsw {
                    self.b.ins().x86_pmulhrsw(x, y)
                } else {
                    let r = self.b.ins().sqmul_round_sat(x, y);
                    let min = self.vconst(I16X8, splat16(0x8000));
                    let mx = self.b.ins().icmp(IntCC::Equal, x, min);
                    let my = self.b.ins().icmp(IntCC::Equal, y, min);
                    let both = self.b.ins().band(mx, my);
                    self.b.ins().bitselect(both, min, r)
                }
            }
            // dot as pmaddubsw with the second operand unsigned (pairs
            // added with saturation); the add form then sums pairs and
            // adds (wrapping).
            274 | 275 => {
                let x = self.vget(a, I8X16);
                let y = self.vget(a + 2, I8X16);
                let dot = if rx.pmaddubsw {
                    // Lowers to `pmaddubsw y, x`: y unsigned.
                    self.b.ins().x86_pmaddubsw(x, y)
                } else {
                    // Even bytes to the low half, odd ones to the high.
                    let mut l = [0u8; 16];
                    for (i, v) in l.iter_mut().enumerate() {
                        *v = if i < 8 {
                            2 * i as u8
                        } else {
                            2 * (i as u8 - 8) + 1
                        };
                    }
                    let mask = self.b.func.dfg.immediates.push(ConstantData::from(&l[..]));
                    let xs = self.b.ins().shuffle(x, x, mask);
                    let ys = self.b.ins().shuffle(y, y, mask);
                    let xe = self.b.ins().swiden_low(xs);
                    let xo = self.b.ins().swiden_high(xs);
                    let ye = self.b.ins().uwiden_low(ys);
                    let yo = self.b.ins().uwiden_high(ys);
                    let pe = self.b.ins().imul(xe, ye);
                    let po = self.b.ins().imul(xo, yo);
                    self.b.ins().sadd_sat(pe, po)
                };
                if op == 274 {
                    return dot;
                }
                let lo = self.b.ins().swiden_low(dot);
                let hi = self.b.ins().swiden_high(dot);
                let sums = self.b.ins().iadd_pairwise(lo, hi);
                let c = self.vget(a + 4, I32X4);

                self.b.ins().iadd(sums, c)
            }
            _ => unreachable!("relaxed SIMD op {op}"),
        }
    }

    /// Widens half of `x`: `k` = 0 low signed, 1 high signed, 2 low
    /// unsigned, 3 high unsigned (the order of the wasm instructions).
    fn widen(&mut self, x: V, k: u16) -> V {
        let i = self.b.ins();
        match k {
            0 => i.swiden_low(x),
            1 => i.swiden_high(x),
            2 => i.uwiden_low(x),
            _ => i.uwiden_high(x),
        }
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
        let (p, o) = self.mem_addr(a, offset, size);
        let (mf, vf) = (self.hflags(types::I64), self.hflags(I8X16));
        let r = match op {
            0 => self.b.ins().load(I8X16, vf, p, o),
            1 => self.b.ins().sload8x8(vf, p, o),
            2 => self.b.ins().uload8x8(vf, p, o),
            3 => self.b.ins().sload16x4(vf, p, o),
            4 => self.b.ins().uload16x4(vf, p, o),
            5 => self.b.ins().sload32x2(vf, p, o),
            6 => self.b.ins().uload32x2(vf, p, o),
            7..=10 => {
                let (t, ty) = lane_types(op - 7);
                let s = self.b.ins().load(t, mf, p, o);
                self.b.ins().splat(ty, s)
            }
            11 => {
                let v = self.vget(a + 1, I8X16);
                self.b.ins().store(vf, v, p, o);
                return;
            }
            84..=87 => {
                let (t, ty) = lane_types(op - 84);
                let s = self.b.ins().load(t, mf, p, o);
                let v = self.vget(a + 1, ty);
                self.b.ins().insertlane(v, s, lane)
            }
            88..=91 => {
                let (_, ty) = lane_types(op - 88);
                let v = self.vget(a + 1, ty);
                let s = self.b.ins().extractlane(v, lane);
                self.b.ins().store(mf, s, p, o);
                return;
            }
            92 => {
                let s = self.b.ins().load(types::I32, mf, p, o);
                self.b.ins().scalar_to_vector(I32X4, s)
            }
            _ => {
                let s = self.b.ins().load(types::I64, mf, p, o);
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

/// `x` in every 16-bit lane.
fn splat16(x: u16) -> u128 {
    u128::from(x) * 0x0001_0001_0001_0001_0001_0001_0001_0001
}

/// `x` in every 32-bit lane.
fn splat32(x: u32) -> u128 {
    u128::from(x) * 0x0000_0001_0000_0001_0000_0001_0000_0001
}

/// `x` in both 64-bit lanes.
fn splat64(x: u64) -> u128 {
    u128::from(x) * ((1u128 << 64) | 1)
}
