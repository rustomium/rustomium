//! The interpreter: runs the internal code of [`crate::ir`].
//!
//! One activation (`run`) runs a call from outside (JS, the compiled
//! tier) and every WebAssembly call it makes to interpreted functions, in
//! any instance, on its own value stack and frame list, without recursion
//! on the native stack. Calls to JS functions and to compiled code leave
//! the activation ("call out"): before that, the activation puts the
//! linear memory it took out of its `ArrayBuffer` back, drops its
//! temporary GC roots and roots the references held in its frames (from
//! the reference maps of the pending calls), since the garbage collector
//! may run while JS code runs.
//!
//! Loop back-edges and calls charge the VM's step budget every [`FUEL`]
//! times, which also checks the interrupt flag (the browser's slow-script
//! stop).

use std::cell::RefCell;
use std::rc::Rc;

use oxide_js_vm::object::Bytes;
use oxide_js_vm::{Throw, Value, Vm};

use crate::gc;
use crate::ir::{BinOp, FuncCode, LoadKind, Op, RETURN, StoreKind, UnOp};
use crate::runtime::{
    Exit, FUEL, FuncInst, FuncKind, InstanceRt, MemoryInst, Trap, call_func, func_from_ref,
    memory_init, ref_object, safepoint, sig_matches, table_copy, table_init,
};
use crate::types::{PAGE_SIZE, StorageType, ValType};

/// Most frames of one activation.
const MAX_FRAMES: usize = 30_000;
/// Most value slots of one activation.
const MAX_SLOTS: usize = 4 << 20;

struct Frame {
    inst: Rc<InstanceRt>,
    /// Defined function index.
    func: u32,
    /// Next op (for suspended frames: after the call op).
    pc: u32,
    /// Slot of the frame's first parameter.
    base: usize,
}

/// The linear memory the activation took out of its buffer.
struct Mem {
    owner: Option<Rc<MemoryInst>>,
    bytes: Bytes,
}

impl Mem {
    /// Takes the memory of `inst` (putting back another one first).
    fn switch(&mut self, vm: &mut Vm, inst: &InstanceRt) {
        let want = inst.mems.first();
        match (&self.owner, want) {
            (Some(a), Some(b)) if Rc::ptr_eq(a, b) => return,
            (None, None) => return,
            _ => {}
        }
        self.release(vm);
        if let Some(m) = want {
            self.bytes = m.take_bytes(vm);
            self.owner = Some(m.clone());
        }
    }

    fn release(&mut self, vm: &mut Vm) {
        if let Some(m) = self.owner.take() {
            m.put_bytes(vm, std::mem::take(&mut self.bytes));
        }
    }
}

thread_local! {
    /// Value stacks of finished activations, reused.
    static POOL: RefCell<Vec<Vec<u64>>> = const { RefCell::new(Vec::new()) };
}

/// Runs defined function `func` of `inst` with the arguments in `slots`
/// (which receive the results).
pub(crate) fn run(
    vm: &mut Vm,
    inst: &Rc<InstanceRt>,
    func: u32,
    slots: &mut [u64],
) -> Result<(), Exit> {
    vm.check_stack()?;
    let code = &inst.module.code[func as usize];
    let mut stack = POOL
        .with(|p| p.borrow_mut().pop())
        .unwrap_or_else(|| Vec::with_capacity(1024));
    let need = (code.frame_slots as usize).max(slots.len());
    stack.clear();
    stack.resize(need.max(256), 0);
    let np = code.param_slots as usize;
    stack[..np].copy_from_slice(&slots[..np]);
    let mut frames = vec![Frame {
        inst: inst.clone(),
        func,
        pc: 0,
        base: 0,
    }];
    let mut mem = Mem {
        owner: None,
        bytes: Bytes::none(),
    };
    mem.switch(vm, inst);
    let mark = vm.root_stack_mark();
    let r = execute(vm, &mut stack, &mut frames, &mut mem, mark);
    mem.release(vm);
    if r.is_ok() {
        let n = slots.len().min(stack.len());
        let nr = inst
            .module
            .func_type(func + inst.num_imported_funcs())
            .result_slots() as usize;
        slots[..nr.min(n)].copy_from_slice(&stack[..nr.min(n)]);
    }
    if stack.capacity() <= 1 << 16 {
        POOL.with(|p| {
            let mut p = p.borrow_mut();
            if p.len() < 8 {
                p.push(stack);
            }
        });
    }
    r
}

/// Roots the references held by the frames (at their pending calls).
fn root_frames(vm: &mut Vm, stack: &[u64], frames: &[Frame]) {
    for f in frames {
        let code = &f.inst.module.code[f.func as usize];
        if !code.uses_refs || f.pc == 0 {
            continue;
        }
        let refs = match code.ops[f.pc as usize - 1] {
            Op::Call { refs, .. } | Op::CallRef { refs, .. } => refs,
            Op::CallIndirect { site, .. } => code.indirect[site as usize].refs,
            _ => 0,
        };
        for &s in code.refmaps[refs as usize].iter() {
            if let Some(v) = ref_object(stack[f.base + s as usize]) {
                vm.root(&v);
            }
        }
    }
}

/// What a call op leads to.
enum Callee {
    /// Push a frame for this interpreted function.
    Frame(Rc<InstanceRt>, u32),
    /// Call out.
    Out(Rc<FuncInst>),
}

fn callee_of(vm: &mut Vm, inst: &Rc<InstanceRt>, f: u32) -> Callee {
    let n = inst.num_imported_funcs();
    if f < n {
        return callee_of_inst(&inst.imports[f as usize]);
    }
    let d = f - n;
    if inst.module.compiled_mask[d as usize] {
        return Callee::Out(inst.func(vm, f));
    }
    Callee::Frame(inst.clone(), d)
}

fn callee_of_inst(fi: &Rc<FuncInst>) -> Callee {
    match &fi.kind {
        FuncKind::Wasm { inst, index } => {
            let d = index - inst.num_imported_funcs();
            if inst.module.compiled_mask[d as usize] {
                Callee::Out(fi.clone())
            } else {
                Callee::Frame(inst.clone(), d)
            }
        }
        FuncKind::Host { .. } => Callee::Out(fi.clone()),
    }
}

#[inline]
fn f32v(x: u64) -> f32 {
    f32::from_bits(x as u32)
}

#[inline]
fn f64v(x: u64) -> f64 {
    f64::from_bits(x)
}

#[inline]
fn of32(x: f32) -> u64 {
    u64::from(x.to_bits())
}

#[inline]
fn of64(x: f64) -> u64 {
    x.to_bits()
}

#[inline]
fn b(x: bool) -> u64 {
    u64::from(x)
}

macro_rules! fminmax {
    ($name:ident, $t:ty, $bits:ty, $is_min:expr) => {
        #[inline]
        pub(crate) fn $name(a: $t, b: $t) -> $t {
            if a.is_nan() || b.is_nan() {
                return a + b;
            }
            if a == b {
                // ±0: min prefers -0, max +0.
                let (x, y) = (a.to_bits(), b.to_bits());
                return <$t>::from_bits(if $is_min { x | y } else { x & y });
            }
            if $is_min == (a < b) { a } else { b }
        }
    };
}

fminmax!(fmin32, f32, u32, true);
fminmax!(fmax32, f32, u32, false);
fminmax!(fmin64, f64, u64, true);
fminmax!(fmax64, f64, u64, false);

