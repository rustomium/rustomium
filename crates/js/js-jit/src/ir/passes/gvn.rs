//! Numeric clean-up after the other passes (design-jsir.md §5, perf item 7
//! of `docs/perf-compute-20261218.md`): box/unbox folding, value numbering
//! and one budget charge per block.
//!
//! 1. **Folding.** The builder boxes a number when it goes into a tagged
//!    register and unboxes it again (with a check) when it is read as a
//!    number; registers the plan keeps tagged (reused temporaries) do this
//!    between every pair of operations. An unbox of a box is the boxed
//!    number: `CheckedUnboxNumber(BoxFloat64 x)` and `UnboxNumber` of it are
//!    `x`, of `BoxInt32 x` they are `Int32ToFloat64 x`, `UnboxInt32(BoxInt32
//!    x)` is `x`, and so on for the conversions that undo each other
//!    (`TruncateFloat64ToInt32(Int32ToFloat64 x)` is `x`). The box itself
//!    stays where frame states or home-slot stores use it (an exit stores the
//!    boxed number; `Lower::store_slot` stores a box's operand boxed), and is
//!    dead code for Cranelift elsewhere.
//! 2. **Value numbering.** Over the dominator tree, an operation with the
//!    same operands as a dominating one is replaced by it: pure arithmetic,
//!    comparisons and conversions, and the checked ones whose only other
//!    effect is a deopt (a checked unbox, `CheckedInt32Arith`, ...): when
//!    the dominating one did not deopt, the same operation on the same values
//!    does not either, and gives the same result. Element loads through a view
//!    (`DenseLoadAt`, `TypedLoadAt`) are numbered inside a block only, and
//!    forgotten at anything that may write the heap or run the VM (stores,
//!    bridges, calls, safepoints).
//! 3. **Charges.** The `Charge`s of a block are added into its first one.
//!    The budget is then charged a little early when a block leaves compiled
//!    code half way, which the budget (interrupts, collections, tier-up)
//!    does not need to be exact for.
//!
//! 4. **Frame stores.** The builder writes the accumulator to `Vm::acc`
//!    after every operation whose result is tagged (a frame state then
//!    leaves it there), and a register to its slot before bridges; in
//!    straight-line numeric code most of those are written over by the next
//!    one before anything reads them. A `FrameStore` is removed when a later
//!    `FrameStore` to the same slot in the block follows it and nothing in
//!    between may read the slot: only operations known to read no frame
//!    slot (pure ones, `Charge`, other frame stores) and the checks and
//!    element accesses whose only way out is a deopt whose frame state
//!    holds the slot's value itself (its `acc`, or the register in its
//!    `regs`; no inlined frames) may be in between. Anything else (a
//!    bridge, a call, a safepoint, a `FrameLoad`, an operation with a slow
//!    path into the VM, a deopt whose state leaves the slot in the frame)
//!    keeps the store. `OXJS_IR_FRAME_STORES=0` keeps them all.
//!
//! Frame states: every replacement is a value that dominates the replaced
//! one (an operand of it, or a dominating equal operation), so a state that
//! used the replaced value can still be written at its exit.
//!
//! `OXJS_IR_GVN=0` turns the pass off.

use std::collections::HashMap;

use super::super::graph::{BlockId, Graph, Op, Slot, ValueId};
use super::super::types::{Rep, Type};

/// What the pass did.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Stats {
    /// Unboxes of boxes and conversions undone.
    pub(crate) folded: usize,
    /// Operations replaced by a dominating equal one.
    pub(crate) numbered: usize,
    /// Element loads replaced by an earlier one of the block.
    pub(crate) loads: usize,
    /// `Charge`s merged into another.
    pub(crate) charges: usize,
    /// Frame stores overwritten before anything could read them.
    pub(crate) stores: usize,
}

/// Whether the pass runs (`OXJS_IR_GVN`, default on).
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| super::super::env_flag("OXJS_IR_GVN").unwrap_or(true))
}

