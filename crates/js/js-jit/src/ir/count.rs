//! `OXJS_IR_COUNT=1` (measurement, with `OXJS_IR_DUMP`): where the
//! instructions a JSIR function executes come from.
//!
//! Every block of a dumped function's Cranelift IR that is not cold gets a
//! counter increment at its start. After compilation, the instructions of
//! each block of the optimized Cranelift IR are put in classes by the JSIR
//! operation they were lowered from (the source locations of
//! `OXJS_IR_SRCLOC=op`, which this knob implies, `lower::op_class`). When the
//! JIT is dropped, each function's executed instructions are printed per
//! class: block executions times the block's instructions as lowered
//! (Cranelift instructions before Cranelift's optimizations, which keep few
//! source locations; not machine instructions). With `OXJS_IR_COUNT=values`
//! also per JSIR value (`oxjs-ir-count-v` lines: compilation, value,
//! instructions executed), for scripts that relate them to the dumped graph.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::{Block, Function, InstBuilder, MemFlagsData, SourceLoc, types};

/// The class of the counter increments (left out of the counts).
const CLASS_COUNTER: u32 = 29;

/// Whether `OXJS_IR_COUNT=1`.
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| super::env_flag("OXJS_IR_COUNT").unwrap_or(false))
}

/// Whether `OXJS_IR_COUNT=values`.
fn per_value() -> bool {
    std::env::var("OXJS_IR_COUNT").is_ok_and(|v| v.trim() == "values")
}

/// The counters of one compilation, before it is compiled.
pub(crate) struct Counters {
    cells: &'static [AtomicU64],
    classes: Vec<[u32; 32]>,
    values: Vec<Vec<(u32, u32)>>,
}

struct Profile {
    name: String,
    cells: &'static [AtomicU64],
    /// Per counter, the block's instructions per class (as lowered).
    classes: Vec<[u32; 32]>,
    /// Per counter, the block's instructions per JSIR value (value id,
    /// instructions).
    values: Vec<Vec<(u32, u32)>>,
}

/// The instructions of `b` per JSIR value.
fn values(func: &Function, b: Block) -> Vec<(u32, u32)> {
    let mut m: Vec<(u32, u32)> = Vec::new();
    for inst in func.layout.block_insts(b) {
        let loc = func.srcloc(inst);
        let class = loc.bits() >> 24;
        if loc.is_default() || class == 0 || class >= CLASS_COUNTER {
            continue;
        }
        let v = loc.bits() & 0xff_ffff;
        match m.iter_mut().find(|e| e.0 == v) {
            Some(e) => e.1 += 1,
            None => m.push((v, 1)),
        }
    }
    m
}

/// The instructions of `b` per class.
fn classes(func: &Function, b: Block) -> [u32; 32] {
    let mut k = [0u32; 32];
    if func.layout.is_block_inserted(b) {
        for inst in func.layout.block_insts(b) {
            let loc = func.srcloc(inst);
            let class = if loc.is_default() {
                0
            } else {
                (loc.bits() >> 24) as usize & 31
            };
            k[class] += 1;
        }
    }
    k
}

static PROFILES: Mutex<Vec<Profile>> = Mutex::new(Vec::new());

/// Adds a counter increment at the start of every block of `func` that is
/// not cold.
pub(crate) fn instrument(func: &mut Function) -> Counters {
    let blocks: Vec<Block> = func
        .layout
        .blocks()
        .filter(|&b| !func.layout.is_cold(b))
        .collect();
    let cells: &'static [AtomicU64] = Box::leak(
        (0..blocks.len())
            .map(|_| AtomicU64::new(0))
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    let classes = blocks.iter().map(|&b| classes(func, b)).collect();
    let values = blocks.iter().map(|&b| values(func, b)).collect();
    let mut pos = FuncCursor::new(func);
    pos.set_srcloc(SourceLoc::new(CLASS_COUNTER << 24));
    for (i, &b) in blocks.iter().enumerate() {
        pos.goto_first_insertion_point(b);
        let addr = pos
            .ins()
            .iconst(types::I64, std::ptr::from_ref(&cells[i]) as i64);
        let flags = MemFlagsData::trusted();
        let x = pos.ins().load(types::I64, flags, addr, 0);
        let y = pos.ins().iadd_imm_s(x, 1);
        pos.ins().store(flags, y, addr, 0);
    }
    Counters {
        cells,
        classes,
        values,
    }
}

/// Records a compilation for the report.
pub(crate) fn register(name: &str, c: Counters) {
    if let Ok(mut p) = PROFILES.lock() {
        p.push(Profile {
            name: name.to_owned(),
            cells: c.cells,
            classes: c.classes,
            values: c.values,
        });
    }
}

/// The class names (`lower::op_class`).
const NAMES: [&str; 32] = [
    "other code",
    "box",
    "checked unbox",
    "unbox",
    "int<->float",
    "overflow-checked arith",
    "arith/compare",
    "constants",
    "loads",
    "stores",
    "checks/views/lengths",
    "frame stores",
    "frame loads",
    "Charge",
    "Safepoint",
    "calls/bridges",
    "other ops",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "",
    "control",
    "exits",
];

/// Prints the executed instructions of every registered compilation.
pub(crate) fn report() {
    let Ok(p) = PROFILES.lock() else {
        return;
    };
    for (fi, f) in p.iter().enumerate() {
        let mut k = [0u64; 32];
        let mut vals: std::collections::BTreeMap<u32, u64> = std::collections::BTreeMap::new();
        for (i, c) in f.classes.iter().enumerate() {
            let n = f.cells[i].load(Ordering::Relaxed);
            for (j, &m) in c.iter().enumerate() {
                k[j] += n * u64::from(m);
            }
            for &(v, m) in &f.values[i] {
                *vals.entry(v).or_default() += n * u64::from(m);
            }
        }
        k[CLASS_COUNTER as usize] = 0;
        let total: u64 = k.iter().sum();
        if total == 0 {
            continue;
        }
        let mut line = format!("oxjs-ir-count: {fi} {} {total}", f.name);
        let mut order: Vec<usize> = (0..32).filter(|&j| k[j] > 0).collect();
        order.sort_by_key(|&j| std::cmp::Reverse(k[j]));
        for j in order {
            line.push_str(&format!(
                "; {} {} {:.1}%",
                NAMES[j],
                k[j],
                100.0 * k[j] as f64 / total as f64
            ));
        }
        eprintln!("{line}");
        if per_value() {
            for (v, n) in vals.into_iter().filter(|e| e.1 > 0) {
                eprintln!("oxjs-ir-count-v: {fi} v{v} {n}");
            }
        }
    }
}