/// Evaluates a binary operator.
#[inline(always)]
pub(crate) fn bin(op: BinOp, x: u64, y: u64) -> Result<u64, Trap> {
    use BinOp::*;
    let (a, c) = (x as u32, y as u32);
    Ok(match op {
        I32Eq => b(a == c),
        I32Ne => b(a != c),
        I32LtS => b((a as i32) < (c as i32)),
        I32LtU => b(a < c),
        I32GtS => b((a as i32) > (c as i32)),
        I32GtU => b(a > c),
        I32LeS => b((a as i32) <= (c as i32)),
        I32LeU => b(a <= c),
        I32GeS => b((a as i32) >= (c as i32)),
        I32GeU => b(a >= c),
        I64Eq => b(x == y),
        I64Ne => b(x != y),
        I64LtS => b((x as i64) < (y as i64)),
        I64LtU => b(x < y),
        I64GtS => b((x as i64) > (y as i64)),
        I64GtU => b(x > y),
        I64LeS => b((x as i64) <= (y as i64)),
        I64LeU => b(x <= y),
        I64GeS => b((x as i64) >= (y as i64)),
        I64GeU => b(x >= y),
        F32Eq => b(f32v(x) == f32v(y)),
        F32Ne => b(f32v(x) != f32v(y)),
        F32Lt => b(f32v(x) < f32v(y)),
        F32Gt => b(f32v(x) > f32v(y)),
        F32Le => b(f32v(x) <= f32v(y)),
        F32Ge => b(f32v(x) >= f32v(y)),
        F64Eq => b(f64v(x) == f64v(y)),
        F64Ne => b(f64v(x) != f64v(y)),
        F64Lt => b(f64v(x) < f64v(y)),
        F64Gt => b(f64v(x) > f64v(y)),
        F64Le => b(f64v(x) <= f64v(y)),
        F64Ge => b(f64v(x) >= f64v(y)),
        I32Add => u64::from(a.wrapping_add(c)),
        I32Sub => u64::from(a.wrapping_sub(c)),
        I32Mul => u64::from(a.wrapping_mul(c)),
        I32DivS => {
            if c == 0 {
                return Err(Trap::DivideByZero);
            }
            if a as i32 == i32::MIN && c as i32 == -1 {
                return Err(Trap::IntegerOverflow);
            }
            u64::from(((a as i32) / (c as i32)) as u32)
        }
        I32DivU => {
            if c == 0 {
                return Err(Trap::DivideByZero);
            }
            u64::from(a / c)
        }
        I32RemS => {
            if c == 0 {
                return Err(Trap::DivideByZero);
            }
            u64::from((a as i32).wrapping_rem(c as i32) as u32)
        }
        I32RemU => {
            if c == 0 {
                return Err(Trap::DivideByZero);
            }
            u64::from(a % c)
        }
        I32And => u64::from(a & c),
        I32Or => u64::from(a | c),
        I32Xor => u64::from(a ^ c),
        I32Shl => u64::from(a.wrapping_shl(c)),
        I32ShrS => u64::from((a as i32).wrapping_shr(c) as u32),
        I32ShrU => u64::from(a.wrapping_shr(c)),
        I32Rotl => u64::from(a.rotate_left(c)),
        I32Rotr => u64::from(a.rotate_right(c)),
        I64Add => x.wrapping_add(y),
        I64Sub => x.wrapping_sub(y),
        I64Mul => x.wrapping_mul(y),
        I64DivS => {
            if y == 0 {
                return Err(Trap::DivideByZero);
            }
            if x as i64 == i64::MIN && y as i64 == -1 {
                return Err(Trap::IntegerOverflow);
            }
            ((x as i64) / (y as i64)) as u64
        }
        I64DivU => {
            if y == 0 {
                return Err(Trap::DivideByZero);
            }
            x / y
        }
        I64RemS => {
            if y == 0 {
                return Err(Trap::DivideByZero);
            }
            (x as i64).wrapping_rem(y as i64) as u64
        }
        I64RemU => {
            if y == 0 {
                return Err(Trap::DivideByZero);
            }
            x % y
        }
        I64And => x & y,
        I64Or => x | y,
        I64Xor => x ^ y,
        I64Shl => x.wrapping_shl(y as u32),
        I64ShrS => (x as i64).wrapping_shr(y as u32) as u64,
        I64ShrU => x.wrapping_shr(y as u32),
        I64Rotl => x.rotate_left((y & 63) as u32),
        I64Rotr => x.rotate_right((y & 63) as u32),
        F32Add => of32(f32v(x) + f32v(y)),
        F32Sub => of32(f32v(x) - f32v(y)),
        F32Mul => of32(f32v(x) * f32v(y)),
        F32Div => of32(f32v(x) / f32v(y)),
        F32Min => of32(fmin32(f32v(x), f32v(y))),
        F32Max => of32(fmax32(f32v(x), f32v(y))),
        F32Copysign => u64::from((a & 0x7FFF_FFFF) | (c & 0x8000_0000)),
        F64Add => of64(f64v(x) + f64v(y)),
        F64Sub => of64(f64v(x) - f64v(y)),
        F64Mul => of64(f64v(x) * f64v(y)),
        F64Div => of64(f64v(x) / f64v(y)),
        F64Min => of64(fmin64(f64v(x), f64v(y))),
        F64Max => of64(fmax64(f64v(x), f64v(y))),
        F64Copysign => (x & 0x7FFF_FFFF_FFFF_FFFF) | (y & 0x8000_0000_0000_0000),
    })
}

/// Truncation with traps: `lo < x < hi` must hold (exclusive bounds,
/// exactly representable as f64).
#[inline]
fn trunc_check(x: f64, lo: f64, hi: f64) -> Result<f64, Trap> {
    if x.is_nan() {
        return Err(Trap::InvalidConversion);
    }
    if !(x > lo && x < hi) {
        return Err(Trap::IntegerOverflow);
    }
    Ok(x.trunc())
}

const I32_LO: f64 = -2147483649.0;
const I32_HI: f64 = 2147483648.0;
const U32_HI: f64 = 4294967296.0;
const I64_HI: f64 = 9223372036854775808.0;
const U64_HI: f64 = 18446744073709551616.0;

/// Evaluates a unary operator.
#[inline(always)]
pub(crate) fn un(op: UnOp, x: u64) -> Result<u64, Trap> {
    use UnOp::*;
    let a = x as u32;
    Ok(match op {
        I32Eqz => b(a == 0),
        I64Eqz => b(x == 0),
        I32Clz => u64::from(a.leading_zeros()),
        I32Ctz => u64::from(a.trailing_zeros()),
        I32Popcnt => u64::from(a.count_ones()),
        I64Clz => u64::from(x.leading_zeros()),
        I64Ctz => u64::from(x.trailing_zeros()),
        I64Popcnt => u64::from(x.count_ones()),
        F32Abs => u64::from(a & 0x7FFF_FFFF),
        F32Neg => u64::from(a ^ 0x8000_0000),
        F32Ceil => of32(f32v(x).ceil()),
        F32Floor => of32(f32v(x).floor()),
        F32Trunc => of32(f32v(x).trunc()),
        F32Nearest => of32(f32v(x).round_ties_even()),
        F32Sqrt => of32(f32v(x).sqrt()),
        F64Abs => x & 0x7FFF_FFFF_FFFF_FFFF,
        F64Neg => x ^ 0x8000_0000_0000_0000,
        F64Ceil => of64(f64v(x).ceil()),
        F64Floor => of64(f64v(x).floor()),
        F64Trunc => of64(f64v(x).trunc()),
        F64Nearest => of64(f64v(x).round_ties_even()),
        F64Sqrt => of64(f64v(x).sqrt()),
        I32WrapI64 => u64::from(a),
        I32TruncF32S => u64::from(trunc_check(f64::from(f32v(x)), I32_LO, I32_HI)? as i32 as u32),
        I32TruncF32U => u64::from(trunc_check(f64::from(f32v(x)), -1.0, U32_HI)? as u32),
        I32TruncF64S => u64::from(trunc_check(f64v(x), I32_LO, I32_HI)? as i32 as u32),
        I32TruncF64U => u64::from(trunc_check(f64v(x), -1.0, U32_HI)? as u32),
        I64ExtendI32S => a as i32 as i64 as u64,
        I64ExtendI32U => u64::from(a),
        I64TruncF32S => {
            let v = f64::from(f32v(x));
            if v.is_nan() {
                return Err(Trap::InvalidConversion);
            }
            if !(-I64_HI..I64_HI).contains(&v) {
                return Err(Trap::IntegerOverflow);
            }
            v as i64 as u64
        }
        I64TruncF32U => trunc_check(f64::from(f32v(x)), -1.0, U64_HI)? as u64,
        I64TruncF64S => {
            let v = f64v(x);
            if v.is_nan() {
                return Err(Trap::InvalidConversion);
            }
            if !(-I64_HI..I64_HI).contains(&v) {
                return Err(Trap::IntegerOverflow);
            }
            v as i64 as u64
        }
        I64TruncF64U => trunc_check(f64v(x), -1.0, U64_HI)? as u64,
        F32ConvertI32S => of32(a as i32 as f32),
        F32ConvertI32U => of32(a as f32),
        F32ConvertI64S => of32(x as i64 as f32),
        F32ConvertI64U => of32(x as f32),
        F32DemoteF64 => of32(f64v(x) as f32),
        F64ConvertI32S => of64(f64::from(a as i32)),
        F64ConvertI32U => of64(f64::from(a)),
        F64ConvertI64S => of64(x as i64 as f64),
        F64ConvertI64U => of64(x as f64),
        F64PromoteF32 => of64(f64::from(f32v(x))),
        I32ReinterpretF32 | F32ReinterpretI32 => u64::from(a),
        I64ReinterpretF64 | F64ReinterpretI64 => x,
        I32Extend8S => u64::from(a as i8 as i32 as u32),
        I32Extend16S => u64::from(a as i16 as i32 as u32),
        I64Extend8S => x as i8 as i64 as u64,
        I64Extend16S => x as i16 as i64 as u64,
        I64Extend32S => x as i32 as i64 as u64,
        I32TruncSatF32S => u64::from(f32v(x) as i32 as u32),
        I32TruncSatF32U => u64::from(f32v(x) as u32),
        I32TruncSatF64S => u64::from(f64v(x) as i32 as u32),
        I32TruncSatF64U => u64::from(f64v(x) as u32),
        I64TruncSatF32S => f32v(x) as i64 as u64,
        I64TruncSatF32U => f32v(x) as u64,
        I64TruncSatF64S => f64v(x) as i64 as u64,
        I64TruncSatF64U => f64v(x) as u64,
    })
}