/// Whether dead frame stores are removed (`OXJS_IR_FRAME_STORES`, default
/// on).
pub(crate) fn frame_stores_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| super::super::env_flag("OXJS_IR_FRAME_STORES").unwrap_or(true))
}

/// Runs the pass on `g`.
pub(crate) fn run(g: &mut Graph) -> Stats {
    let mut st = Stats::default();
    let order = g.rpo();
    let mut subst: Vec<Option<ValueId>> = vec![None; g.insts.len()];
    let mut dead = vec![false; g.insts.len()];
    fold(g, &order, &mut subst, &mut dead, &mut st);
    number(g, &order, &mut subst, &mut dead, &mut st);
    charges(g, &order, &mut dead, &mut st);
    if frame_stores_enabled() {
        frame_stores(g, &order, &mut dead, &mut st);
    }
    if st.folded + st.numbered + st.loads + st.charges + st.stores > 0 {
        for b in g.blocks.iter_mut() {
            b.insts.retain(|v| !dead[v.index()]);
        }
        let s = subst;
        g.substitute(&|v| resolve(&s, v));
    }
    #[cfg(test)]
    TOTALS.with(|t| {
        let mut v = t.get();
        v[0] += st.folded;
        v[1] += st.numbered;
        v[2] += st.loads;
        v[3] += st.charges;
        v[4] += st.stores;
        t.set(v)
    });
    st
}

#[cfg(test)]
thread_local! {
    /// [`Stats`] of the compilations of this thread: folded, numbered,
    /// loads, charges, frame stores (tests compile synchronously when the
    /// opt threshold is even).
    static TOTALS: std::cell::Cell<[usize; 5]> = const { std::cell::Cell::new([0; 5]) };
}

/// [`TOTALS`] so far.
#[cfg(test)]
pub(crate) fn totals() -> [usize; 5] {
    TOTALS.with(std::cell::Cell::get)
}

fn resolve(s: &[Option<ValueId>], mut v: ValueId) -> ValueId {
    while let Some(w) = s.get(v.index()).copied().flatten() {
        v = w;
    }
    v
}

/// Step 1 (see the module docs).
fn fold(
    g: &mut Graph,
    order: &[BlockId],
    subst: &mut [Option<ValueId>],
    dead: &mut [bool],
    st: &mut Stats,
) {
    for &b in order {
        for v in g.block(b).insts.clone() {
            let d = g.inst(v);
            let Some(&a0) = d.args.first() else {
                continue;
            };
            let a = resolve(subst, a0);
            let (aop, ax) = {
                let ad = g.inst(a);
                (ad.op, ad.args.first().map(|&x| resolve(subst, x)))
            };
            let Some(x) = ax else {
                continue;
            };
            match (d.op, aop) {
                (Op::CheckedUnboxNumber | Op::UnboxNumber, Op::BoxFloat64)
                | (Op::UnboxInt32, Op::BoxInt32)
                | (Op::BoolWordTruth, Op::BoxBool)
                | (Op::TruncateFloat64ToInt32 | Op::CheckedFloat64ToInt32, Op::Int32ToFloat64) => {
                    subst[v.index()] = Some(x);
                    dead[v.index()] = true;
                    st.folded += 1;
                }
                (Op::CheckedUnboxNumber | Op::UnboxNumber, Op::BoxInt32) => {
                    // The int32 as a double, without a check.
                    let d = &mut g.insts[v.index()];
                    d.op = Op::Int32ToFloat64;
                    d.args = vec![x];
                    d.state = None;
                    d.rep = Rep::Float64;
                    d.ty = Type::NUMBER;
                    st.folded += 1;
                }
                _ => {}
            }
        }
    }
}

