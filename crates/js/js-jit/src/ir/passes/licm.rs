//! Loop-invariant code motion of shape checks (design-jsir.md §5.6), stage
//! (b) form.
//!
//! Every loop header has a preheader ([`super::super::graph::Loop`]): the
//! join of the forward edges into the loop and of the loop's entry block
//! (stage (a) keeps every loop header an entry). A [`Op::CheckShape`] in a
//! loop is copied to the end of the preheader when
//!
//! * its operand is defined outside the loop (after [`super::phis`], a
//!   register the loop does not write is the preheader's parameter);
//! * nothing in the loop may change a shape: no bridge ([`Op::Insn`], a
//!   bridging terminator), the only operations that do (stores into
//!   existing data properties, element stores, the built-ins' direct
//!   helpers and safepoints change none);
//! * the preheader dominates the check (an entry into an inner loop
//!   bypasses an outer loop's preheader: such checks stay in the inner
//!   loop's preheader);
//! * no hoisted check of that instruction failed before
//!   (`REASON_HOISTED`).
//!
//! The copy deopts with the loop's entry state (`Before` the header: the
//! interpreter runs the loop from its header, nothing of it having run) and
//! records `REASON_HOISTED | pc` so that the next compilation does not hoist
//! that instruction's checks again: a check that was under a branch in the
//! loop now runs unconditionally and may fail where the original never ran.
//! The facts pass, which runs next, then finds the checks in the loop
//! redundant (the loop's header keeps the preheader's shape facts when the
//! loop changes no shape).

use super::super::analysis::REASON_HOISTED;
use super::super::graph::{BlockId, Graph, Op, Term, ValueId};
use super::super::state::{FrameState, Mode};
use super::super::types::{Rep, Type};

/// The blocks of each loop of `g` (the header and every block that reaches
/// a back-edge into it without passing through it), as a membership
/// vector per loop of [`Graph::loops`].
pub(crate) fn bodies(g: &Graph) -> Vec<Vec<bool>> {
    let preds = g.preds();
    g.loops
        .iter()
        .map(|l| {
            let mut body = vec![false; g.blocks.len()];
            body[l.header.index()] = true;
            let mut work: Vec<BlockId> = preds[l.header.index()]
                .iter()
                .map(|&(p, _)| p)
                .filter(|&p| p != l.pre)
                .collect();
            while let Some(b) = work.pop() {
                if body[b.index()] {
                    continue;
                }
                body[b.index()] = true;
                work.extend(preds[b.index()].iter().map(|&(p, _)| p));
            }
            body
        })
        .collect()
}

/// Whether anything in `body` may change a shape (see the module docs).
pub(crate) fn changes_shapes(g: &Graph, body: &[bool]) -> bool {
    g.blocks.iter().enumerate().any(|(bi, b)| {
        body[bi]
            && (matches!(b.term, Term::Bridge { .. })
                || b.insts.iter().any(|&v| matches!(g.inst(v).op, Op::Insn(_))))
    })
}

/// Hoists invariant shape checks; returns how many were copied.
pub(crate) fn run(g: &mut Graph) -> usize {
    if g.loops.is_empty() {
        return 0;
    }
    let dom = super::super::verify::dominators(g);
    let bodies = bodies(g);
    let mut hoisted = 0;
    for (li, body) in bodies.iter().enumerate() {
        if changes_shapes(g, body) {
            continue;
        }
        let l = g.loops[li].clone();
        let mut cands: Vec<(u32, bool, ValueId, Option<u64>, u32)> = Vec::new();
        for (bi, b) in g.blocks.iter().enumerate() {
            if !body[bi] || !dom[bi].has(l.pre.index()) {
                continue;
            }
            for &v in &b.insts {
                let d = g.inst(v);
                let Op::CheckShape { set, plain } = d.op else {
                    continue;
                };
                let o = d.args[0];
                // A constant (a prototype-chain object) is made again in the
                // preheader.
                let konst = match g.inst(o).op {
                    Op::ConstWord(w) => Some(w),
                    _ => None,
                };
                if (konst.is_none() && body[g.inst(o).block.index()])
                    || g.no_hoist.get(d.pc as usize).copied().unwrap_or(true)
                    || cands.iter().any(|&(s, p, x, k, _)| {
                        s == set && p == plain && (x == o || (k.is_some() && k == konst))
                    })
                {
                    continue;
                }
                cands.push((set, plain, o, konst, d.pc));
            }
        }
        for (set, plain, o, konst, pc) in cands {
            let st = g.add_state(FrameState {
                pc: l.pc,
                mode: Mode::Before,
                reason: REASON_HOISTED | pc,
                acc: None,
                regs: l.state_regs.clone(),
                inlined: None,
            });
            let o = match konst {
                Some(w) => g.push(
                    l.pre,
                    Op::ConstWord(w),
                    Vec::new(),
                    Rep::Tagged,
                    Type::ANY,
                    None,
                    l.pc,
                ),
                None => o,
            };
            g.push(
                l.pre,
                Op::CheckShape { set, plain },
                vec![o],
                Rep::Tagged,
                Type::BOT,
                Some(st),
                l.pc,
            );
            hoisted += 1;
        }
    }
    hoisted
}