/// The effective address range of an access, or a trap.
#[inline(always)]
fn ea(addr: u64, off: u32, size: usize, len: usize) -> Result<usize, Trap> {
    let e = (addr & 0xFFFF_FFFF) + u64::from(off);
    if e + size as u64 > len as u64 {
        return Err(Trap::MemoryOutOfBounds);
    }
    Ok(e as usize)
}

/// The effective address of an access to a 64-bit memory (`addr` is the
/// whole `i64`), or a trap.
#[inline(always)]
fn ea64(addr: u64, off: u32, size: usize, len: usize) -> Result<usize, Trap> {
    match addr.checked_add(u64::from(off) + size as u64) {
        Some(end) if end <= len as u64 => Ok((addr + u64::from(off)) as usize),
        _ => Err(Trap::MemoryOutOfBounds),
    }
}

/// [`ea`] or [`ea64`].
#[inline(always)]
pub(crate) fn ea_any(
    addr: u64,
    off: u32,
    size: usize,
    len: usize,
    wide: bool,
) -> Result<usize, Trap> {
    if wide {
        ea64(addr, off, size, len)
    } else {
        ea(addr, off, size, len)
    }
}

/// An address or index operand: the whole slot for 64-bit memories and
/// tables, its low 32 bits otherwise.
#[inline(always)]
fn ix(v: u64, wide: bool) -> u64 {
    if wide { v } else { v & 0xFFFF_FFFF }
}

/// `start` as an index if `start + n <= len` (a range of a memory, table or
/// segment), else `None`.
#[inline]
pub(crate) fn span(start: u64, n: u64, len: usize) -> Option<usize> {
    match start.checked_add(n) {
        Some(end) if end <= len as u64 => Some(start as usize),
        _ => None,
    }
}

#[inline(always)]
fn load(k: LoadKind, m: &[u8], addr: u64, off: u32, out: &mut [u64]) -> Result<(), Trap> {
    load_at(k, m, ea(addr, off, k.size() as usize, m.len())?, out);
    Ok(())
}

#[inline(always)]
fn load64(k: LoadKind, m: &[u8], addr: u64, off: u32, out: &mut [u64]) -> Result<(), Trap> {
    load_at(k, m, ea64(addr, off, k.size() as usize, m.len())?, out);
    Ok(())
}

/// A load at a checked address.
#[inline(always)]
fn load_at(k: LoadKind, m: &[u8], e: usize, out: &mut [u64]) {
    let n = k.size() as usize;
    let s = &m[e..e + n];
    let mut buf = [0u8; 8];
    if n <= 8 {
        buf[..n].copy_from_slice(s);
    }
    let raw = u64::from_le_bytes(buf);
    out[0] = match k {
        LoadKind::I32 | LoadKind::F32 | LoadKind::I64U32 | LoadKind::I32U8 | LoadKind::I32U16 => {
            raw
        }
        LoadKind::I64 | LoadKind::F64 | LoadKind::I64U8 | LoadKind::I64U16 => raw,
        LoadKind::I32S8 => u64::from(raw as u8 as i8 as i32 as u32),
        LoadKind::I32S16 => u64::from(raw as u16 as i16 as i32 as u32),
        LoadKind::I64S8 => raw as u8 as i8 as i64 as u64,
        LoadKind::I64S16 => raw as u16 as i16 as i64 as u64,
        LoadKind::I64S32 => raw as u32 as i32 as i64 as u64,
        LoadKind::V128 => {
            let mut lo = [0u8; 8];
            let mut hi = [0u8; 8];
            lo.copy_from_slice(&s[..8]);
            hi.copy_from_slice(&s[8..]);
            out[1] = u64::from_le_bytes(hi);
            u64::from_le_bytes(lo)
        }
    };
}

#[inline(always)]
fn store(k: StoreKind, m: &mut [u8], addr: u64, off: u32, v: &[u64]) -> Result<(), Trap> {
    let e = ea(addr, off, k.size() as usize, m.len())?;
    store_at(k, m, e, v);
    Ok(())
}

#[inline(always)]
fn store64(k: StoreKind, m: &mut [u8], addr: u64, off: u32, v: &[u64]) -> Result<(), Trap> {
    let e = ea64(addr, off, k.size() as usize, m.len())?;
    store_at(k, m, e, v);
    Ok(())
}

/// A store at a checked address.
#[inline(always)]
fn store_at(k: StoreKind, m: &mut [u8], e: usize, v: &[u64]) {
    let n = k.size() as usize;
    if k == StoreKind::V128 {
        m[e..e + 8].copy_from_slice(&v[0].to_le_bytes());
        m[e + 8..e + 16].copy_from_slice(&v[1].to_le_bytes());
    } else {
        m[e..e + n].copy_from_slice(&v[0].to_le_bytes()[..n]);
    }
}

/// Ensures the stack can hold a frame of `slots` at `base`.
#[inline]
fn reserve(stack: &mut Vec<u64>, base: usize, slots: usize) -> Result<(), Trap> {
    let need = base + slots;
    if need > stack.len() {
        if need > MAX_SLOTS {
            return Err(Trap::StackExhausted);
        }
        let n = need.max(stack.len() * 2).min(MAX_SLOTS);
        stack.resize(n, 0);
    }
    Ok(())
}

/// Runs the frames; an exception thrown (by a `throw` or a callee) goes to
/// the handlers of the frames, innermost first.
fn execute(
    vm: &mut Vm,
    stack: &mut Vec<u64>,
    frames: &mut Vec<Frame>,
    mem: &mut Mem,
    mark: usize,
) -> Result<(), Exit> {
    loop {
        match run_frames(vm, stack, frames, mem, mark) {
            Err(Exit::Throw(Throw::Value(v))) => match unwind(vm, stack, frames, mem, &v)? {
                Unwound::Resume => {}
                Unwound::Returned => return Ok(()),
                Unwound::Uncaught => return Err(Exit::Throw(Throw::Value(v))),
            },
            r => return r,
        }
    }
}

/// How an exception left [`unwind`].
enum Unwound {
    /// A handler caught it: the frames continue.
    Resume,
    /// A handler caught it and returned from the last frame.
    Returned,
    /// No handler caught it (the frames are gone).
    Uncaught,
}

