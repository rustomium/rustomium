//! Fixed-width SIMD (`v128`, the `0xFD` instructions).
//!
//! Validation emits one [`Op::Simd`] per instruction, with its operands
//! placed in consecutive slots starting at `a` (a `v128` takes two slots)
//! and its result at `d`; immediates (lanes, shuffles, memory arguments)
//! are in [`FuncCode::simd`] at index `imm`. The compiled tier translates
//! them to vector code (`oxide-js-jit`'s `wasm::codegen::simd`); this
//! module runs them in the interpreter.
//!
//! Relaxed SIMD (sub-opcodes `0x100`–`0x113`) is deterministic: every
//! instruction has the result x86-64 gives with the instructions engines
//! use there (Chrome's choices), on every host and in both tiers:
//!
//! - `i8x16.relaxed_swizzle`: `pshufb` (an index with its top bit set
//!   gives 0, any other uses its low four bits);
//! - `i32x4.relaxed_trunc_f32x4_s` / `_f64x2_s_zero`: `cvttps2dq` /
//!   `cvttpd2dq` (NaN and out of range give `i32::MIN`); the unsigned
//!   forms saturate like `trunc_sat`;
//! - `relaxed_madd` / `relaxed_nmadd`: fused when the host has FMA
//!   ([`relaxed_fma`]: x86-64 with FMA and AVX, AArch64), else a rounded
//!   multiply then add. This is the one host-dependent choice: it is
//!   fixed per process, and the compiled tier makes the same one;
//! - `relaxed_laneselect`: by the top bit of each mask lane (`pblendvb`,
//!   `blendvps`, `blendvpd`), bitwise for `i16x8`;
//! - `relaxed_min` / `relaxed_max`: `minps` / `maxps` (`a < b ? a : b`,
//!   `a > b ? a : b`, so NaN and ±0 give the second operand);
//! - `i16x8.relaxed_q15mulr_s`: `pmulhrsw` (`i16::MIN * i16::MIN`
//!   wraps to `i16::MIN`);
//! - `relaxed_dot_i8x16_i7x16_s` (and `_add_s`): `pmaddubsw` with the
//!   second operand's bytes unsigned and pairs added with saturation; the
//!   add form then sums pairs to 32 bits and adds (wrapping).

use crate::decode::{Reader, Result};
use crate::interp::{fmax32, fmax64, fmin32, fmin64};
use crate::ir::{FuncCode, Op};
use crate::runtime::Trap;
use crate::types::ValType;
use crate::validate::SimdCx;

/// Immediates of a SIMD instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimdImm {
    /// A lane index.
    Lane(u8),
    /// A shuffle pattern.
    Shuffle([u8; 16]),
    /// A memory argument (offset, memory index) and lane index.
    Mem {
        /// Offset.
        offset: u32,
        /// Memory index.
        mem: u32,
        /// Lane (`load*_lane`, `store*_lane`).
        lane: u8,
        /// The memory is 64-bit (the address is an `i64`).
        wide: bool,
    },
}

/// Operand shapes of the SIMD instructions.
#[derive(Debug, Clone, Copy)]
enum Shape {
    /// `[v128 v128] -> [v128]`
    Bin,
    /// `[v128] -> [v128]`
    Un,
    /// `[v128] -> [i32]`
    Test,
    /// `[v128 i32] -> [v128]`
    Shift,
    /// `[v128 v128 v128] -> [v128]`
    Ternary,
    /// `[t] -> [v128]`
    Splat(ValType),
    /// `[v128] -> [t]` (lane count)
    Extract(ValType, u8),
    /// `[v128 t] -> [v128]` (lane count)
    Replace(ValType, u8),
    /// `[i32] -> [v128]` (access size)
    Load(u32),
    /// `[i32 v128] -> [v128]` (access size; lanes = 16 / size)
    LoadLane(u32),
    /// `[i32 v128] -> []`
    Store,
    /// `[i32 v128] -> []` (access size)
    StoreLane(u32),
}

fn shape(sub: u32) -> Option<Shape> {
    use Shape::*;
    use ValType::*;
    Some(match sub {
        0 => Load(16),
        1..=6 => Load(8),
        7 => Load(1),
        8 => Load(2),
        9 => Load(4),
        10 => Load(8),
        11 => Store,
        14 => Bin,
        15..=17 => Splat(I32),
        18 => Splat(I64),
        19 => Splat(F32),
        20 => Splat(F64),
        21 | 22 => Extract(I32, 16),
        23 => Replace(I32, 16),
        24 | 25 => Extract(I32, 8),
        26 => Replace(I32, 8),
        27 => Extract(I32, 4),
        28 => Replace(I32, 4),
        29 => Extract(I64, 2),
        30 => Replace(I64, 2),
        31 => Extract(F32, 4),
        32 => Replace(F32, 4),
        33 => Extract(F64, 2),
        34 => Replace(F64, 2),
        35..=76 => Bin,
        77 => Un,
        78..=81 => Bin,
        82 => Ternary,
        83 => Test,
        84 => LoadLane(1),
        85 => LoadLane(2),
        86 => LoadLane(4),
        87 => LoadLane(8),
        88 => StoreLane(1),
        89 => StoreLane(2),
        90 => StoreLane(4),
        91 => StoreLane(8),
        92 => Load(4),
        93 => Load(8),
        94..=98 => Un,
        99 | 100 => Test,
        101 | 102 => Bin,
        103..=106 => Un,
        107..=109 => Shift,
        110..=115 => Bin,
        116 | 117 => Un,
        118..=121 => Bin,
        122 => Un,
        123 => Bin,
        124..=129 => Un,
        130 => Bin,
        131 | 132 => Test,
        133 | 134 => Bin,
        135..=138 => Un,
        139..=141 => Shift,
        142..=147 => Bin,
        148 => Un,
        149..=153 | 155..=159 => Bin,
        160 | 161 => Un,
        163 | 164 => Test,
        167..=170 => Un,
        171..=173 => Shift,
        174 | 177 | 181..=186 | 188..=191 => Bin,
        192 | 193 => Un,
        195 | 196 => Test,
        199..=202 => Un,
        203..=205 => Shift,
        206 | 209 | 213..=223 => Bin,
        224 | 225 | 227 => Un,
        228..=235 => Bin,
        236 | 237 | 239 => Un,
        240..=247 => Bin,
        248..=255 => Un,
        // relaxed SIMD
        256..=275 if !relaxed_enabled() => return None,
        256 => Bin,
        257..=260 => Un,
        261..=268 => Ternary,
        269..=274 => Bin,
        275 => Ternary,
        _ => return None,
    })
}