/// The value-numbering key of an operation that may be replaced by a
/// dominating equal one: the operation's kind and immediate.
fn pure_key(op: Op) -> Option<(u8, u64)> {
    Some(match op {
        Op::Int32ToFloat64 => (1, 0),
        Op::Uint32ToFloat64 => (2, 0),
        Op::TruncateFloat64ToInt32 => (3, 0),
        Op::Int32Arith(k) => (4, k as u64),
        Op::Int32Step(d) => (5, d as u32 as u64),
        Op::Int32Bits(k) => (6, k as u64),
        Op::Int32Not => (7, 0),
        Op::Float64Arith(k) => (8, k as u64),
        Op::Float64Neg => (9, 0),
        Op::Int32Compare(c) => (10, c as u64),
        Op::Float64Compare(c) => (11, c as u64),
        Op::BoolNot => (12, 0),
        Op::Int32Truth => (13, 0),
        Op::Float64Truth => (14, 0),
        Op::BoxInt32 => (15, 0),
        Op::BoxFloat64 => (16, 0),
        Op::BoxBool => (17, 0),
        Op::UnboxInt32 => (18, 0),
        Op::UnboxNumber => (19, 0),
        Op::BoolWordTruth => (20, 0),
        Op::IsNotHole => (21, 0),
        Op::IsObject => (22, 0),
        Op::IsNullish => (23, 0),
        Op::IsUndefined => (24, 0),
        // Checks whose only other effect is a deopt.
        Op::CheckedUnboxNumber => (40, 0),
        Op::CheckedFloat64ToInt32 => (41, 0),
        Op::CheckedInt32Arith(k) => (42, k as u64),
        Op::CheckedInt32Rem => (43, 0),
        Op::CheckedInt32Step(d) => (44, d as u32 as u64),
        Op::CheckedInt32Neg => (45, 0),
        _ => return None,
    })
}

/// The key of an element load numbered inside its block.
fn load_key(op: Op) -> Option<(u8, u64)> {
    Some(match op {
        Op::DenseLoadAt { .. } => (60, 0),
        Op::TypedLoadAt { int, .. } => (61, u64::from(int)),
        _ => return None,
    })
}

/// Whether `op` may change an element's value or the view an element load
/// reads through (anything that writes the heap or calls into the VM).
fn kills_loads(op: Op) -> bool {
    matches!(
        op,
        Op::Insn(_)
            | Op::ExecInlined { .. }
            | Op::CallLazy { .. }
            | Op::CallWasm { .. }
            | Op::Safepoint(_)
    ) || super::super::effects::of(op, None).writes & super::super::effects::loc::HEAP != 0
}

type Key = (u8, u64, Vec<ValueId>);

/// Step 2 (see the module docs).
fn number(
    g: &mut Graph,
    order: &[BlockId],
    subst: &mut [Option<ValueId>],
    dead: &mut [bool],
    st: &mut Stats,
) {
    let n = g.blocks.len();
    let idom = super::ranges::idoms(g, order);
    let mut kids: Vec<Vec<BlockId>> = vec![Vec::new(); n];
    let mut roots = Vec::new();
    // Children in reverse post-order, so a walk visits them in order.
    for &b in order {
        match idom[b.index()] {
            Some(p) => kids[p.index()].push(b),
            None => roots.push(b),
        }
    }
    let mut table: HashMap<Key, ValueId> = HashMap::new();
    // Pre-order walk of the dominator tree with an undo log per block.
    enum Step {
        Enter(BlockId),
        Leave(Vec<(Key, Option<ValueId>)>),
    }
    let mut stack: Vec<Step> = roots.iter().rev().map(|&b| Step::Enter(b)).collect();
    while let Some(s) = stack.pop() {
        let b = match s {
            Step::Enter(b) => b,
            Step::Leave(undo) => {
                for (k, old) in undo.into_iter().rev() {
                    match old {
                        Some(v) => table.insert(k, v),
                        None => table.remove(&k),
                    };
                }
                continue;
            }
        };
        let mut undo = Vec::new();
        let mut loads: HashMap<Key, ValueId> = HashMap::new();
        for v in g.block(b).insts.clone() {
            let d = g.inst(v);
            let op = d.op;
            if let Some((t, imm)) = pure_key(op) {
                let k: Key = (t, imm, d.args.iter().map(|&a| resolve(subst, a)).collect());
                match table.get(&k) {
                    Some(&w) if g.inst(w).rep == d.rep => {
                        subst[v.index()] = Some(w);
                        dead[v.index()] = true;
                        st.numbered += 1;
                    }
                    _ => {
                        let old = table.insert(k.clone(), v);
                        undo.push((k, old));
                    }
                }
            } else if let Some((t, imm)) = load_key(op) {
                let k: Key = (t, imm, d.args.iter().map(|&a| resolve(subst, a)).collect());
                match loads.get(&k) {
                    Some(&w) => {
                        subst[v.index()] = Some(w);
                        dead[v.index()] = true;
                        st.loads += 1;
                    }
                    None => {
                        loads.insert(k, v);
                    }
                }
            } else if kills_loads(op) {
                loads.clear();
            }
        }
        stack.push(Step::Leave(undo));
        for &c in kids[b.index()].iter().rev() {
            stack.push(Step::Enter(c));
        }
    }
}