/// Looks for a handler of exception `v` in the frames, innermost first,
/// popping the frames it leaves. A frame's pc is after the op that threw
/// (or made the call that threw).
fn unwind(
    vm: &mut Vm,
    stack: &mut Vec<u64>,
    frames: &mut Vec<Frame>,
    mem: &mut Mem,
    v: &Value,
) -> Result<Unwound, Exit> {
    // The exception's tag and payload, if it is a wasm exception.
    let parts = crate::jsapi::exception_parts(vm, v);
    while let Some(fr) = frames.last() {
        let inst = fr.inst.clone();
        let module = inst.module.clone();
        let code = &module.code[fr.func as usize];
        let at = fr.pc.wrapping_sub(1);
        let base = fr.base;
        let mut i = code.handlers.len();
        let mut caught = None;
        'search: while i > 0 {
            i -= 1;
            let h = &code.handlers[i];
            if at < h.start || at >= h.end {
                continue;
            }
            for c in &h.catches {
                let payload: Option<std::borrow::Cow<'_, [u64]>> = match (c.tag, &parts) {
                    (None, _) => Some(std::borrow::Cow::Borrowed(&[])),
                    (Some(t), Some((tag, vals))) => {
                        Rc::ptr_eq(&inst.tags[t as usize], tag).then_some(vals[..].into())
                    }
                    (Some(t), None) => {
                        // Only JSTag catches JS values.
                        if inst.tags[t as usize].js {
                            let mut s = [0u64];
                            crate::runtime::from_js(vm, ValType::ExternRef, v, &mut s)
                                .map_err(Exit::Throw)?;
                            Some(s.to_vec().into())
                        } else {
                            None
                        }
                    }
                };
                if let Some(p) = payload {
                    caught = Some((*c, p.into_owned()));
                    break 'search;
                }
            }
            if let Some(d) = h.delegate {
                if d == u32::MAX {
                    break;
                }
                i = d as usize + 1;
            }
        }
        if let Some((c, p)) = caught {
            let n = p.len() + 1;
            reserve(stack, base + c.dst as usize, n)?;
            if let Some(e) = c.exn {
                reserve(stack, base + e as usize, 1)?;
            }
            stack[base + c.dst as usize..base + c.dst as usize + p.len()].copy_from_slice(&p);
            if let Some(e) = c.exn {
                stack[base + e as usize] = crate::jsapi::exn_bits(vm, v);
            }
            if c.to == RETURN {
                if c.dst != 0 {
                    unreachable!("returns go to slot 0");
                }
                frames.pop();
                let Some(caller) = frames.last() else {
                    return Ok(Unwound::Returned);
                };
                mem.switch(vm, &caller.inst.clone());
                return Ok(Unwound::Resume);
            }
            frames.last_mut().expect("frame").pc = c.to;
            mem.switch(vm, &inst);
            return Ok(Unwound::Resume);
        }
        frames.pop();
    }
    Ok(Unwound::Uncaught)
}

