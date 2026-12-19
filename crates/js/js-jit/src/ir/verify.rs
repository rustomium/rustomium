//! The IR verifier (design-jsir.md §9.3), stage (a) rules:
//!
//! * structure: every block has a terminator; edges name existing blocks;
//!   the arguments of an edge match the target's parameters in number and
//!   representation; the first entry is pc 0;
//! * SSA: every operand and state value is defined, defines a result, and
//!   its definition dominates the use (earlier in the same block, or in a
//!   dominating block; a block parameter at the block's start);
//! * typing: operands have the representation the operation takes; branch
//!   conditions are `Bool`; operation arities hold;
//! * effects: every operation that deoptimizes or leaves compiled code has
//!   a state; the exits of bridges and safepoints come after their
//!   instruction (`After`), a check re-runs its instruction (`Before`) or,
//!   after a bridge, continues after it;
//! * loops: a back-edge block holds exactly one `Safepoint`, then jumps.
//!
//! The rules of later stages (no `CellPtr` across an allocation, rooting
//! after pass 6, inlined frames, sunk allocations) arrive with them.

use super::graph::{BlockId, BlockKind, Edge, Graph, Op, Term, ValueId};
use super::state::Mode;
use super::types::Rep;

/// A set of blocks (one bit each).
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Bits(Vec<u64>);

impl Bits {
    fn new(n: usize, full: bool) -> Bits {
        Bits(vec![if full { u64::MAX } else { 0 }; n.div_ceil(64)])
    }
    pub(crate) fn has(&self, i: usize) -> bool {
        self.0[i / 64] & (1 << (i % 64)) != 0
    }
    fn set(&mut self, i: usize) {
        self.0[i / 64] |= 1 << (i % 64);
    }
    fn and(&mut self, o: &Bits) {
        for (a, b) in self.0.iter_mut().zip(&o.0) {
            *a &= b;
        }
    }
}

/// Dominator sets of the blocks (entries are dominated only by
/// themselves; blocks not reached from an entry by nothing).
pub(crate) fn dominators(g: &Graph) -> Vec<Bits> {
    let n = g.blocks.len();
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    for b in 0..n {
        for s in g.succs(BlockId(b as u32)) {
            preds[s.index()].push(b);
        }
    }
    let entry: Vec<bool> = (0..n)
        .map(|b| g.entries.iter().any(|&(_, e)| e.index() == b))
        .collect();
    let mut dom: Vec<Bits> = (0..n)
        .map(|b| {
            if entry[b] {
                let mut s = Bits::new(n, false);
                s.set(b);
                s
            } else {
                Bits::new(n, true)
            }
        })
        .collect();
    let mut changed = true;
    while changed {
        changed = false;
        for b in 0..n {
            if entry[b] {
                continue;
            }
            let mut d = Bits::new(n, true);
            if preds[b].is_empty() {
                d = Bits::new(n, false);
            }
            for &p in &preds[b] {
                d.and(&dom[p]);
            }
            d.set(b);
            if d != dom[b] {
                dom[b] = d;
                changed = true;
            }
        }
    }
    dom
}

