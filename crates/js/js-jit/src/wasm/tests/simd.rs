//! Differential tests of compiled SIMD: every `0xFD` instruction runs in a
//! one-function module on many (partly adversarial) inputs, interpreted
//! and compiled, and the results (or traps) must agree. Float results
//! compare NaN lanes as equal (the bits of a NaN result are not fixed by
//! the specification; the spec tests check their class).

use std::rc::Rc;

use oxide_js_vm::Vm;
use oxide_js_wasm::runtime::{ModuleRt, call_func, instantiate};

use super::vm;

const I32: u8 = 0x7F;
const I64: u8 = 0x7E;
const F32: u8 = 0x7D;
const F64: u8 = 0x7C;
const V128: u8 = 0x7B;

fn leb(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let b = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            break;
        }
        out.push(b | 0x80);
    }
}

fn section(out: &mut Vec<u8>, id: u8, body: &[u8]) {
    out.push(id);
    leb(out, body.len() as u32);
    out.extend_from_slice(body);
}

/// A module with one function `(params) -> (results)` whose body is
/// `code` (without the final `end`), and one page of memory starting
/// with `data`, if there is any. (No memory otherwise: the tests make
/// hundreds of thousands of instances, 64 KiB each with one.)
fn module(params: &[u8], results: &[u8], code: &[u8], data: &[u8]) -> Vec<u8> {
    let mut m = vec![0, 97, 115, 109, 1, 0, 0, 0];
    let mut t = vec![1, 0x60];
    leb(&mut t, params.len() as u32);
    t.extend_from_slice(params);
    leb(&mut t, results.len() as u32);
    t.extend_from_slice(results);
    section(&mut m, 1, &t);
    section(&mut m, 3, &[1, 0]);
    if !data.is_empty() {
        section(&mut m, 5, &[1, 0, 1]);
    }
    let mut body = vec![0];
    body.extend_from_slice(code);
    body.push(0x0B);
    let mut c = vec![1];
    leb(&mut c, body.len() as u32);
    c.extend_from_slice(&body);
    section(&mut m, 10, &c);
    if !data.is_empty() {
        let mut d = vec![1, 0, 0x41, 0, 0x0B];
        leb(&mut d, data.len() as u32);
        d.extend_from_slice(data);
        section(&mut m, 11, &d);
    }
    m
}

/// Operand and result types of SIMD instruction `op` (`None`: not an
/// instruction), and the number of lanes of its lane immediate (0: none).
#[allow(clippy::type_complexity)]
fn shape(op: u16) -> Option<(&'static [u8], &'static [u8], u8)> {
    const B: &[u8] = &[V128, V128];
    const U: &[u8] = &[V128];
    const R: &[u8] = &[V128];
    Some(match op {
        13 | 14 => (B, R, 0),
        15..=17 => (&[I32], R, 0),
        18 => (&[I64], R, 0),
        19 => (&[F32], R, 0),
        20 => (&[F64], R, 0),
        21 | 22 => (U, &[I32], 16),
        23 => (&[V128, I32], R, 16),
        24 | 25 => (U, &[I32], 8),
        26 => (&[V128, I32], R, 8),
        27 => (U, &[I32], 4),
        28 => (&[V128, I32], R, 4),
        29 => (U, &[I64], 2),
        30 => (&[V128, I64], R, 2),
        31 => (U, &[F32], 4),
        32 => (&[V128, F32], R, 4),
        33 => (U, &[F64], 2),
        34 => (&[V128, F64], R, 2),
        35..=76 => (B, R, 0),
        77 => (U, R, 0),
        78..=81 => (B, R, 0),
        82 => (&[V128, V128, V128], R, 0),
        83 => (U, &[I32], 0),
        94..=98 => (U, R, 0),
        99 | 100 => (U, &[I32], 0),
        101 | 102 => (B, R, 0),
        103..=106 => (U, R, 0),
        107..=109 => (&[V128, I32], R, 0),
        110..=115 => (B, R, 0),
        116 | 117 => (U, R, 0),
        118..=121 => (B, R, 0),
        122 => (U, R, 0),
        123 => (B, R, 0),
        124..=129 => (U, R, 0),
        130 => (B, R, 0),
        131 | 132 => (U, &[I32], 0),
        133 | 134 => (B, R, 0),
        135..=138 => (U, R, 0),
        139..=141 => (&[V128, I32], R, 0),
        142..=147 => (B, R, 0),
        148 => (U, R, 0),
        149..=153 | 155..=159 => (B, R, 0),
        160 | 161 => (U, R, 0),
        163 | 164 => (U, &[I32], 0),
        167..=170 => (U, R, 0),
        171..=173 => (&[V128, I32], R, 0),
        174 | 177 | 181..=186 | 188..=191 => (B, R, 0),
        192 | 193 => (U, R, 0),
        195 | 196 => (U, &[I32], 0),
        199..=202 => (U, R, 0),
        203..=205 => (&[V128, I32], R, 0),
        206 | 209 | 213..=223 => (B, R, 0),
        224 | 225 | 227 => (U, R, 0),
        228..=235 => (B, R, 0),
        236 | 237 | 239 => (U, R, 0),
        240..=247 => (B, R, 0),
        248..=255 => (U, R, 0),
        256 => (B, R, 0),
        257..=260 => (U, R, 0),
        261..=268 => (&[V128, V128, V128], R, 0),
        269..=274 => (B, R, 0),
        275 => (&[V128, V128, V128], R, 0),
        _ => return None,
    })
}