fn run_frames(
    vm: &mut Vm,
    stack: &mut Vec<u64>,
    frames: &mut Vec<Frame>,
    mem: &mut Mem,
    mark: usize,
) -> Result<(), Exit> {
    let mut fuel = FUEL;
    'frames: loop {
        let fr = frames.last().expect("frame");
        let inst = fr.inst.clone();
        let module = inst.module.clone();
        let code = &module.code[fr.func as usize];
        let ops = &code.ops[..];
        let base = fr.base;
        let mut pc = fr.pc as usize;
        loop {
            let op = ops[pc];
            pc += 1;
            match op {
                Op::Unreachable => return Err(Trap::Unreachable.into()),
                Op::Br { to } => {
                    if (to as usize) < pc {
                        fuel -= 1;
                        if fuel <= 0 {
                            safepoint(vm, FUEL as u64)?;
                            fuel = FUEL;
                        }
                    }
                    pc = to as usize;
                }
                Op::BrIf { c, to } => {
                    if stack[base + c as usize] as u32 != 0 {
                        if (to as usize) < pc {
                            fuel -= 1;
                            if fuel <= 0 {
                                safepoint(vm, FUEL as u64)?;
                                fuel = FUEL;
                            }
                        }
                        pc = to as usize;
                    }
                }
                Op::BrIfNot { c, to } => {
                    if stack[base + c as usize] as u32 == 0 {
                        if (to as usize) < pc {
                            fuel -= 1;
                            if fuel <= 0 {
                                safepoint(vm, FUEL as u64)?;
                                fuel = FUEL;
                            }
                        }
                        pc = to as usize;
                    }
                }
                Op::BrTable { i, tab } => {
                    let t = &code.tables[tab as usize];
                    let i = stack[base + i as usize] as u32 as usize;
                    let to = t[i.min(t.len() - 1)] as usize;
                    if to < pc {
                        fuel -= 1;
                        if fuel <= 0 {
                            safepoint(vm, FUEL as u64)?;
                            fuel = FUEL;
                        }
                    }
                    pc = to;
                }
                Op::Return => {
                    frames.pop();
                    if frames.is_empty() {
                        return Ok(());
                    }
                    let caller = frames.last().expect("frame");
                    if !Rc::ptr_eq(&caller.inst, &inst) {
                        mem.switch(vm, &caller.inst.clone());
                    }
                    continue 'frames;
                }
                Op::Call { f, base: b, .. } => {
                    fuel -= 1;
                    if fuel <= 0 {
                        safepoint(vm, FUEL as u64)?;
                        fuel = FUEL;
                    }
                    let callee = callee_of(vm, &inst, f);
                    frames.last_mut().expect("frame").pc = pc as u32;
                    let at = base + b as usize;
                    match callee {
                        Callee::Frame(ci, d) => {
                            enter(vm, stack, frames, mem, &inst, ci, d, at)?;
                            continue 'frames;
                        }
                        Callee::Out(fi) => {
                            call_out(vm, stack, frames, mem, mark, &inst, &fi, at)?;
                        }
                    }
                }
                Op::Throw { tag, base: b } => {
                    let t = inst.tags[tag as usize].clone();
                    let n = t.ty.param_slots() as usize;
                    let at = base + b as usize;
                    let v = if t.js {
                        crate::runtime::to_js(vm, ValType::ExternRef, &stack[at..at + 1])
                            .map_err(Exit::Throw)?
                    } else {
                        let vals: Box<[u64]> = stack[at..at + n].into();
                        Value::Object(crate::jsapi::new_exception(vm, &t, vals, None))
                    };
                    frames.last_mut().expect("frame").pc = pc as u32;
                    return Err(Exit::Throw(Throw::Value(v)));
                }
                Op::ThrowRef { a } => {
                    let bits = stack[base + a as usize];
                    if bits == 0 {
                        return Err(Trap::NullReference.into());
                    }
                    let v = crate::jsapi::exn_value(vm, bits);
                    frames.last_mut().expect("frame").pc = pc as u32;
                    return Err(Exit::Throw(Throw::Value(v)));
                }
                Op::ReturnCall { f, base: b } => {
                    fuel -= 1;
                    if fuel <= 0 {
                        safepoint(vm, FUEL as u64)?;
                        fuel = FUEL;
                    }
                    let callee = callee_of(vm, &inst, f);
                    frames.last_mut().expect("frame").pc = pc as u32;
                    if tail_call(vm, stack, frames, mem, mark, &inst, callee, base, b)? {
                        return Ok(());
                    }
                    continue 'frames;
                }
                Op::ReturnCallIndirect { site, i, base: b } => {
                    fuel -= 1;
                    if fuel <= 0 {
                        safepoint(vm, FUEL as u64)?;
                        fuel = FUEL;
                    }
                    let s = code.indirect[site as usize];
                    let fi = indirect_target(vm, &inst, &module, s, stack[base + i as usize])?;
                    frames.last_mut().expect("frame").pc = pc as u32;
                    let callee = callee_of_inst(&fi);
                    if tail_call(vm, stack, frames, mem, mark, &inst, callee, base, b)? {
                        return Ok(());
                    }
                    continue 'frames;
                }
                Op::CallIndirect { site, i, base: b } => {
                    fuel -= 1;
                    if fuel <= 0 {
                        safepoint(vm, FUEL as u64)?;
                        fuel = FUEL;
                    }
                    let s = code.indirect[site as usize];
                    let idx = ix(stack[base + i as usize], s.wide);
                    let bits = {
                        let e = inst.tables[s.table as usize].elems.borrow();
                        match usize::try_from(idx).ok().and_then(|i| e.get(i)) {
                            Some(&bits) => bits,
                            None => return Err(Trap::UndefinedElement.into()),
                        }
                    };
                    if bits == 0 {
                        return Err(Trap::UninitializedElement.into());
                    }
                    let Some(fi) = func_from_ref(vm, bits) else {
                        return Err(Trap::UninitializedElement.into());
                    };
                    if !sig_matches(fi.sig, module.sigs[s.ty as usize]) {
                        return Err(Trap::IndirectCallTypeMismatch.into());
                    }
                    frames.last_mut().expect("frame").pc = pc as u32;
                    let at = base + b as usize;
                    match callee_of_inst(&fi) {
                        Callee::Frame(ci, d) => {
                            enter(vm, stack, frames, mem, &inst, ci, d, at)?;
                            continue 'frames;
                        }
                        Callee::Out(fi) => {
                            call_out(vm, stack, frames, mem, mark, &inst, &fi, at)?;
                        }
                    }
                }
                Op::Copy { d, s, t } => {
                    let (d, s) = (base + d as usize, base + s as usize);
                    stack[d] = stack[s];
                    if t == ValType::V128 {
                        stack[d + 1] = stack[s + 1];
                    }
                }
                Op::Const { d, lo, hi, .. } => {
                    stack[base + d as usize] = u64::from(lo) | (u64::from(hi) << 32);
                }
                Op::ConstV128 { d, idx } => {
                    let v = code.v128[idx as usize];
                    stack[base + d as usize] = v as u64;
                    stack[base + d as usize + 1] = (v >> 64) as u64;
                }
                Op::Select { d, a, b: bb, c, t } => {
                    let src = if stack[base + c as usize] as u32 != 0 {
                        a
                    } else {
                        bb
                    };
                    let (d, s) = (base + d as usize, base + src as usize);
                    stack[d] = stack[s];
                    if t == ValType::V128 {
                        stack[d + 1] = stack[s + 1];
                    }
                }
                Op::GlobalGet { d, g, t } => {
                    let gl = &inst.globals[g as usize];
                    stack[base + d as usize] = gl.lo.get();
                    if t == ValType::V128 {
                        stack[base + d as usize + 1] = gl.hi.get();
                    }
                }
                Op::GlobalSet { s, g, t } => {
                    let gl = &inst.globals[g as usize];
                    gl.lo.set(stack[base + s as usize]);
                    if t == ValType::V128 {
                        gl.hi.set(stack[base + s as usize + 1]);
                    }
                }
                Op::Load { k, d, a, off, m } => {
                    let addr = stack[base + a as usize];
                    let d = base + d as usize;
                    if m == 0 {
                        load(
                            k,
                            mem.bytes.get().unwrap_or_default(),
                            addr,
                            off,
                            &mut stack[d..],
                        )?;
                    } else {
                        with_mem(vm, &inst, mem, m, |b| {
                            load(k, b, addr, off, &mut stack[d..])
                        })?;
                    }
                }
                Op::Store { k, a, v, off, m } => {
                    let addr = stack[base + a as usize];
                    let v = base + v as usize;
                    if m == 0 {
                        store(
                            k,
                            mem.bytes.get_mut().unwrap_or_default(),
                            addr,
                            off,
                            &stack[v..],
                        )?;
                    } else {
                        with_mem(vm, &inst, mem, m, |b| store(k, b, addr, off, &stack[v..]))?;
                    }
                }
                Op::Load64 { k, d, a, off, m } => {
                    let addr = stack[base + a as usize];
                    let d = base + d as usize;
                    if m == 0 {
                        load64(
                            k,
                            mem.bytes.get().unwrap_or_default(),
                            addr,
                            off,
                            &mut stack[d..],
                        )?;
                    } else {
                        with_mem(vm, &inst, mem, m, |b| {
                            load64(k, b, addr, off, &mut stack[d..])
                        })?;
                    }
                }
                Op::Store64 { k, a, v, off, m } => {
                    let addr = stack[base + a as usize];
                    let v = base + v as usize;
                    if m == 0 {
                        store64(
                            k,
                            mem.bytes.get_mut().unwrap_or_default(),
                            addr,
                            off,
                            &stack[v..],
                        )?;
                    } else {
                        with_mem(vm, &inst, mem, m, |b| store64(k, b, addr, off, &stack[v..]))?;
                    }
                }
                Op::MemorySize { d, m } => {
                    let len = with_mem(vm, &inst, mem, m, |b| b.len());
                    stack[base + d as usize] = (len / PAGE_SIZE) as u64;
                }
                Op::MemoryGrow { d, n, m } => {
                    let wide = module.module.mems[m as usize].limits.is64;
                    let delta = ix(stack[base + n as usize], wide);
                    let mi = inst.mems[m as usize].clone();
                    let cached = mem.owner.as_ref().is_some_and(|o| Rc::ptr_eq(o, &mi));
                    let r = if cached {
                        match mi.grow_bytes(&mut mem.bytes, delta) {
                            Some(old) => {
                                if delta > 0 {
                                    mi.replace_buffer(vm, Bytes::none());
                                }
                                Some(old)
                            }
                            None => None,
                        }
                    } else {
                        mi.grow(vm, delta, false)
                    };
                    stack[base + d as usize] = r.unwrap_or(ix(u64::MAX, wide));
                }
                Op::MemoryFill { base: s, m } => {
                    let s = base + s as usize;
                    let wide = module.module.mems[m as usize].limits.is64;
                    let (d, v, n) = (
                        ix(stack[s], wide),
                        stack[s + 1] as u8,
                        ix(stack[s + 2], wide),
                    );
                    with_mem(vm, &inst, mem, m, |b| {
                        let d = span(d, n, b.len()).ok_or(Trap::MemoryOutOfBounds)?;
                        b[d..d + n as usize].fill(v);
                        Ok::<(), Trap>(())
                    })?;
                }
                Op::MemoryCopy { base: s, dm, sm } => {
                    let s = base + s as usize;
                    let mt = &module.module.mems;
                    let (dw, sw) = (mt[dm as usize].limits.is64, mt[sm as usize].limits.is64);
                    let (d, src, n) = (
                        ix(stack[s], dw),
                        ix(stack[s + 1], sw),
                        ix(stack[s + 2], dw && sw),
                    );
                    memory_copy(vm, &inst, mem, dm, sm, d, src, n)?;
                }
                Op::MemoryInit { seg, base: s, m } => {
                    let s = base + s as usize;
                    let wide = module.module.mems[m as usize].limits.is64;
                    let data = inst.datas.borrow()[seg as usize].clone();
                    let (d, src, n) =
                        (ix(stack[s], wide), stack[s + 1] as u32, stack[s + 2] as u32);
                    with_mem(vm, &inst, mem, m, |b| memory_init(&data, b, d, src, n))?;
                }
                Op::DataDrop { seg } => {
                    inst.datas.borrow_mut()[seg as usize] = Rc::from([]);
                }
                Op::TableGet { d, tab, i } => {
                    let wide = module.module.tables[tab as usize].limits.is64;
                    let idx =
                        usize::try_from(ix(stack[base + i as usize], wide)).unwrap_or(usize::MAX);
                    let v = match inst.tables[tab as usize].elems.borrow().get(idx) {
                        Some(&v) => v,
                        None => return Err(Trap::TableOutOfBounds.into()),
                    };
                    stack[base + d as usize] = v;
                }
                Op::TableSet { tab, i, v } => {
                    let wide = module.module.tables[tab as usize].limits.is64;
                    let idx =
                        usize::try_from(ix(stack[base + i as usize], wide)).unwrap_or(usize::MAX);
                    let val = stack[base + v as usize];
                    match inst.tables[tab as usize].elems.borrow_mut().get_mut(idx) {
                        Some(e) => *e = val,
                        None => return Err(Trap::TableOutOfBounds.into()),
                    }
                }
                Op::TableSize { d, tab } => {
                    stack[base + d as usize] = u64::from(inst.tables[tab as usize].size());
                }
                Op::TableGrow { d, tab, v, n } => {
                    let wide = module.module.tables[tab as usize].limits.is64;
                    let init = stack[base + v as usize];
                    let delta = ix(stack[base + n as usize], wide);
                    let r = inst.tables[tab as usize].grow(delta, init);
                    stack[base + d as usize] = r.unwrap_or(ix(u64::MAX, wide));
                }
                Op::TableFill { tab, base: s } => {
                    let s = base + s as usize;
                    let wide = module.module.tables[tab as usize].limits.is64;
                    let (i, v, n) = (ix(stack[s], wide), stack[s + 1], ix(stack[s + 2], wide));
                    let mut e = inst.tables[tab as usize].elems.borrow_mut();
                    let Some(i) = span(i, n, e.len()) else {
                        return Err(Trap::TableOutOfBounds.into());
                    };
                    e[i..i + n as usize].fill(v);
                }
                Op::TableCopy { dt, st, base: s } => {
                    let s = base + s as usize;
                    let tt = &module.module.tables;
                    let (dw, sw) = (tt[dt as usize].limits.is64, tt[st as usize].limits.is64);
                    let (d, src, n) = (
                        ix(stack[s], dw),
                        ix(stack[s + 1], sw),
                        ix(stack[s + 2], dw && sw),
                    );
                    table_copy(&inst, dt, st, d, src, n)?;
                }
                Op::TableInit { tab, seg, base: s } => {
                    let s = base + s as usize;
                    let wide = module.module.tables[tab as usize].limits.is64;
                    table_init(
                        &inst,
                        tab,
                        seg,
                        ix(stack[s], wide),
                        stack[s + 1] as u32,
                        stack[s + 2] as u32,
                    )?;
                }
                Op::ElemDrop { seg } => {
                    inst.elems.borrow_mut()[seg as usize] = Rc::from([]);
                }
                Op::RefNull { d } => stack[base + d as usize] = 0,
                Op::RefIsNull { d, a } => {
                    stack[base + d as usize] = u64::from(stack[base + a as usize] == 0);
                }
                Op::RefFunc { d, f } => {
                    stack[base + d as usize] = inst.func_ref(vm, f);
                }
                Op::Un { op, d, a } => {
                    stack[base + d as usize] = un(op, stack[base + a as usize])?;
                }
                Op::Bin { op, d, a, b: bb } => {
                    stack[base + d as usize] =
                        bin(op, stack[base + a as usize], stack[base + bb as usize])?;
                }
                Op::CallRef { a, base: b, .. } => {
                    fuel -= 1;
                    if fuel <= 0 {
                        safepoint(vm, FUEL as u64)?;
                        fuel = FUEL;
                    }
                    let Some(fi) = func_from_ref(vm, stack[base + a as usize]) else {
                        return Err(Trap::NullFuncReference.into());
                    };
                    frames.last_mut().expect("frame").pc = pc as u32;
                    let at = base + b as usize;
                    match callee_of_inst(&fi) {
                        Callee::Frame(ci, d) => {
                            enter(vm, stack, frames, mem, &inst, ci, d, at)?;
                            continue 'frames;
                        }
                        Callee::Out(fi) => {
                            call_out(vm, stack, frames, mem, mark, &inst, &fi, at)?;
                        }
                    }
                }
                Op::ReturnCallRef { a, base: b } => {
                    fuel -= 1;
                    if fuel <= 0 {
                        safepoint(vm, FUEL as u64)?;
                        fuel = FUEL;
                    }
                    let Some(fi) = func_from_ref(vm, stack[base + a as usize]) else {
                        return Err(Trap::NullFuncReference.into());
                    };
                    frames.last_mut().expect("frame").pc = pc as u32;
                    let callee = callee_of_inst(&fi);
                    if tail_call(vm, stack, frames, mem, mark, &inst, callee, base, b)? {
                        return Ok(());
                    }
                    continue 'frames;
                }
                Op::BrOnNull { a, to } | Op::BrOnNonNull { a, to } => {
                    let null = stack[base + a as usize] == 0;
                    if null == matches!(op, Op::BrOnNull { .. }) {
                        if (to as usize) < pc {
                            fuel -= 1;
                            if fuel <= 0 {
                                safepoint(vm, FUEL as u64)?;
                                fuel = FUEL;
                            }
                        }
                        pc = to as usize;
                    }
                }
                Op::BrOnCast { a, cast, to, on } => {
                    let t = module.canon_ref(code.casts[cast as usize]);
                    if gc::ref_matches(vm, stack[base + a as usize], t) == on {
                        if (to as usize) < pc {
                            fuel -= 1;
                            if fuel <= 0 {
                                safepoint(vm, FUEL as u64)?;
                                fuel = FUEL;
                            }
                        }
                        pc = to as usize;
                    }
                }
                Op::RefAsNonNull { .. }
                | Op::RefTest { .. }
                | Op::RefCast { .. }
                | Op::RefEq { .. }
                | Op::RefI31 { .. }
                | Op::I31Get { .. }
                | Op::StructNew { .. }
                | Op::StructNewDefault { .. }
                | Op::StructGet { .. }
                | Op::StructSet { .. }
                | Op::ArrayNew { .. }
                | Op::ArrayNewDefault { .. }
                | Op::ArrayNewFixed { .. }
                | Op::ArrayNewData { .. }
                | Op::ArrayNewElem { .. }
                | Op::ArrayGet { .. }
                | Op::ArraySet { .. }
                | Op::ArrayLen { .. }
                | Op::ArrayFill { .. }
                | Op::ArrayCopy { .. }
                | Op::ArrayInitData { .. }
                | Op::ArrayInitElem { .. } => {
                    gc_op(vm, op, stack, base, &inst, code, mark)?;
                }
                Op::Simd { op, d, a, imm } => {
                    let m = crate::simd::mem_index(code, imm, op);
                    if m == 0 {
                        crate::simd::exec(
                            op,
                            d,
                            a,
                            imm,
                            base,
                            stack,
                            code,
                            mem.bytes.get_mut().unwrap_or_default(),
                        )?;
                    } else {
                        with_mem(vm, &inst, mem, m, |b| {
                            crate::simd::exec(op, d, a, imm, base, stack, code, b)
                        })?;
                    }
                }
            }
        }
    }
}