/// Validates and compiles SIMD instruction `sub`.
pub(crate) fn compile(cx: &mut impl SimdCx, r: &mut Reader<'_>, sub: u32) -> Result<()> {
    use ValType::{I32, V128};
    let op = sub as u16;
    match sub {
        12 => {
            let v = r.v128()?;
            let idx = cx.add_v128(v);
            let d = cx.push_ty(V128);
            cx.emit_op(Op::ConstV128 { d, idx });
            return Ok(());
        }
        13 => {
            let mut lanes = [0u8; 16];
            for l in &mut lanes {
                *l = r.u8()?;
                if *l >= 32 {
                    return cx.fail_at("invalid lane index");
                }
            }
            let imm = cx.add_imm(SimdImm::Shuffle(lanes));
            let a = cx.pop_contig(&[V128, V128])?;
            let d = cx.push_ty(V128);
            cx.emit_op(Op::Simd { op, d, a, imm });
            return Ok(());
        }
        _ => {}
    }
    let Some(s) = shape(sub) else {
        return cx.fail_at("illegal opcode");
    };
    fn lane<C: SimdCx>(r: &mut Reader<'_>, cx: &C, lanes: u8) -> Result<u8> {
        let l = r.u8()?;
        if l >= lanes {
            return cx.fail_at("invalid lane index");
        }
        Ok(l)
    }
    match s {
        Shape::Bin | Shape::Un | Shape::Test | Shape::Shift | Shape::Ternary => {
            let (ins, out): (&[ValType], ValType) = match s {
                Shape::Bin => (&[V128, V128], V128),
                Shape::Un => (&[V128], V128),
                Shape::Test => (&[V128], I32),
                Shape::Shift => (&[V128, I32], V128),
                _ => (&[V128, V128, V128], V128),
            };
            let a = cx.pop_contig(ins)?;
            let d = cx.push_ty(out);
            cx.emit_op(Op::Simd { op, d, a, imm: 0 });
        }
        Shape::Splat(t) => {
            let a = cx.pop_contig(&[t])?;
            let d = cx.push_ty(V128);
            cx.emit_op(Op::Simd { op, d, a, imm: 0 });
        }
        Shape::Extract(t, n) => {
            let l = lane(r, cx, n)?;
            let imm = cx.add_imm(SimdImm::Lane(l));
            let a = cx.pop_contig(&[V128])?;
            let d = cx.push_ty(t);
            cx.emit_op(Op::Simd { op, d, a, imm });
        }
        Shape::Replace(t, n) => {
            let l = lane(r, cx, n)?;
            let imm = cx.add_imm(SimdImm::Lane(l));
            let a = cx.pop_contig(&[V128, t])?;
            let d = cx.push_ty(V128);
            cx.emit_op(Op::Simd { op, d, a, imm });
        }
        Shape::Load(_) | Shape::LoadLane(_) | Shape::Store | Shape::StoreLane(_) => {
            let natural = match s {
                Shape::Load(n) | Shape::LoadLane(n) | Shape::StoreLane(n) => n,
                _ => 16,
            };
            let (offset, mem, wide) = cx.memarg_for(r, natural)?;
            let at = if wide { ValType::I64 } else { I32 };
            let l = match s {
                Shape::LoadLane(n) | Shape::StoreLane(n) => lane(r, cx, (16 / n) as u8)?,
                _ => 0,
            };
            let imm = cx.add_imm(SimdImm::Mem {
                offset,
                mem,
                lane: l,
                wide,
            });
            match s {
                Shape::Load(_) => {
                    let a = cx.pop_contig(&[at])?;
                    let d = cx.push_ty(V128);
                    cx.emit_op(Op::Simd { op, d, a, imm });
                }
                Shape::LoadLane(_) => {
                    let a = cx.pop_contig(&[at, V128])?;
                    let d = cx.push_ty(V128);
                    cx.emit_op(Op::Simd { op, d, a, imm });
                }
                _ => {
                    let a = cx.pop_contig(&[at, V128])?;
                    cx.emit_op(Op::Simd { op, d: a, a, imm });
                }
            }
        }
    }
    Ok(())
}

// ------------------------------------------------------------ lanes

macro_rules! lanes {
    ($get:ident, $put:ident, $t:ty, $n:expr, $sz:expr) => {
        #[inline]
        fn $get(v: u128) -> [$t; $n] {
            let b = v.to_le_bytes();
            let mut out = [<$t>::default(); $n];
            for (i, o) in out.iter_mut().enumerate() {
                let mut a = [0u8; $sz];
                a.copy_from_slice(&b[i * $sz..(i + 1) * $sz]);
                *o = <$t>::from_le_bytes(a);
            }
            out
        }
        #[inline]
        fn $put(a: [$t; $n]) -> u128 {
            let mut b = [0u8; 16];
            for (i, x) in a.iter().enumerate() {
                b[i * $sz..(i + 1) * $sz].copy_from_slice(&x.to_le_bytes());
            }
            u128::from_le_bytes(b)
        }
    };
}

lanes!(i8s, from_i8, i8, 16, 1);
lanes!(i16s, from_i16, i16, 8, 2);
lanes!(i32s, from_i32, i32, 4, 4);
lanes!(i64s, from_i64, i64, 2, 8);
lanes!(f32s, from_f32, f32, 4, 4);
lanes!(f64s, from_f64, f64, 2, 8);

