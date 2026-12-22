//! The step budget charged at loop back edges and at the function entry
//! instead of in every block (perf item 1 of `docs/perf-compute-20261218.md`
//! §5 #6; design note `docs/design-jsir-budget.md`).
//!
//! The builder charges every run of bytecode instructions (`Op::Charge`,
//! one per block after GVN). This pass removes them all and charges:
//!
//! 1. in each back-edge block (before its `Safepoint`, the budget test):
//!    the charges along the cheapest path of the loop's own blocks (not
//!    those of an inner loop, which charge at their own back edges) from
//!    the header to that back-edge block; at least 1, so every iteration
//!    uses up some budget and an endless loop reaches the safepoint;
//! 2. in the entry block (pc 0): the charges of the blocks outside every
//!    loop along the cheapest path from the entry to a block that returns.
//!
//! Blocks that run conditionally are no longer charged: the count is a
//! lower bound of the instructions run, exact for straight-line code. The
//! budget is tested where it was (back edges); collections and interrupts
//! still happen there.
//!
//! `OXJS_IR_BUDGET_EDGES=0` turns the pass off (one charge per block).

use super::super::graph::{BlockId, BlockKind, Graph, Op, Term};
use super::super::types::{Rep, Type};

/// What the pass did.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Stats {
    /// `Charge`s removed (blocks that charged).
    pub(crate) removed: usize,
    /// `Charge`s put in back-edge blocks and the entry.
    pub(crate) placed: usize,
}

/// Whether the pass runs (`OXJS_IR_BUDGET_EDGES`, default on).
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| super::super::env_flag("OXJS_IR_BUDGET_EDGES").unwrap_or(true))
}

/// Runs the pass on `g`.
pub(crate) fn run(g: &mut Graph) -> Stats {
    let mut st = Stats::default();
    let n = g.blocks.len();
    // The charge of each block (all of its `Charge`s).
    let mut charge = vec![0u64; n];
    for (bi, b) in g.blocks.iter().enumerate() {
        for &v in &b.insts {
            if let Op::Charge(c) = g.inst(v).op {
                charge[bi] += u64::from(c);
                st.removed += 1;
            }
        }
    }
    if st.removed == 0 {
        return st;
    }
    for b in g.blocks.iter_mut() {
        let insts = std::mem::take(&mut b.insts);
        b.insts = insts
            .into_iter()
            .filter(|v| !matches!(g.insts[v.index()].op, Op::Charge(_)))
            .collect();
    }

    // Each block's innermost loop (the smallest body holding it).
    let bodies = super::licm::bodies(g);
    let mut inner: Vec<Option<usize>> = vec![None; n];
    let sizes: Vec<usize> = bodies
        .iter()
        .map(|b| b.iter().filter(|&&x| x).count())
        .collect();
    for (li, body) in bodies.iter().enumerate() {
        for (bi, &inside) in body.iter().enumerate() {
            if inside && inner[bi].is_none_or(|o| sizes[li] < sizes[o]) {
                inner[bi] = Some(li);
            }
        }
    }
    let order = g.rpo();
    let preds = g.preds();
    let is_back = |b: BlockId| matches!(g.block(b).kind, BlockKind::BackEdge);

    // 1. Back edges: the cheapest path through the loop's own blocks from
    // its header to the back-edge block (inner loops count 0 here, they
    // charge at their own back edges; back edges are not followed).
    let mut placed: Vec<(BlockId, u64)> = Vec::new();
    for (li, l) in g.loops.iter().enumerate() {
        let body = &bodies[li];
        let mut dist = vec![u64::MAX; n];
        for &b in &order {
            if !body[b.index()] {
                continue;
            }
            let own = if inner[b.index()] == Some(li) {
                charge[b.index()]
            } else {
                0
            };
            let from = if b == l.header {
                Some(0)
            } else {
                preds[b.index()]
                    .iter()
                    .filter(|&&(p, _)| body[p.index()] && !is_back(p))
                    .map(|&(p, _)| dist[p.index()])
                    .filter(|&d| d != u64::MAX)
                    .min()
            };
            if let Some(d) = from {
                dist[b.index()] = d + own;
            }
        }
        for &(p, _) in &preds[l.header.index()] {
            if p != l.pre && is_back(p) {
                let d = dist[p.index()];
                placed.push((p, if d == u64::MAX { 1 } else { d.max(1) }));
            }
        }
    }

    // 2. The entry: the cheapest path from it to a block that returns,
    // counting the blocks outside loops.
    if let Some(&(_, entry)) = g.entries.iter().find(|&&(pc, _)| pc == 0) {
        let mut dist = vec![u64::MAX; n];
        for &b in &order {
            let own = if inner[b.index()].is_none() {
                charge[b.index()]
            } else {
                0
            };
            let from = if b == entry {
                Some(0)
            } else {
                preds[b.index()]
                    .iter()
                    .filter(|&&(p, _)| !is_back(p))
                    .map(|&(p, _)| dist[p.index()])
                    .filter(|&d| d != u64::MAX)
                    .min()
            };
            if let Some(d) = from {
                dist[b.index()] = d + own;
            }
        }
        let ret = (0..n)
            .filter(|&bi| matches!(g.blocks[bi].term, Term::Return { .. }))
            .map(|bi| dist[bi])
            .filter(|&d| d != u64::MAX)
            .min();
        // No block returns: the entry block alone.
        let sum = ret.unwrap_or(charge[entry.index()]);
        if sum > 0 {
            placed.push((entry, sum));
        }
    }

    for (b, sum) in placed {
        let pc = g.block(b).pc;
        let n = sum.min(u64::from(u32::MAX)) as u32;
        let v = g.push(
            b,
            Op::Charge(n),
            Vec::new(),
            Rep::Tagged,
            Type::BOT,
            None,
            pc,
        );
        // First in the block (before the back edge's `Safepoint`).
        let insts = &mut g.block_mut(b).insts;
        insts.pop();
        insts.insert(0, v);
        st.placed += 1;
    }
    st
}