/// Allocates a struct or array. No collection runs while the
/// interpreter runs (only while JS code it calls out to does, when the
/// frames are rooted), so the temporary root of the new object can go.
fn new_object(vm: &mut Vm, mark: usize, layout: Rc<crate::canon::Layout>, data: Vec<u64>) -> u64 {
    let bits = gc::alloc(vm, layout, data);
    vm.truncate_roots(mark);
    bits
}

/// Bytes of an array element of storage type `st` (`array.new_data`).
fn elem_bytes(st: StorageType) -> usize {
    match st {
        StorageType::I8 => 1,
        StorageType::I16 => 2,
        StorageType::Val(ValType::I32 | ValType::F32) => 4,
        StorageType::Val(ValType::V128) => 16,
        StorageType::Val(_) => 8,
    }
}

/// Reads `n` elements of storage type `st` from `bytes` into slots.
fn read_elems(bytes: &[u8], st: StorageType, n: usize) -> Vec<u64> {
    let z = elem_bytes(st);
    let mut out = Vec::with_capacity(n * if z == 16 { 2 } else { 1 });
    for c in bytes[..n * z].chunks_exact(z) {
        let mut w = [0u8; 16];
        w[..z].copy_from_slice(c);
        out.push(u64::from_le_bytes(w[..8].try_into().expect("8 bytes")));
        if z == 16 {
            out.push(u64::from_le_bytes(w[8..].try_into().expect("8 bytes")));
        }
    }
    out
}

/// The array of reference bits `bits` (traps if null).
fn array_of(vm: &Vm, bits: u64) -> Result<&gc::GcObject, Exit> {
    gc::object(vm, bits).ok_or_else(|| Trap::NullArrayReference.into())
}

/// `[i, i + n)` within an array of `len` elements, in element units.
fn array_span(i: u32, n: u32, len: usize) -> Result<usize, Exit> {
    span(u64::from(i), u64::from(n), len).ok_or_else(|| Trap::ArrayOutOfBounds.into())
}