fn map<T: Copy, const N: usize>(a: [T; N], f: impl Fn(T) -> T) -> [T; N] {
    a.map(f)
}

fn zip<T: Copy, const N: usize>(a: [T; N], b: [T; N], f: impl Fn(T, T) -> T) -> [T; N] {
    let mut out = a;
    for i in 0..N {
        out[i] = f(a[i], b[i]);
    }
    out
}

/// A lane-wise comparison: all ones where `f` holds.
macro_rules! cmp {
    ($get:ident, $put:ident, $t:ty, $x:expr, $y:expr, $f:expr) => {{
        let (a, b) = ($get($x), $get($y));
        let mut out = [0 as $t; _];
        for i in 0..a.len() {
            out[i] = if $f(a[i], b[i]) { !0 } else { 0 };
        }
        $put(out)
    }};
}

macro_rules! fcmp {
    ($get:ident, $put:ident, $it:ty, $x:expr, $y:expr, $f:expr) => {{
        let (a, b) = ($get($x), $get($y));
        let mut out = [0 as $it; _];
        for i in 0..a.len() {
            out[i] = if $f(a[i], b[i]) { !0 } else { 0 };
        }
        $put(out)
    }};
}

fn sat_i8(x: i32) -> i8 {
    x.clamp(-128, 127) as i8
}
fn sat_u8(x: i32) -> i8 {
    x.clamp(0, 255) as u8 as i8
}
fn sat_i16(x: i32) -> i16 {
    x.clamp(-32768, 32767) as i16
}
fn sat_u16(x: i32) -> i16 {
    x.clamp(0, 65535) as u16 as i16
}

fn get_v(stack: &[u64], i: usize) -> u128 {
    u128::from(stack[i]) | (u128::from(stack[i + 1]) << 64)
}

fn put_v(stack: &mut [u64], i: usize, v: u128) {
    stack[i] = v as u64;
    stack[i + 1] = (v >> 64) as u64;
}

fn ea(
    addr: u64,
    off: u32,
    size: usize,
    len: usize,
    wide: bool,
) -> std::result::Result<usize, Trap> {
    crate::interp::ea_any(addr, off, size, len, wide)
}

fn read_le(m: &[u8], at: usize, n: usize) -> u128 {
    let mut b = [0u8; 16];
    b[..n].copy_from_slice(&m[at..at + n]);
    u128::from_le_bytes(b)
}

/// The memory index of a SIMD memory instruction (0 for other ops).
pub(crate) fn mem_index(code: &FuncCode, imm: u32, op: u16) -> u32 {
    if matches!(op, 0..=11 | 84..=93)
        && let Some(SimdImm::Mem { mem, .. }) = code.simd.get(imm as usize)
    {
        return *mem;
    }
    0
}