/// Whether the results of `op` are float lanes (NaN bits may differ):
/// 4 or 2 lanes, or 0.
fn float_lanes(op: u16) -> u8 {
    match op {
        94 | 103..=106 | 224..=235 | 250 | 251 | 261 | 262 | 269 | 270 => 4,
        95 | 116 | 117 | 122 | 148 | 236..=247 | 254 | 255 | 263 | 264 | 271 | 272 => 2,
        _ => 0,
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn pick<T: Copy>(&mut self, xs: &[T]) -> T {
        xs[(self.next() % xs.len() as u64) as usize]
    }

    /// A `v128` operand: random bits, or special lane values.
    fn v128(&mut self) -> u128 {
        const F32S: &[u32] = &[
            0,
            0x8000_0000,
            0x3F80_0000,
            0xBF80_0000,
            0x7F80_0000,
            0xFF80_0000,
            0x7FC0_0000,
            0xFFC0_0000,
            0x7FA0_0001,
            0x4F00_0000,
            0xCF00_0000,
            0x4F80_0000,
            0x3F00_0000,
            0x3FC0_0000,
            0x4020_0000,
            0x0000_0001,
            0x7F7F_FFFF,
            0xC2FE_0000,
            0x4EFF_FFFF,
        ];
        const F64S: &[u64] = &[
            0,
            0x8000_0000_0000_0000,
            0x3FF0_0000_0000_0000,
            0xBFF0_0000_0000_0000,
            0x7FF0_0000_0000_0000,
            0xFFF0_0000_0000_0000,
            0x7FF8_0000_0000_0000,
            0xFFF8_0000_0000_0000,
            0x7FF4_0000_0000_0001,
            0x41E0_0000_0000_0000,
            0xC1E0_0000_0000_0000,
            0x41F0_0000_0000_0000,
            0x41DF_FFFF_FFC0_0000,
            0x3FE0_0000_0000_0000,
            0x3FF8_0000_0000_0000,
            0x4004_0000_0000_0000,
            0x0000_0000_0000_0001,
            0xC1E0_0000_0020_0000,
        ];
        const B8: &[u8] = &[
            0, 1, 2, 0x7F, 0x80, 0x81, 0xFE, 0xFF, 0x10, 0x0F, 0x1F, 0x20,
        ];
        const I16S: &[u16] = &[0, 1, 0x7FFF, 0x8000, 0x8001, 0xFFFF, 0x4000, 0xC000, 0x00FF];
        let mut b = [0u8; 16];
        match self.next() % 6 {
            0 | 1 => {
                let x = u128::from(self.next()) | (u128::from(self.next()) << 64);
                return x;
            }
            2 => {
                for c in b.chunks_mut(4) {
                    c.copy_from_slice(&self.pick(F32S).to_le_bytes());
                }
            }
            3 => {
                for c in b.chunks_mut(8) {
                    c.copy_from_slice(&self.pick(F64S).to_le_bytes());
                }
            }
            4 => {
                for x in &mut b {
                    *x = self.pick(B8);
                }
            }
            _ => {
                for c in b.chunks_mut(2) {
                    c.copy_from_slice(&self.pick(I16S).to_le_bytes());
                }
            }
        }
        u128::from_le_bytes(b)
    }

    /// A scalar operand of type `t` (as a slot).
    fn scalar(&mut self, t: u8) -> u64 {
        let v = self.v128();
        match t {
            I32 | F32 => {
                if self.next().is_multiple_of(4) {
                    u64::from(self.pick(&[
                        0u32,
                        1,
                        7,
                        8,
                        15,
                        16,
                        31,
                        32,
                        33,
                        63,
                        64,
                        65,
                        0xFFFF_FFFF,
                        0x8000_0000,
                    ]))
                } else {
                    v as u32 as u64
                }
            }
            _ => v as u64,
        }
    }
}

/// Runs function 0 of `bytes`, interpreted and compiled, on `slots`; the
/// result slots, or the trap.
fn both(vm: &mut Vm, interp: &Rc<ModuleRt>, jit: &Rc<ModuleRt>, slots: &[u64]) -> [String; 2] {
    [interp, jit].map(|m| {
        let inst = instantiate(vm, m, Vec::new()).expect("instance");
        let f = inst.func(vm, 0);
        let mut s = slots.to_vec();
        match call_func(vm, &f, &mut s) {
            Ok(()) => format!("{s:x?}"),
            Err(oxide_js_wasm::runtime::Exit::Trap(t)) => format!("trap {t:?}"),
            Err(_) => "exception".into(),
        }
    })
}

fn modules(
    bytes: &[u8],
    backend: &dyn oxide_js_wasm::Backend,
    what: &str,
) -> (Rc<ModuleRt>, Rc<ModuleRt>) {
    let interp = ModuleRt::new(bytes).unwrap_or_else(|e| panic!("{what}: invalid: {e:?}"));
    let mut jit = ModuleRt::new(bytes).expect("valid");
    jit.compile_with(backend);
    assert_eq!(jit.compiled_mask, vec![true], "{what}: not compiled");
    (Rc::new(interp), Rc::new(jit))
}

/// Whether result slots `a` and `b` agree for `op` (NaN lanes of float
/// results are equal).
fn agree(op: u16, a: &[u64], b: &[u64]) -> bool {
    match float_lanes(op) {
        4 => (0..4).all(|i| {
            let (x, y) = (
                (a[i / 2] >> (32 * (i % 2))) as u32,
                (b[i / 2] >> (32 * (i % 2))) as u32,
            );
            x == y || f32::from_bits(x).is_nan() && f32::from_bits(y).is_nan()
        }),
        2 => (0..2).all(|i| {
            a[i] == b[i] || f64::from_bits(a[i]).is_nan() && f64::from_bits(b[i]).is_nan()
        }),
        _ => a == b,
    }
}

fn check_op(
    vm: &mut Vm,
    backend: &dyn oxide_js_wasm::Backend,
    rng: &mut Rng,
    op: u16,
    runs: usize,
) {
    let (params, results, lanes) = shape(op).expect("instruction");
    let variants: Vec<Vec<u8>> = if op == 13 {
        (0..24)
            .map(|k| match k {
                0 => (0..16).collect(),
                1 => (16..32).collect(),
                2 => (0..16).map(|i| (i * 2) % 32).collect(),
                3 => (0..16).rev().collect(),
                4 => vec![0; 16],
                _ => (0..16).map(|_| (rng.next() % 32) as u8).collect(),
            })
            .collect()
    } else if lanes > 0 {
        (0..lanes).map(|l| vec![l]).collect()
    } else {
        vec![Vec::new()]
    };
    for imm in variants {
        let mut code = Vec::new();
        for i in 0..params.len() {
            code.push(0x20);
            leb(&mut code, i as u32);
        }
        code.push(0xFD);
        leb(&mut code, u32::from(op));
        code.extend_from_slice(&imm);
        let bytes = module(params, results, &code, &[]);
        let what = format!("op {op} imm {imm:?}");
        let (interp, jit) = modules(&bytes, backend, &what);
        for _ in 0..runs {
            let mut slots = Vec::new();
            for &t in params {
                if t == V128 {
                    let v = rng.v128();
                    slots.push(v as u64);
                    slots.push((v >> 64) as u64);
                } else {
                    slots.push(rng.scalar(t));
                }
            }
            slots.resize(slots.len().max(2), 0);
            let [a, b] = both(vm, &interp, &jit, &slots);
            if a != b {
                // Compare float lanes up to NaN bits.
                let parse = |s: &str| -> Option<Vec<u64>> {
                    s.strip_prefix('[')?
                        .strip_suffix(']')?
                        .split(", ")
                        .map(|x| u64::from_str_radix(x, 16).ok())
                        .collect()
                };
                let ok = match (parse(&a), parse(&b)) {
                    (Some(x), Some(y)) => agree(op, &x, &y),
                    _ => false,
                };
                assert!(ok, "{what} on {slots:x?}: interpreter {a}, compiled {b}");
            }
        }
    }
}

/// Memory instructions: loads at addresses near both ends of the page
/// (traps included), stores read back with `v128.load`.
fn check_mem(vm: &mut Vm, backend: &dyn oxide_js_wasm::Backend, rng: &mut Rng, op: u16) {
    let data: Vec<u8> = (0..64).map(|_| rng.next() as u8).collect();
    let size: u32 = match op {
        0 | 11 => 16,
        1..=6 | 10 | 87 | 91 | 93 => 8,
        7 | 84 | 88 => 1,
        8 | 85 | 89 => 2,
        _ => 4,
    };
    let lanes = match op {
        84..=91 => 16 / size as u8,
        _ => 1,
    };
    for offset in [0u32, 3, 65_520, 65_536] {
        for lane in 0..lanes {
            let mut code = Vec::new();
            let memarg = |code: &mut Vec<u8>| {
                code.push(0);
                leb(code, offset);
            };
            let (params, results): (&[u8], &[u8]) = match op {
                0..=10 | 92 | 93 => {
                    code.extend_from_slice(&[0x20, 0, 0xFD]);
                    leb(&mut code, u32::from(op));
                    memarg(&mut code);
                    (&[I32], &[V128])
                }
                84..=87 => {
                    code.extend_from_slice(&[0x20, 0, 0x20, 1, 0xFD]);
                    leb(&mut code, u32::from(op));
                    memarg(&mut code);
                    code.push(lane);
                    (&[I32, V128], &[V128])
                }
                _ => {
                    // store (lane) at p0 + offset, then v128.load p0 & ~15.
                    code.extend_from_slice(&[0x20, 0, 0x20, 1, 0xFD]);
                    leb(&mut code, u32::from(op));
                    memarg(&mut code);
                    if op != 11 {
                        code.push(lane);
                    }
                    code.extend_from_slice(&[0x41, 0, 0xFD, 0, 0, 0]);
                    (&[I32, V128], &[V128])
                }
            };
            let bytes = module(params, results, &code, &data);
            let what = format!("op {op} offset {offset} lane {lane}");
            let (interp, jit) = modules(&bytes, backend, &what);
            for addr in [
                0u32,
                1,
                5,
                16,
                31,
                48,
                65_519,
                65_520,
                65_528,
                65_532,
                65_535,
                65_536,
                u32::MAX - 3,
            ] {
                let v = rng.v128();
                let slots = [u64::from(addr), v as u64, (v >> 64) as u64];
                let [a, b] = both(vm, &interp, &jit, &slots);
                assert_eq!(a, b, "{what} at {addr}");
            }
        }
    }
}

/// The SIMD instructions checked.
fn ops() -> impl Iterator<Item = u16> {
    (13..=255u16).filter(|&op| shape(op).is_some() && super::super::codegen::simd_op_compiled(op))
}

#[test]
fn simd_ops_match_interpreter() {
    let Some(b) = super::super::backend() else {
        return;
    };
    let mut vm = vm();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for op in ops() {
        check_op(&mut vm, &*b, &mut rng, op, 300);
    }
}

#[test]
fn simd_memory_ops_match_interpreter() {
    let Some(b) = super::super::backend() else {
        return;
    };
    let mut vm = vm();
    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    for op in (0..=11).chain(84..=93) {
        check_mem(&mut vm, &*b, &mut rng, op);
    }
}

/// A module of several functions: `types` (params, results), functions
/// (type, locals `(count, type)`, code without `end`), one mutable `v128`
/// global initialized to `global`.
#[allow(clippy::type_complexity)]
fn module_multi(
    types: &[(&[u8], &[u8])],
    funcs: &[(u8, &[(u32, u8)], &[u8])],
    global: u128,
) -> Vec<u8> {
    let mut m = vec![0, 97, 115, 109, 1, 0, 0, 0];
    let mut t = Vec::new();
    leb(&mut t, types.len() as u32);
    for (params, results) in types {
        t.push(0x60);
        leb(&mut t, params.len() as u32);
        t.extend_from_slice(params);
        leb(&mut t, results.len() as u32);
        t.extend_from_slice(results);
    }
    section(&mut m, 1, &t);
    let mut f = Vec::new();
    leb(&mut f, funcs.len() as u32);
    f.extend(funcs.iter().map(|x| x.0));
    section(&mut m, 3, &f);
    let mut g = vec![1, V128, 1, 0xFD, 12];
    g.extend_from_slice(&global.to_le_bytes());
    g.push(0x0B);
    section(&mut m, 6, &g);
    let mut c = Vec::new();
    leb(&mut c, funcs.len() as u32);
    for (_, locals, code) in funcs {
        let mut body = Vec::new();
        leb(&mut body, locals.len() as u32);
        for &(n, ty) in locals.iter() {
            leb(&mut body, n);
            body.push(ty);
        }
        body.extend_from_slice(code);
        body.push(0x0B);
        leb(&mut c, body.len() as u32);
        c.extend_from_slice(&body);
    }
    section(&mut m, 10, &c);
    m
}

/// `v128` through locals, typed `select`, a global, multiple results,
/// calls between compiled functions and to and from an interpreted one.
#[test]
fn simd_values_flow() {
    let Some(b) = super::super::backend() else {
        return;
    };
    let mut vm = vm();
    let mut rng = Rng(77);
    let f0: &[u8] = &[
        0x20, 0, 0x10, 1, // call 1: v128 i32 v128
        0x21, 3, 0x21, 4, // local.set 3 (v128), local.set 4 (i32)
        0x20, 3, 0xFD, 174, 1, // i32x4.add
        0x24, 0, // global.set 0
        0x23, 0, 0x20, 4, 0x10, 2, // call 2 (interpreted)
        0x20, 1, 0x20, 2, 0x1C, 1, V128, // select (result v128)
    ];
    let f1: &[u8] = &[0x20, 0, 0x20, 0, 0xFD, 83, 0x20, 0, 0xFD, 77];
    let f2: &[u8] = &[
        0xD0, 0x70, 0x1A, // ref.null func, drop: keeps this function interpreted
        0x20, 0, 0x20, 1, 0xFD, 15, 0xFD, 110, // + i8x16.splat(p1)
        0x20, 0, 0x10, 1, 0x1A, 0x1A, // call 1 (compiled), keep its first result
        0xFD, 113, // i8x16.sub
    ];
    let bytes = module_multi(
        &[
            (&[V128, V128, I32], &[V128]),
            (&[V128], &[V128, I32, V128]),
            (&[V128, I32], &[V128]),
        ],
        &[(0, &[(1, V128), (1, I32)], f0), (1, &[], f1), (2, &[], f2)],
        0x0102_0304_0506_0708_090A_0B0C_0D0E_0F10,
    );
    let interp = Rc::new(ModuleRt::new(&bytes).expect("valid"));
    let mut jit = ModuleRt::new(&bytes).expect("valid");
    jit.compile_with(&*b);
    assert_eq!(jit.compiled_mask, vec![true, true, false]);
    let jit = Rc::new(jit);
    for _ in 0..100 {
        let (x, y) = (rng.v128(), rng.v128());
        let slots = [
            x as u64,
            (x >> 64) as u64,
            y as u64,
            (y >> 64) as u64,
            rng.next() % 2,
        ];
        let [r1, r2] = both(&mut vm, &interp, &jit, &slots);
        assert_eq!(r1, r2);
    }
}

#[test]
fn relaxed_simd_matches_interpreter() {
    let Some(b) = super::super::backend() else {
        return;
    };
    let mut vm = vm();
    let mut rng = Rng(0x0F0E_0D0C_0B0A_0908);
    // The x86-64 instructions, then the portable sequences other hosts
    // use (the only test that compiles relaxed SIMD while set).
    use super::super::codegen::simd::PORTABLE;
    use std::sync::atomic::Ordering;
    for portable in [false, true] {
        PORTABLE.store(portable, Ordering::Relaxed);
        for op in 256..=275 {
            check_op(&mut vm, &*b, &mut rng, op, 2000);
        }
    }
    PORTABLE.store(false, Ordering::Relaxed);
}