/// The GC instructions (and the reference instructions other than
/// branches and calls).
#[inline(never)]
fn gc_op(
    vm: &mut Vm,
    op: Op,
    stack: &mut [u64],
    base: usize,
    inst: &Rc<InstanceRt>,
    code: &FuncCode,
    mark: usize,
) -> Result<(), Exit> {
    let m = &inst.module;
    let s = |x: u32| base + x as usize;
    match op {
        Op::RefAsNonNull { d, a } => {
            let v = stack[s(a)];
            if v == 0 {
                return Err(Trap::NullRef.into());
            }
            stack[s(d)] = v;
        }
        Op::RefTest { d, a, cast } => {
            let t = m.canon_ref(code.casts[cast as usize]);
            stack[s(d)] = u64::from(gc::ref_matches(vm, stack[s(a)], t));
        }
        Op::RefCast { d, a, cast } => {
            let t = m.canon_ref(code.casts[cast as usize]);
            let v = stack[s(a)];
            if !gc::ref_matches(vm, v, t) {
                return Err(Trap::CastFailure.into());
            }
            stack[s(d)] = v;
        }
        Op::RefEq { d, a, b } => stack[s(d)] = u64::from(stack[s(a)] == stack[s(b)]),
        Op::RefI31 { d, a } => stack[s(d)] = gc::i31_bits(stack[s(a)] as u32),
        Op::I31Get { d, a, signed } => {
            let v = stack[s(a)];
            if v == 0 {
                return Err(Trap::NullI31Reference.into());
            }
            stack[s(d)] = if signed {
                u64::from(gc::i31_get_s(v) as u32)
            } else {
                u64::from(gc::i31_get_u(v))
            };
        }
        Op::StructNew { d, ty, base: b } => {
            let layout = m.layout(ty).clone();
            let mut data = vec![0u64; layout.slots as usize];
            for (i, f) in layout.fields.iter().enumerate() {
                let off = layout.offsets[i] as usize;
                gc::store(&mut data, off, f.storage, &stack[s(b) + off..]);
            }
            stack[s(d)] = new_object(vm, mark, layout, data);
        }
        Op::StructNewDefault { d, ty } => {
            let layout = m.layout(ty).clone();
            let data = vec![0u64; layout.slots as usize];
            stack[s(d)] = new_object(vm, mark, layout, data);
        }
        Op::StructGet {
            d,
            a,
            ty: _,
            field,
            ext,
        } => {
            let Some(o) = gc::object(vm, stack[s(a)]) else {
                return Err(Trap::NullStructReference.into());
            };
            let f = o.layout.fields[field as usize];
            let off = o.layout.offsets[field as usize] as usize;
            let mut out = [0u64; 2];
            gc::load(&o.data, off, f.storage, ext, &mut out);
            let n = f.storage.unpacked().slots() as usize;
            stack[s(d)..s(d) + n].copy_from_slice(&out[..n]);
        }
        Op::StructSet { a, v, ty: _, field } => {
            let mut val = [0u64; 2];
            let n = stack.len().min(s(v) + 2) - s(v);
            val[..n].copy_from_slice(&stack[s(v)..s(v) + n]);
            let Some(o) = gc::object_mut(vm, stack[s(a)]) else {
                return Err(Trap::NullStructReference.into());
            };
            let f = o.layout.fields[field as usize];
            let off = o.layout.offsets[field as usize] as usize;
            gc::store(&mut o.data, off, f.storage, &val);
        }
        Op::ArrayNew { d, ty, base: b } => {
            let layout = m.layout(ty).clone();
            let st = layout.fields[0].storage;
            let es = st.unpacked().slots() as usize;
            let mut v = [0u64; 2];
            v[..es].copy_from_slice(&stack[s(b)..s(b) + es]);
            let n = stack[s(b) + es] as u32;
            let data = gc::filled(&layout, v, u64::from(n))?;
            stack[s(d)] = new_object(vm, mark, layout, data);
        }
        Op::ArrayNewDefault { d, ty, n } => {
            let layout = m.layout(ty).clone();
            let data = gc::filled(&layout, [0, 0], u64::from(stack[s(n)] as u32))?;
            stack[s(d)] = new_object(vm, mark, layout, data);
        }
        Op::ArrayNewFixed { d, ty, base: b, n } => {
            let layout = m.layout(ty).clone();
            let st = layout.fields[0].storage;
            let es = layout.slots as usize;
            let mut data = vec![0u64; n as usize * es];
            for i in 0..n as usize {
                gc::store(&mut data, i * es, st, &stack[s(b) + i * es..]);
            }
            stack[s(d)] = new_object(vm, mark, layout, data);
        }
        Op::ArrayNewData {
            d,
            ty,
            seg,
            base: b,
        } => {
            let layout = m.layout(ty).clone();
            let st = layout.fields[0].storage;
            let (off, n) = (stack[s(b)] as u32, stack[s(b) + 1] as u32);
            let bytes = inst.datas.borrow()[seg as usize].clone();
            let z = elem_bytes(st) as u64;
            let Some(len) = u64::from(n).checked_mul(z) else {
                return Err(Trap::MemoryOutOfBounds.into());
            };
            let Some(start) = span(u64::from(off), len, bytes.len()) else {
                return Err(Trap::MemoryOutOfBounds.into());
            };
            if u64::from(n) * u64::from(layout.slots) > crate::runtime::MAX_ARRAY_SLOTS {
                return Err(Trap::ArrayTooLarge.into());
            }
            let mut data = read_elems(&bytes[start..], st, n as usize);
            if st.is_packed() {
                for x in &mut data {
                    let mut t = [0u64; 1];
                    gc::store(&mut t, 0, st, &[*x]);
                    *x = t[0];
                }
            }
            stack[s(d)] = new_object(vm, mark, layout, data);
        }
        Op::ArrayNewElem {
            d,
            ty,
            seg,
            base: b,
        } => {
            let layout = m.layout(ty).clone();
            let (off, n) = (stack[s(b)] as u32, stack[s(b) + 1] as u32);
            let items = inst.elems.borrow()[seg as usize].clone();
            let Some(start) = span(u64::from(off), u64::from(n), items.len()) else {
                return Err(Trap::TableOutOfBounds.into());
            };
            let data = items[start..start + n as usize].to_vec();
            stack[s(d)] = new_object(vm, mark, layout, data);
        }
        Op::ArrayGet {
            d,
            a,
            i,
            ty: _,
            ext,
        } => {
            let o = array_of(vm, stack[s(a)])?;
            let idx = stack[s(i)] as u32 as usize;
            if idx >= o.len() {
                return Err(Trap::ArrayOutOfBounds.into());
            }
            let st = o.layout.fields[0].storage;
            let es = o.layout.slots as usize;
            let mut out = [0u64; 2];
            gc::load(&o.data, idx * es, st, ext, &mut out);
            let n = st.unpacked().slots() as usize;
            stack[s(d)..s(d) + n].copy_from_slice(&out[..n]);
        }
        Op::ArraySet { ty: _, base: b } => {
            let idx = stack[s(b) + 1] as u32 as usize;
            let mut val = [0u64; 2];
            let n = stack.len().min(s(b) + 4) - (s(b) + 2);
            val[..n].copy_from_slice(&stack[s(b) + 2..s(b) + 2 + n]);
            let Some(o) = gc::object_mut(vm, stack[s(b)]) else {
                return Err(Trap::NullArrayReference.into());
            };
            if idx >= o.len() {
                return Err(Trap::ArrayOutOfBounds.into());
            }
            let st = o.layout.fields[0].storage;
            let es = o.layout.slots as usize;
            gc::store(&mut o.data, idx * es, st, &val);
        }
        Op::ArrayLen { d, a } => {
            let o = array_of(vm, stack[s(a)])?;
            stack[s(d)] = o.len() as u64;
        }
        Op::ArrayFill { ty: _, base: b } => {
            let at = stack[s(b) + 1] as u32;
            let mut val = [0u64; 2];
            let es0 = {
                let o = array_of(vm, stack[s(b)])?;
                o.layout.slots as usize
            };
            val[..es0].copy_from_slice(&stack[s(b) + 2..s(b) + 2 + es0]);
            let n = stack[s(b) + 2 + es0] as u32;
            let Some(o) = gc::object_mut(vm, stack[s(b)]) else {
                return Err(Trap::NullArrayReference.into());
            };
            let start = array_span(at, n, o.len())?;
            let st = o.layout.fields[0].storage;
            for k in start..start + n as usize {
                gc::store(&mut o.data, k * es0, st, &val);
            }
        }
        Op::ArrayCopy {
            dt: _,
            st: _,
            base: b,
        } => {
            let (dr, di, sr, si, n) = (
                stack[s(b)],
                stack[s(b) + 1] as u32,
                stack[s(b) + 2],
                stack[s(b) + 3] as u32,
                stack[s(b) + 4] as u32,
            );
            let dlen = array_of(vm, dr)?.len();
            let src = array_of(vm, sr)?;
            let di = array_span(di, n, dlen)?;
            let es = src.layout.slots as usize;
            let si = array_span(si, n, src.len())?;
            let vals = src.data[si * es..(si + n as usize) * es].to_vec();
            let o = gc::object_mut(vm, dr).expect("array");
            o.data[di * es..di * es + vals.len()].copy_from_slice(&vals);
        }
        Op::ArrayInitData {
            ty: _,
            seg,
            base: b,
        } => {
            let (r, di, si, n) = (
                stack[s(b)],
                stack[s(b) + 1] as u32,
                stack[s(b) + 2] as u32,
                stack[s(b) + 3] as u32,
            );
            let o = array_of(vm, r)?;
            let st = o.layout.fields[0].storage;
            let es = o.layout.slots as usize;
            let di = array_span(di, n, o.len())?;
            let bytes = inst.datas.borrow()[seg as usize].clone();
            let z = elem_bytes(st) as u64;
            let Some(start) = span(u64::from(si), u64::from(n) * z, bytes.len()) else {
                return Err(Trap::MemoryOutOfBounds.into());
            };
            let mut vals = read_elems(&bytes[start..], st, n as usize);
            if st.is_packed() {
                for x in &mut vals {
                    let mut t = [0u64; 1];
                    gc::store(&mut t, 0, st, &[*x]);
                    *x = t[0];
                }
            }
            let o = gc::object_mut(vm, r).expect("array");
            o.data[di * es..di * es + vals.len()].copy_from_slice(&vals);
        }
        Op::ArrayInitElem {
            ty: _,
            seg,
            base: b,
        } => {
            let (r, di, si, n) = (
                stack[s(b)],
                stack[s(b) + 1] as u32,
                stack[s(b) + 2] as u32,
                stack[s(b) + 3] as u32,
            );
            let o = array_of(vm, r)?;
            let di = array_span(di, n, o.len())?;
            let items = inst.elems.borrow()[seg as usize].clone();
            let Some(si) = span(u64::from(si), u64::from(n), items.len()) else {
                return Err(Trap::TableOutOfBounds.into());
            };
            let o = gc::object_mut(vm, r).expect("array");
            o.data[di..di + n as usize].copy_from_slice(&items[si..si + n as usize]);
        }
        _ => unreachable!("not a GC op"),
    }
    Ok(())
}