/// Step 3 (see the module docs).
fn charges(g: &mut Graph, order: &[BlockId], dead: &mut [bool], st: &mut Stats) {
    for &b in order {
        let mut first: Option<ValueId> = None;
        let mut sum: u64 = 0;
        for &v in &g.block(b).insts {
            if let Op::Charge(n) = g.inst(v).op {
                sum += u64::from(n);
                match first {
                    None => first = Some(v),
                    Some(_) => {
                        dead[v.index()] = true;
                        st.charges += 1;
                    }
                }
            }
        }
        if let Some(f) = first {
            g.insts[f.index()].op = Op::Charge(sum.min(u64::from(u32::MAX)) as u32);
        }
    }
}

/// Whether instruction `v` of `g` may read frame slot `s` (step 4 of the
/// module docs): anything but the operations known to read no slot, and
/// the deopt-only ones whose state holds `s`'s value itself.
fn may_read_slot(g: &Graph, v: ValueId, s: Slot) -> bool {
    let d = g.inst(v);
    let quiet = matches!(
        d.op,
        Op::ConstInt32(_)
            | Op::ConstFloat64(_)
            | Op::ConstBool(_)
            | Op::ConstWord(_)
            | Op::Charge(_)
            | Op::FrameStore(_)
            | Op::CheckedUnboxNumber
            | Op::CheckedFloat64ToInt32
            | Op::CheckedInt32Arith(_)
            | Op::CheckedInt32Rem
            | Op::CheckedInt32Step(_)
            | Op::CheckedInt32Neg
            | Op::DenseView { .. }
            | Op::DenseLength
            | Op::DenseLoadAt { .. }
            | Op::DenseStoreAt { .. }
            | Op::TypedView
            | Op::TypedLength
            | Op::TypedKind
            | Op::TypedLoadAt { .. }
            | Op::TypedStoreAt { .. }
    ) || pure_key(d.op).is_some();
    if !quiet {
        return true;
    }
    if let Op::FrameStore(t) = d.op {
        // Writes another slot (the same one ends the search).
        return t == s;
    }
    match d.state {
        None => d.op.deopts(),
        Some(st) => {
            let st = g.state(st);
            !st.inlined.is_empty()
                || match s {
                    Slot::Acc => st.acc.is_none(),
                    Slot::Reg(r) => !st.regs.iter().any(|&(q, _)| q == r),
                }
        }
    }
}

/// Step 4 (see the module docs).
fn frame_stores(g: &Graph, order: &[BlockId], dead: &mut [bool], st: &mut Stats) {
    for &b in order {
        let insts: Vec<ValueId> = g
            .block(b)
            .insts
            .iter()
            .copied()
            .filter(|v| !dead[v.index()])
            .collect();
        for (i, &v) in insts.iter().enumerate() {
            let Op::FrameStore(s) = g.inst(v).op else {
                continue;
            };
            for &w in &insts[i + 1..] {
                if g.inst(w).op == Op::FrameStore(s) {
                    dead[v.index()] = true;
                    st.stores += 1;
                    break;
                }
                if may_read_slot(g, w, s) {
                    break;
                }
            }
        }
    }
}