/// Runs SIMD op `op` (operands at `base + a..`, result at `base + d`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn exec(
    op: u16,
    d: u32,
    a: u32,
    imm: u32,
    base: usize,
    stack: &mut [u64],
    code: &FuncCode,
    mem: &mut [u8],
) -> std::result::Result<(), Trap> {
    let (d, a) = (base + d as usize, base + a as usize);
    let imm = code.simd.get(imm as usize).copied();
    let lane = match imm {
        Some(SimdImm::Lane(l)) | Some(SimdImm::Mem { lane: l, .. }) => l as usize,
        _ => 0,
    };
    // Memory instructions.
    if let Some(SimdImm::Mem { offset, wide, .. }) = imm
        && matches!(op, 0..=11 | 84..=93)
    {
        let addr = stack[a];
        let r = match op {
            0 => {
                let e = ea(addr, offset, 16, mem.len(), wide)?;
                read_le(mem, e, 16)
            }
            1..=6 => {
                let e = ea(addr, offset, 8, mem.len(), wide)?;
                let raw = read_le(mem, e, 8);
                let b = raw.to_le_bytes();
                match op {
                    1 => from_i16(std::array::from_fn(|i| i16::from(b[i] as i8))),
                    2 => from_i16(std::array::from_fn(|i| i16::from(b[i]))),
                    3 => from_i32(std::array::from_fn(|i| {
                        i32::from(i16::from_le_bytes([b[2 * i], b[2 * i + 1]]))
                    })),
                    4 => from_i32(std::array::from_fn(|i| {
                        i32::from(u16::from_le_bytes([b[2 * i], b[2 * i + 1]]))
                    })),
                    5 => from_i64(std::array::from_fn(|i| {
                        i64::from(i32::from_le_bytes([
                            b[4 * i],
                            b[4 * i + 1],
                            b[4 * i + 2],
                            b[4 * i + 3],
                        ]))
                    })),
                    _ => from_i64(std::array::from_fn(|i| {
                        i64::from(u32::from_le_bytes([
                            b[4 * i],
                            b[4 * i + 1],
                            b[4 * i + 2],
                            b[4 * i + 3],
                        ]))
                    })),
                }
            }
            7..=10 => {
                let n = 1usize << (op - 7);
                let e = ea(addr, offset, n, mem.len(), wide)?;
                let x = read_le(mem, e, n);
                let mut v = 0u128;
                for i in 0..16 / n {
                    v |= x << (i * n * 8);
                }
                v
            }
            11 => {
                let e = ea(addr, offset, 16, mem.len(), wide)?;
                let v = get_v(stack, a + 1);
                mem[e..e + 16].copy_from_slice(&v.to_le_bytes());
                return Ok(());
            }
            84..=87 => {
                let n = 1usize << (op - 84);
                let e = ea(addr, offset, n, mem.len(), wide)?;
                let x = read_le(mem, e, n);
                let v = get_v(stack, a + 1);
                let shift = lane * n * 8;
                let mask = if n == 16 {
                    !0
                } else {
                    ((1u128 << (n * 8)) - 1) << shift
                };
                (v & !mask) | (x << shift)
            }
            88..=91 => {
                let n = 1usize << (op - 88);
                let e = ea(addr, offset, n, mem.len(), wide)?;
                let v = get_v(stack, a + 1);
                let bytes = (v >> (lane * n * 8)).to_le_bytes();
                mem[e..e + n].copy_from_slice(&bytes[..n]);
                return Ok(());
            }
            92 | 93 => {
                let n = if op == 92 { 4 } else { 8 };
                let e = ea(addr, offset, n, mem.len(), wide)?;
                read_le(mem, e, n)
            }
            _ => unreachable!(),
        };
        put_v(stack, d, r);
        return Ok(());
    }
    let x = || get_v(stack, a);
    let y = || get_v(stack, a + 2);
    let r: u128 = match op {
        // shuffle, swizzle
        13 => {
            let Some(SimdImm::Shuffle(l)) = imm else {
                return Err(Trap::Unreachable);
            };
            let (p, q) = (x().to_le_bytes(), y().to_le_bytes());
            u128::from_le_bytes(std::array::from_fn(|i| {
                let k = l[i] as usize;
                if k < 16 { p[k] } else { q[k - 16] }
            }))
        }
        14 => {
            let (p, q) = (x().to_le_bytes(), y().to_le_bytes());
            u128::from_le_bytes(std::array::from_fn(|i| {
                let k = q[i] as usize;
                if k < 16 { p[k] } else { 0 }
            }))
        }
        // splats
        15 => from_i8([stack[a] as i8; 16]),
        16 => from_i16([stack[a] as i16; 8]),
        17 => from_i32([stack[a] as i32; 4]),
        18 => from_i64([stack[a] as i64; 2]),
        19 => from_i32([stack[a] as u32 as i32; 4]),
        20 => from_i64([stack[a] as i64; 2]),
        // extract lanes (scalar results)
        21..=34 if matches!(op, 21 | 22 | 24 | 25 | 27 | 29 | 31 | 33) => {
            let v = x();
            stack[d] = match op {
                21 => u64::from(i32::from(i8s(v)[lane]) as u32),
                22 => u64::from(i8s(v)[lane] as u8),
                24 => u64::from(i32::from(i16s(v)[lane]) as u32),
                25 => u64::from(i16s(v)[lane] as u16),
                27 => u64::from(i32s(v)[lane] as u32),
                29 => i64s(v)[lane] as u64,
                31 => u64::from(f32s(v)[lane].to_bits()),
                _ => f64s(v)[lane].to_bits(),
            };
            return Ok(());
        }
        // replace lanes
        23 | 26 | 28 | 30 | 32 | 34 => {
            let v = x();
            let s = stack[a + 2];
            match op {
                23 => {
                    let mut l = i8s(v);
                    l[lane] = s as i8;
                    from_i8(l)
                }
                26 => {
                    let mut l = i16s(v);
                    l[lane] = s as i16;
                    from_i16(l)
                }
                28 | 32 => {
                    let mut l = i32s(v);
                    l[lane] = s as i32;
                    from_i32(l)
                }
                _ => {
                    let mut l = i64s(v);
                    l[lane] = s as i64;
                    from_i64(l)
                }
            }
        }
        // comparisons
        35 => cmp!(i8s, from_i8, i8, x(), y(), |a, b| a == b),
        36 => cmp!(i8s, from_i8, i8, x(), y(), |a, b| a != b),
        37 => cmp!(i8s, from_i8, i8, x(), y(), |a, b| a < b),
        38 => cmp!(i8s, from_i8, i8, x(), y(), |a: i8, b: i8| (a as u8)
            < (b as u8)),
        39 => cmp!(i8s, from_i8, i8, x(), y(), |a, b| a > b),
        40 => cmp!(i8s, from_i8, i8, x(), y(), |a: i8, b: i8| (a as u8)
            > (b as u8)),
        41 => cmp!(i8s, from_i8, i8, x(), y(), |a, b| a <= b),
        42 => cmp!(i8s, from_i8, i8, x(), y(), |a: i8, b: i8| (a as u8)
            <= (b as u8)),
        43 => cmp!(i8s, from_i8, i8, x(), y(), |a, b| a >= b),
        44 => cmp!(i8s, from_i8, i8, x(), y(), |a: i8, b: i8| (a as u8)
            >= (b as u8)),
        45 => cmp!(i16s, from_i16, i16, x(), y(), |a, b| a == b),
        46 => cmp!(i16s, from_i16, i16, x(), y(), |a, b| a != b),
        47 => cmp!(i16s, from_i16, i16, x(), y(), |a, b| a < b),
        48 => cmp!(i16s, from_i16, i16, x(), y(), |a: i16, b: i16| (a as u16)
            < (b as u16)),
        49 => cmp!(i16s, from_i16, i16, x(), y(), |a, b| a > b),
        50 => cmp!(i16s, from_i16, i16, x(), y(), |a: i16, b: i16| (a as u16)
            > (b as u16)),
        51 => cmp!(i16s, from_i16, i16, x(), y(), |a, b| a <= b),
        52 => cmp!(i16s, from_i16, i16, x(), y(), |a: i16, b: i16| (a as u16)
            <= (b as u16)),
        53 => cmp!(i16s, from_i16, i16, x(), y(), |a, b| a >= b),
        54 => cmp!(i16s, from_i16, i16, x(), y(), |a: i16, b: i16| (a as u16)
            >= (b as u16)),
        55 => cmp!(i32s, from_i32, i32, x(), y(), |a, b| a == b),
        56 => cmp!(i32s, from_i32, i32, x(), y(), |a, b| a != b),
        57 => cmp!(i32s, from_i32, i32, x(), y(), |a, b| a < b),
        58 => cmp!(i32s, from_i32, i32, x(), y(), |a: i32, b: i32| (a as u32)
            < (b as u32)),
        59 => cmp!(i32s, from_i32, i32, x(), y(), |a, b| a > b),
        60 => cmp!(i32s, from_i32, i32, x(), y(), |a: i32, b: i32| (a as u32)
            > (b as u32)),
        61 => cmp!(i32s, from_i32, i32, x(), y(), |a, b| a <= b),
        62 => cmp!(i32s, from_i32, i32, x(), y(), |a: i32, b: i32| (a as u32)
            <= (b as u32)),
        63 => cmp!(i32s, from_i32, i32, x(), y(), |a, b| a >= b),
        64 => cmp!(i32s, from_i32, i32, x(), y(), |a: i32, b: i32| (a as u32)
            >= (b as u32)),
        65 => fcmp!(f32s, from_i32, i32, x(), y(), |a: f32, b: f32| a == b),
        66 => fcmp!(f32s, from_i32, i32, x(), y(), |a: f32, b: f32| a != b),
        67 => fcmp!(f32s, from_i32, i32, x(), y(), |a: f32, b: f32| a < b),
        68 => fcmp!(f32s, from_i32, i32, x(), y(), |a: f32, b: f32| a > b),
        69 => fcmp!(f32s, from_i32, i32, x(), y(), |a: f32, b: f32| a <= b),
        70 => fcmp!(f32s, from_i32, i32, x(), y(), |a: f32, b: f32| a >= b),
        71 => fcmp!(f64s, from_i64, i64, x(), y(), |a: f64, b: f64| a == b),
        72 => fcmp!(f64s, from_i64, i64, x(), y(), |a: f64, b: f64| a != b),
        73 => fcmp!(f64s, from_i64, i64, x(), y(), |a: f64, b: f64| a < b),
        74 => fcmp!(f64s, from_i64, i64, x(), y(), |a: f64, b: f64| a > b),
        75 => fcmp!(f64s, from_i64, i64, x(), y(), |a: f64, b: f64| a <= b),
        76 => fcmp!(f64s, from_i64, i64, x(), y(), |a: f64, b: f64| a >= b),
        // bitwise
        77 => !x(),
        78 => x() & y(),
        79 => x() & !y(),
        80 => x() | y(),
        81 => x() ^ y(),
        82 => {
            let c = get_v(stack, a + 4);
            (x() & c) | (y() & !c)
        }
        83 => {
            stack[d] = u64::from(x() != 0);
            return Ok(());
        }
        94 => {
            let v = f64s(x());
            from_f32([v[0] as f32, v[1] as f32, 0.0, 0.0])
        }
        95 => {
            let v = f32s(x());
            from_f64([f64::from(v[0]), f64::from(v[1])])
        }
        // i8x16
        96 => from_i8(map(i8s(x()), i8::wrapping_abs)),
        97 => from_i8(map(i8s(x()), i8::wrapping_neg)),
        98 => from_i8(map(i8s(x()), |v| v.count_ones() as i8)),
        99 | 131 | 163 | 195 => {
            let v = x();
            let ok = match op {
                99 => i8s(v).iter().all(|&l| l != 0),
                131 => i16s(v).iter().all(|&l| l != 0),
                163 => i32s(v).iter().all(|&l| l != 0),
                _ => i64s(v).iter().all(|&l| l != 0),
            };
            stack[d] = u64::from(ok);
            return Ok(());
        }
        100 | 132 | 164 | 196 => {
            let v = x();
            let bits: u32 = match op {
                100 => i8s(v)
                    .iter()
                    .enumerate()
                    .map(|(i, &l)| u32::from(l < 0) << i)
                    .sum(),
                132 => i16s(v)
                    .iter()
                    .enumerate()
                    .map(|(i, &l)| u32::from(l < 0) << i)
                    .sum(),
                164 => i32s(v)
                    .iter()
                    .enumerate()
                    .map(|(i, &l)| u32::from(l < 0) << i)
                    .sum(),
                _ => i64s(v)
                    .iter()
                    .enumerate()
                    .map(|(i, &l)| u32::from(l < 0) << i)
                    .sum(),
            };
            stack[d] = u64::from(bits);
            return Ok(());
        }
        101 | 102 => {
            let (p, q) = (i16s(x()), i16s(y()));
            let f = if op == 101 { sat_i8 } else { sat_u8 };
            from_i8(std::array::from_fn(|i| {
                f(i32::from(if i < 8 { p[i] } else { q[i - 8] }))
            }))
        }
        103 => from_f32(map(f32s(x()), f32::ceil)),
        104 => from_f32(map(f32s(x()), f32::floor)),
        105 => from_f32(map(f32s(x()), f32::trunc)),
        106 => from_f32(map(f32s(x()), f32::round_ties_even)),
        107..=109 | 139..=141 | 171..=173 | 203..=205 => {
            let v = x();
            let s = stack[a + 2] as u32;
            match op {
                107 => from_i8(map(i8s(v), |l| l.wrapping_shl(s & 7))),
                108 => from_i8(map(i8s(v), |l| l.wrapping_shr(s & 7))),
                109 => from_i8(map(i8s(v), |l| ((l as u8) >> (s & 7)) as i8)),
                139 => from_i16(map(i16s(v), |l| l.wrapping_shl(s & 15))),
                140 => from_i16(map(i16s(v), |l| l.wrapping_shr(s & 15))),
                141 => from_i16(map(i16s(v), |l| ((l as u16) >> (s & 15)) as i16)),
                171 => from_i32(map(i32s(v), |l| l.wrapping_shl(s & 31))),
                172 => from_i32(map(i32s(v), |l| l.wrapping_shr(s & 31))),
                173 => from_i32(map(i32s(v), |l| ((l as u32) >> (s & 31)) as i32)),
                203 => from_i64(map(i64s(v), |l| l.wrapping_shl(s & 63))),
                204 => from_i64(map(i64s(v), |l| l.wrapping_shr(s & 63))),
                _ => from_i64(map(i64s(v), |l| ((l as u64) >> (s & 63)) as i64)),
            }
        }
        110 => from_i8(zip(i8s(x()), i8s(y()), i8::wrapping_add)),
        111 => from_i8(zip(i8s(x()), i8s(y()), i8::saturating_add)),
        112 => from_i8(zip(i8s(x()), i8s(y()), |a, b| {
            (a as u8).saturating_add(b as u8) as i8
        })),
        113 => from_i8(zip(i8s(x()), i8s(y()), i8::wrapping_sub)),
        114 => from_i8(zip(i8s(x()), i8s(y()), i8::saturating_sub)),
        115 => from_i8(zip(i8s(x()), i8s(y()), |a, b| {
            (a as u8).saturating_sub(b as u8) as i8
        })),
        116 => from_f64(map(f64s(x()), f64::ceil)),
        117 => from_f64(map(f64s(x()), f64::floor)),
        118 => from_i8(zip(i8s(x()), i8s(y()), i8::min)),
        119 => from_i8(zip(i8s(x()), i8s(y()), |a, b| (a as u8).min(b as u8) as i8)),
        120 => from_i8(zip(i8s(x()), i8s(y()), i8::max)),
        121 => from_i8(zip(i8s(x()), i8s(y()), |a, b| (a as u8).max(b as u8) as i8)),
        122 => from_f64(map(f64s(x()), f64::trunc)),
        123 => from_i8(zip(i8s(x()), i8s(y()), |a, b| {
            ((u16::from(a as u8) + u16::from(b as u8)).div_ceil(2)) as u8 as i8
        })),
        124..=127 => {
            let v = x();
            match op {
                124 => {
                    let l = i8s(v);
                    from_i16(std::array::from_fn(|i| {
                        i16::from(l[2 * i]) + i16::from(l[2 * i + 1])
                    }))
                }
                125 => {
                    let l = i8s(v);
                    from_i16(std::array::from_fn(|i| {
                        i16::from(l[2 * i] as u8) + i16::from(l[2 * i + 1] as u8)
                    }))
                }
                126 => {
                    let l = i16s(v);
                    from_i32(std::array::from_fn(|i| {
                        i32::from(l[2 * i]) + i32::from(l[2 * i + 1])
                    }))
                }
                _ => {
                    let l = i16s(v);
                    from_i32(std::array::from_fn(|i| {
                        i32::from(l[2 * i] as u16) + i32::from(l[2 * i + 1] as u16)
                    }))
                }
            }
        }
        // i16x8
        128 => from_i16(map(i16s(x()), i16::wrapping_abs)),
        129 => from_i16(map(i16s(x()), i16::wrapping_neg)),
        130 => from_i16(zip(i16s(x()), i16s(y()), |a, b| {
            sat_i16((i32::from(a) * i32::from(b) + 0x4000) >> 15)
        })),
        133 | 134 => {
            let (p, q) = (i32s(x()), i32s(y()));
            let f = if op == 133 { sat_i16 } else { sat_u16 };
            from_i16(std::array::from_fn(|i| {
                f(if i < 4 { p[i] } else { q[i - 4] })
            }))
        }
        135..=138 => {
            let l = i8s(x());
            let off = if op == 136 || op == 138 { 8 } else { 0 };
            if op <= 136 {
                from_i16(std::array::from_fn(|i| i16::from(l[i + off])))
            } else {
                from_i16(std::array::from_fn(|i| i16::from(l[i + off] as u8)))
            }
        }
        142 => from_i16(zip(i16s(x()), i16s(y()), i16::wrapping_add)),
        143 => from_i16(zip(i16s(x()), i16s(y()), i16::saturating_add)),
        144 => from_i16(zip(i16s(x()), i16s(y()), |a, b| {
            (a as u16).saturating_add(b as u16) as i16
        })),
        145 => from_i16(zip(i16s(x()), i16s(y()), i16::wrapping_sub)),
        146 => from_i16(zip(i16s(x()), i16s(y()), i16::saturating_sub)),
        147 => from_i16(zip(i16s(x()), i16s(y()), |a, b| {
            (a as u16).saturating_sub(b as u16) as i16
        })),
        148 => from_f64(map(f64s(x()), f64::round_ties_even)),
        149 => from_i16(zip(i16s(x()), i16s(y()), i16::wrapping_mul)),
        150 => from_i16(zip(i16s(x()), i16s(y()), i16::min)),
        151 => from_i16(zip(i16s(x()), i16s(y()), |a, b| {
            (a as u16).min(b as u16) as i16
        })),
        152 => from_i16(zip(i16s(x()), i16s(y()), i16::max)),
        153 => from_i16(zip(i16s(x()), i16s(y()), |a, b| {
            (a as u16).max(b as u16) as i16
        })),
        155 => from_i16(zip(i16s(x()), i16s(y()), |a, b| {
            ((u32::from(a as u16) + u32::from(b as u16)).div_ceil(2)) as u16 as i16
        })),
        156..=159 => {
            let (p, q) = (i8s(x()), i8s(y()));
            let off = if op == 157 || op == 159 { 8 } else { 0 };
            let signed = op <= 157;
            from_i16(std::array::from_fn(|i| {
                let (u, v) = (p[i + off], q[i + off]);
                if signed {
                    i16::from(u).wrapping_mul(i16::from(v))
                } else {
                    (u16::from(u as u8) * u16::from(v as u8)) as i16
                }
            }))
        }
        // i32x4
        160 => from_i32(map(i32s(x()), i32::wrapping_abs)),
        161 => from_i32(map(i32s(x()), i32::wrapping_neg)),
        167..=170 => {
            let l = i16s(x());
            let off = if op == 168 || op == 170 { 4 } else { 0 };
            if op <= 168 {
                from_i32(std::array::from_fn(|i| i32::from(l[i + off])))
            } else {
                from_i32(std::array::from_fn(|i| i32::from(l[i + off] as u16)))
            }
        }
        174 => from_i32(zip(i32s(x()), i32s(y()), i32::wrapping_add)),
        177 => from_i32(zip(i32s(x()), i32s(y()), i32::wrapping_sub)),
        181 => from_i32(zip(i32s(x()), i32s(y()), i32::wrapping_mul)),
        182 => from_i32(zip(i32s(x()), i32s(y()), i32::min)),
        183 => from_i32(zip(i32s(x()), i32s(y()), |a, b| {
            (a as u32).min(b as u32) as i32
        })),
        184 => from_i32(zip(i32s(x()), i32s(y()), i32::max)),
        185 => from_i32(zip(i32s(x()), i32s(y()), |a, b| {
            (a as u32).max(b as u32) as i32
        })),
        186 => {
            let (p, q) = (i16s(x()), i16s(y()));
            from_i32(std::array::from_fn(|i| {
                (i32::from(p[2 * i]) * i32::from(q[2 * i]))
                    .wrapping_add(i32::from(p[2 * i + 1]) * i32::from(q[2 * i + 1]))
            }))
        }
        188..=191 => {
            let (p, q) = (i16s(x()), i16s(y()));
            let off = if op == 189 || op == 191 { 4 } else { 0 };
            let signed = op <= 189;
            from_i32(std::array::from_fn(|i| {
                let (u, v) = (p[i + off], q[i + off]);
                if signed {
                    i32::from(u).wrapping_mul(i32::from(v))
                } else {
                    (u32::from(u as u16) * u32::from(v as u16)) as i32
                }
            }))
        }
        // i64x2
        192 => from_i64(map(i64s(x()), i64::wrapping_abs)),
        193 => from_i64(map(i64s(x()), i64::wrapping_neg)),
        199..=202 => {
            let l = i32s(x());
            let off = if op == 200 || op == 202 { 2 } else { 0 };
            if op <= 200 {
                from_i64(std::array::from_fn(|i| i64::from(l[i + off])))
            } else {
                from_i64(std::array::from_fn(|i| i64::from(l[i + off] as u32)))
            }
        }
        206 => from_i64(zip(i64s(x()), i64s(y()), i64::wrapping_add)),
        209 => from_i64(zip(i64s(x()), i64s(y()), i64::wrapping_sub)),
        213 => from_i64(zip(i64s(x()), i64s(y()), i64::wrapping_mul)),
        214 => cmp!(i64s, from_i64, i64, x(), y(), |a, b| a == b),
        215 => cmp!(i64s, from_i64, i64, x(), y(), |a, b| a != b),
        216 => cmp!(i64s, from_i64, i64, x(), y(), |a, b| a < b),
        217 => cmp!(i64s, from_i64, i64, x(), y(), |a, b| a > b),
        218 => cmp!(i64s, from_i64, i64, x(), y(), |a, b| a <= b),
        219 => cmp!(i64s, from_i64, i64, x(), y(), |a, b| a >= b),
        220..=223 => {
            let (p, q) = (i32s(x()), i32s(y()));
            let off = if op == 221 || op == 223 { 2 } else { 0 };
            let signed = op <= 221;
            from_i64(std::array::from_fn(|i| {
                let (u, v) = (p[i + off], q[i + off]);
                if signed {
                    i64::from(u).wrapping_mul(i64::from(v))
                } else {
                    (u64::from(u as u32) * u64::from(v as u32)) as i64
                }
            }))
        }
        // f32x4
        224 => from_i32(map(i32s(x()), |l| l & 0x7FFF_FFFF)),
        225 => from_i32(map(i32s(x()), |l| l ^ i32::MIN)),
        227 => from_f32(map(f32s(x()), f32::sqrt)),
        228 => from_f32(zip(f32s(x()), f32s(y()), |a, b| a + b)),
        229 => from_f32(zip(f32s(x()), f32s(y()), |a, b| a - b)),
        230 => from_f32(zip(f32s(x()), f32s(y()), |a, b| a * b)),
        231 => from_f32(zip(f32s(x()), f32s(y()), |a, b| a / b)),
        232 => from_f32(zip(f32s(x()), f32s(y()), fmin32)),
        233 => from_f32(zip(f32s(x()), f32s(y()), fmax32)),
        234 => from_f32(zip(f32s(x()), f32s(y()), |a, b| if b < a { b } else { a })),
        235 => from_f32(zip(f32s(x()), f32s(y()), |a, b| if a < b { b } else { a })),
        // f64x2
        236 => from_i64(map(i64s(x()), |l| l & 0x7FFF_FFFF_FFFF_FFFF)),
        237 => from_i64(map(i64s(x()), |l| l ^ i64::MIN)),
        239 => from_f64(map(f64s(x()), f64::sqrt)),
        240 => from_f64(zip(f64s(x()), f64s(y()), |a, b| a + b)),
        241 => from_f64(zip(f64s(x()), f64s(y()), |a, b| a - b)),
        242 => from_f64(zip(f64s(x()), f64s(y()), |a, b| a * b)),
        243 => from_f64(zip(f64s(x()), f64s(y()), |a, b| a / b)),
        244 => from_f64(zip(f64s(x()), f64s(y()), fmin64)),
        245 => from_f64(zip(f64s(x()), f64s(y()), fmax64)),
        246 => from_f64(zip(f64s(x()), f64s(y()), |a, b| if b < a { b } else { a })),
        247 => from_f64(zip(f64s(x()), f64s(y()), |a, b| if a < b { b } else { a })),
        // conversions
        248 => from_i32(f32s(x()).map(|v| v as i32)),
        249 => from_i32(f32s(x()).map(|v| v as u32 as i32)),
        250 => from_f32(i32s(x()).map(|v| v as f32)),
        251 => from_f32(i32s(x()).map(|v| v as u32 as f32)),
        252 => {
            let v = f64s(x());
            from_i32([v[0] as i32, v[1] as i32, 0, 0])
        }
        253 => {
            let v = f64s(x());
            from_i32([v[0] as u32 as i32, v[1] as u32 as i32, 0, 0])
        }
        254 => {
            let v = i32s(x());
            from_f64([f64::from(v[0]), f64::from(v[1])])
        }
        255 => {
            let v = i32s(x());
            from_f64([f64::from(v[0] as u32), f64::from(v[1] as u32)])
        }
        // relaxed SIMD: the x86-64 behaviour (see `relaxed_fma` for madd)
        256 => {
            // pshufb: an index with the top bit set gives 0, others use
            // their low four bits.
            let (p, q) = (x().to_le_bytes(), y().to_le_bytes());
            u128::from_le_bytes(std::array::from_fn(|i| {
                let k = q[i];
                if k & 0x80 != 0 {
                    0
                } else {
                    p[usize::from(k & 15)]
                }
            }))
        }
        // cvttps2dq, cvttpd2dq: NaN and out-of-range lanes give i32::MIN.
        257 => from_i32(f32s(x()).map(|v| cvtt(f64::from(v)))),
        259 => {
            let v = f64s(x());
            from_i32([cvtt(v[0]), cvtt(v[1]), 0, 0])
        }
        // The unsigned truncations saturate (like `trunc_sat`).
        258 => from_i32(f32s(x()).map(|v| v as u32 as i32)),
        260 => {
            let v = f64s(x());
            from_i32([v[0] as u32 as i32, v[1] as u32 as i32, 0, 0])
        }
        261 | 262 => {
            let (p, q, r) = (f32s(x()), f32s(y()), f32s(get_v(stack, a + 4)));
            let neg = op == 262;
            from_f32(std::array::from_fn(|i| {
                madd32(if neg { -p[i] } else { p[i] }, q[i], r[i])
            }))
        }
        263 | 264 => {
            let (p, q, r) = (f64s(x()), f64s(y()), f64s(get_v(stack, a + 4)));
            let neg = op == 264;
            from_f64(std::array::from_fn(|i| {
                madd64(if neg { -p[i] } else { p[i] }, q[i], r[i])
            }))
        }
        // laneselect: by the top bit of each lane (pblendvb, blendvps,
        // blendvpd), bitwise for i16x8.
        265..=268 => {
            let c = get_v(stack, a + 4);
            let m = match op {
                265 => from_i8(i8s(c).map(|l| l >> 7)),
                266 => c,
                267 => from_i32(i32s(c).map(|l| l >> 31)),
                _ => from_i64(i64s(c).map(|l| l >> 63)),
            };
            (x() & m) | (y() & !m)
        }
        // minps / maxps: the second operand unless the first is strictly
        // smaller (larger).
        269 => from_f32(zip(f32s(x()), f32s(y()), |a, b| if a < b { a } else { b })),
        270 => from_f32(zip(f32s(x()), f32s(y()), |a, b| if a > b { a } else { b })),
        271 => from_f64(zip(f64s(x()), f64s(y()), |a, b| if a < b { a } else { b })),
        272 => from_f64(zip(f64s(x()), f64s(y()), |a, b| if a > b { a } else { b })),
        // pmulhrsw: wraps (0x8000 * 0x8000 gives 0x8000).
        273 => from_i16(zip(i16s(x()), i16s(y()), |a, b| {
            ((i32::from(a) * i32::from(b) + 0x4000) >> 15) as i16
        })),
        // pmaddubsw with the second operand unsigned, saturating; the add
        // form then sums pairs (pmaddwd with ones) and adds.
        274 => from_i16(relaxed_dot(x(), y())),
        275 => {
            let d = relaxed_dot(x(), y());
            let c = i32s(get_v(stack, a + 4));
            from_i32(std::array::from_fn(|i| {
                (i32::from(d[2 * i]) + i32::from(d[2 * i + 1])).wrapping_add(c[i])
            }))
        }
        _ => return Err(Trap::Unreachable),
    };
    put_v(stack, d, r);
    Ok(())
}