/// Pushes a frame for defined function `d` of `ci` at slot `at`.
#[allow(clippy::too_many_arguments)]
#[inline]
fn enter(
    vm: &mut Vm,
    stack: &mut Vec<u64>,
    frames: &mut Vec<Frame>,
    mem: &mut Mem,
    cur: &Rc<InstanceRt>,
    ci: Rc<InstanceRt>,
    d: u32,
    at: usize,
) -> Result<(), Exit> {
    if frames.len() >= MAX_FRAMES {
        return Err(Trap::StackExhausted.into());
    }
    let c = &ci.module.code[d as usize];
    reserve(stack, at, c.frame_slots as usize)?;
    stack[at + c.param_slots as usize..at + c.local_slots as usize].fill(0);
    if !Rc::ptr_eq(cur, &ci) {
        mem.switch(vm, &ci);
    }
    frames.push(Frame {
        inst: ci,
        func: d,
        pc: 0,
        base: at,
    });
    Ok(())
}

/// The function a `call_indirect` of site `s` with index `idx` calls, or
/// a trap.
fn indirect_target(
    vm: &mut Vm,
    inst: &InstanceRt,
    module: &crate::runtime::ModuleRt,
    s: crate::ir::IndirectSite,
    idx: u64,
) -> Result<Rc<FuncInst>, Exit> {
    let idx = ix(idx, s.wide);
    let bits = {
        let e = inst.tables[s.table as usize].elems.borrow();
        match usize::try_from(idx).ok().and_then(|i| e.get(i)) {
            Some(&bits) => bits,
            None => return Err(Trap::UndefinedElement.into()),
        }
    };
    if bits == 0 {
        return Err(Trap::UninitializedElement.into());
    }
    let Some(fi) = func_from_ref(vm, bits) else {
        return Err(Trap::UninitializedElement.into());
    };
    if !sig_matches(fi.sig, module.sigs[s.ty as usize]) {
        return Err(Trap::IndirectCallTypeMismatch.into());
    }
    Ok(fi)
}

/// A tail call from the top frame (at `base`, arguments at `base + b`):
/// an interpreted callee replaces the frame; other callees are called and
/// their results returned. Whether the activation is done (the frame was
/// the last one and has returned).
#[allow(clippy::too_many_arguments)]
fn tail_call(
    vm: &mut Vm,
    stack: &mut Vec<u64>,
    frames: &mut Vec<Frame>,
    mem: &mut Mem,
    mark: usize,
    inst: &Rc<InstanceRt>,
    callee: Callee,
    base: usize,
    b: u32,
) -> Result<bool, Exit> {
    let at = base + b as usize;
    match callee {
        Callee::Frame(ci, d) => {
            let c = &ci.module.code[d as usize];
            let np = c.param_slots as usize;
            reserve(stack, at, np)?;
            stack.copy_within(at..at + np, base);
            reserve(stack, base, c.frame_slots as usize)?;
            stack[base + np..base + c.local_slots as usize].fill(0);
            if !Rc::ptr_eq(inst, &ci) {
                mem.switch(vm, &ci);
            }
            *frames.last_mut().expect("frame") = Frame {
                inst: ci,
                func: d,
                pc: 0,
                base,
            };
            Ok(false)
        }
        Callee::Out(fi) => {
            if let Err(e) = call_out(vm, stack, frames, mem, mark, inst, &fi, at) {
                // The frame is gone: its handlers do not apply.
                frames.pop();
                return Err(e);
            }
            let nr = fi.ty.result_slots() as usize;
            stack.copy_within(at..at + nr, base);
            frames.pop();
            let Some(caller) = frames.last() else {
                return Ok(true);
            };
            if !Rc::ptr_eq(&caller.inst, inst) {
                mem.switch(vm, &caller.inst.clone());
            }
            Ok(false)
        }
    }
}

/// Calls `fi` (JS or compiled code) with its arguments at slot `at`.
#[allow(clippy::too_many_arguments)]
fn call_out(
    vm: &mut Vm,
    stack: &mut Vec<u64>,
    frames: &mut [Frame],
    mem: &mut Mem,
    mark: usize,
    inst: &InstanceRt,
    fi: &Rc<FuncInst>,
    at: usize,
) -> Result<(), Exit> {
    let n = fi.ty.param_slots().max(fi.ty.result_slots()) as usize;
    reserve(stack, at, n.max(1))?;
    mem.release(vm);
    vm.truncate_roots(mark);
    root_frames(vm, stack, frames);
    let r = call_func(vm, fi, &mut stack[at..at + n]);
    mem.switch(vm, inst);
    r
}

/// Runs `f` on the bytes of memory `m` of `inst` (the activation holds the
/// bytes of the memory it took; others are in their buffers).
fn with_mem<R>(
    vm: &mut Vm,
    inst: &InstanceRt,
    mem: &mut Mem,
    m: u32,
    f: impl FnOnce(&mut [u8]) -> R,
) -> R {
    let mi = &inst.mems[m as usize];
    if mem.owner.as_ref().is_some_and(|o| Rc::ptr_eq(o, mi)) {
        return f(mem.bytes.get_mut().unwrap_or_default());
    }
    let mut b = mi.take_bytes(vm);
    let r = f(b.get_mut().unwrap_or_default());
    mi.put_bytes(vm, b);
    r
}

/// `memory.copy` between memories `dm` and `sm` (possibly the same).
#[allow(clippy::too_many_arguments)]
fn memory_copy(
    vm: &mut Vm,
    inst: &InstanceRt,
    mem: &mut Mem,
    dm: u32,
    sm: u32,
    d: u64,
    s: u64,
    n: u64,
) -> Result<(), Trap> {
    let (a, b) = (&inst.mems[dm as usize], &inst.mems[sm as usize]);
    if Rc::ptr_eq(a, b) {
        return with_mem(vm, inst, mem, dm, |m| {
            let len = m.len();
            let (Some(d), Some(s)) = (span(d, n, len), span(s, n, len)) else {
                return Err(Trap::MemoryOutOfBounds);
            };
            m.copy_within(s..s + n as usize, d);
            Ok(())
        });
    }
    let src = with_mem(vm, inst, mem, sm, |m| {
        let s = span(s, n, m.len()).ok_or(Trap::MemoryOutOfBounds)?;
        Ok(m[s..s + n as usize].to_vec())
    })?;
    with_mem(vm, inst, mem, dm, |m| {
        let d = span(d, n, m.len()).ok_or(Trap::MemoryOutOfBounds)?;
        m[d..d + n as usize].copy_from_slice(&src);
        Ok(())
    })
}