/// Checks `g`; `Err` names the first violation.
pub(crate) fn verify(g: &Graph) -> Result<(), String> {
    match g.entries.first() {
        Some(&(0, e)) if g.block(e).kind == BlockKind::Entry => {}
        _ => return Err("the first entry is not pc 0".into()),
    }
    let dom = dominators(g);
    // Position of each instruction in its block (parameters: -1).
    let mut pos = vec![i64::MIN; g.insts.len()];
    for b in &g.blocks {
        for &p in &b.params {
            pos[p.index()] = -1;
        }
        for (i, &v) in b.insts.iter().enumerate() {
            pos[v.index()] = i as i64;
        }
    }
    // Whether value `v` is available at position `at` of block `b`
    // (`i64::MAX`: the terminator).
    let available = |v: ValueId, b: BlockId, at: i64| -> Result<(), String> {
        let d = g
            .insts
            .get(v.index())
            .ok_or_else(|| format!("{v:?} does not exist"))?;
        if !d.op.has_result() {
            return Err(format!("{v:?} ({:?}) has no result", d.op));
        }
        if pos[v.index()] == i64::MIN {
            return Err(format!("{v:?} is in no block"));
        }
        if d.block == b {
            if pos[v.index()] >= at {
                return Err(format!("{v:?} used in {b:?} before its definition"));
            }
        } else if !dom[b.index()].has(d.block.index()) {
            return Err(format!(
                "{v:?} (in {:?}) does not dominate its use in {b:?}",
                d.block
            ));
        }
        Ok(())
    };
    let check_edge = |e: &Edge, b: BlockId| -> Result<(), String> {
        let t = g
            .blocks
            .get(e.to.index())
            .ok_or_else(|| format!("{b:?}: edge to missing {:?}", e.to))?;
        if t.params.len() != e.args.len() {
            return Err(format!(
                "{b:?} -> {:?}: {} arguments for {} parameters",
                e.to,
                e.args.len(),
                t.params.len()
            ));
        }
        for (&a, &p) in e.args.iter().zip(&t.params) {
            available(a, b, i64::MAX)?;
            if g.inst(a).rep != g.inst(p).rep {
                return Err(format!(
                    "{b:?} -> {:?}: argument {a:?} is {:?}, parameter {p:?} {:?}",
                    e.to,
                    g.inst(a).rep,
                    g.inst(p).rep
                ));
            }
        }
        Ok(())
    };
    let check_state = |s: super::graph::StateId, b: BlockId, at: i64| -> Result<(), String> {
        let st = g
            .states
            .get(s.index())
            .ok_or_else(|| format!("{s:?} does not exist"))?;
        for v in st.values() {
            available(v, b, at)?;
        }
        Ok(())
    };
    for (bi, bd) in g.blocks.iter().enumerate() {
        let b = BlockId(bi as u32);
        for (i, &v) in bd.insts.iter().enumerate() {
            let d = g.inst(v);
            if d.block != b {
                return Err(format!(
                    "{v:?} is listed in {b:?} but belongs to {:?}",
                    d.block
                ));
            }
            if matches!(d.op, Op::Param(_)) {
                return Err(format!("{v:?}: a parameter among the instructions"));
            }
            if let Some(n) = d.op.arity()
                && n != d.args.len()
            {
                return Err(format!(
                    "{v:?} {:?}: {} operands, expected {n}",
                    d.op,
                    d.args.len()
                ));
            }
            for &a in &d.args {
                available(a, b, i as i64)?;
                if let Some(rep) = d.op.operand_rep()
                    && g.inst(a).rep != rep
                {
                    return Err(format!(
                        "{v:?} {:?}: operand {a:?} is {:?}, expected {rep:?}",
                        d.op,
                        g.inst(a).rep
                    ));
                }
            }
            match (d.op.needs_state(), d.state) {
                (true, None) => return Err(format!("{v:?} {:?} has no state", d.op)),
                (_, Some(s)) => {
                    check_state(s, b, i as i64)?;
                    if !d.op.deopts() && g.state(s).mode != Mode::After {
                        return Err(format!(
                            "{v:?}: an exit after the instruction needs an After state"
                        ));
                    }
                }
                _ => {}
            }
        }
        match &bd.term {
            Term::Unset => return Err(format!("{b:?} has no terminator")),
            Term::Branch { cond, .. } => {
                available(*cond, b, i64::MAX)?;
                if g.inst(*cond).rep != Rep::Bool {
                    return Err(format!("{b:?}: branch on a non-Bool {cond:?}"));
                }
            }
            Term::Bridge { state, .. } | Term::Leave(state) => check_state(*state, b, i64::MAX)?,
            Term::Deopt(state) => {
                check_state(*state, b, i64::MAX)?;
                if g.state(*state).mode != Mode::Before {
                    return Err(format!(
                        "{b:?}: a replaced slow path deopts with a Before state"
                    ));
                }
            }
            Term::Jump(_) | Term::Return { .. } => {}
        }
        for e in bd.term.edges() {
            check_edge(e, b)?;
        }
        if bd.kind == BlockKind::BackEdge {
            // (The budget pass charges the iteration there first.)
            let ok = bd
                .insts
                .split_last()
                .is_some_and(|(&last, before)| {
                    matches!(g.inst(last).op, Op::Safepoint(_))
                        && before.iter().all(|&v| matches!(g.inst(v).op, Op::Charge(_)))
                })
                && matches!(bd.term, Term::Jump(_));
            if !ok {
                return Err(format!(
                    "{b:?}: a back-edge block is charges, a safepoint and a jump"
                ));
            }
        }
    }
    Ok(())
}