// ---------------------------------------------------------- relaxed SIMD

/// Whether relaxed SIMD validates: `OXJS_WASM_RELAXED_SIMD=0` turns it off
/// (diagnostic; modules then fail to validate, as in engines without it,
/// and feature detection picks other code).
fn relaxed_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_WASM_RELAXED_SIMD").is_none_or(|v| v != "0"))
}

/// Whether `relaxed_madd` / `relaxed_nmadd` are fused: when the host has
/// FMA (x86-64 with the FMA extension and AVX, AArch64), as the compiled tier
/// does them; otherwise a rounded multiply and add, in both tiers. Fixed
/// for the process, so every run of a module gets the same results.
pub fn relaxed_fma() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("fma") && std::arch::is_x86_feature_detected!("avx")
    }
    #[cfg(target_arch = "aarch64")]
    {
        true
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        false
    }
}

/// x86-64 `cvttps2dq` / `cvttpd2dq` of one lane: `i32::MIN` when NaN or
/// out of range.
fn cvtt(v: f64) -> i32 {
    if v > -2147483649.0 && v < 2147483648.0 {
        v as i32
    } else {
        i32::MIN
    }
}

fn madd32(a: f32, b: f32, c: f32) -> f32 {
    if relaxed_fma() {
        a.mul_add(b, c)
    } else {
        a * b + c
    }
}

fn madd64(a: f64, b: f64, c: f64) -> f64 {
    if relaxed_fma() {
        a.mul_add(b, c)
    } else {
        a * b + c
    }
}

/// `i16x8.relaxed_dot_i8x16_i7x16_s` as x86-64's `pmaddubsw(b, a)`: lanes
/// of `b` unsigned, of `a` signed, pairs added with saturation.
fn relaxed_dot(a: u128, b: u128) -> [i16; 8] {
    let (p, q) = (i8s(a), i8s(b));
    std::array::from_fn(|i| {
        let m = |j: usize| i32::from(q[j] as u8) * i32::from(p[j]);
        sat_i16(m(2 * i) + m(2 * i + 1))
    })
}
