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
//!
//! With a hoisted check, the field load of its site ([`Op::LoadField`] of
//! the same object and slot in the loop) is copied too when no store in the
//! loop may write that slot ([`stored_slots`]); the facts pass forwards it
//! to the loads in the loop. The copy runs where the check passed, so the
//! slot is a data property of the object.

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
                || b.insts.iter().any(|&v| {
                    matches!(
                        g.inst(v).op,
                        Op::Insn(_)
                            | Op::ExecInlined { .. }
                            | Op::CallLazy { .. }
                            | Op::CallWasm { .. }
                            | Op::NamedSetV { .. }
                    )
                }))
    })
}

/// The slots field stores in `body` write (`None`: a store whose slot is
/// not known, through an inline-cache site read at run time).
pub(crate) fn stored_slots(g: &Graph, body: &[bool]) -> Option<Vec<u32>> {
    let mut slots = Vec::new();
    for (bi, b) in g.blocks.iter().enumerate() {
        if !body[bi] {
            continue;
        }
        for &v in &b.insts {
            match g.inst(v).op {
                Op::StoreField { slot } | Op::StoreFieldNum { slot } => slots.push(slot),
                Op::StoreNamedOwnNum { .. } | Op::NamedSetV { .. } => return None,
                _ => {}
            }
        }
    }
    Some(slots)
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
        let mut cands: Vec<(u32, u32, bool, ValueId, Option<u64>, u32)> = Vec::new();
        for (bi, b) in g.blocks.iter().enumerate() {
            if !body[bi] || !dom[bi].has(l.pre.index()) {
                continue;
            }
            for &v in &b.insts {
                let d = g.inst(v);
                let Op::CheckShape { set, kinds, lay } = d.op else {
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
                    || cands.iter().any(|&(s, p, y, x, k, _)| {
                        s == set
                            && p == kinds
                            && y == lay
                            && (x == o || (k.is_some() && k == konst))
                    })
                {
                    continue;
                }
                cands.push((set, kinds, lay, o, konst, d.pc));
            }
        }
        let stores = stored_slots(g, body);
        let mut loads: Vec<(ValueId, u32)> = Vec::new();
        for (set, kinds, lay, o, konst, pc) in cands {
            let orig = o;
            let st = g.add_state(FrameState {
                pc: l.pc,
                mode: Mode::Before,
                reason: REASON_HOISTED | pc,
                acc: None,
                regs: l.state_regs.clone(),
                inlined: Vec::new(),
                sunk: Vec::new(),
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
                Op::CheckShape { set, kinds, lay },
                vec![o],
                Rep::Tagged,
                Type::BOT,
                Some(st),
                l.pc,
            );
            hoisted += 1;
            // The field the check's site reads, if no store in the loop may
            // write its slot: loaded in the preheader too (the facts pass
            // then forwards it to the loads in the loop; the value gets a
            // root slot at the back-edge safepoint).
            let cases = &g.shape_sets[set as usize];
            let slot = cases[0].1;
            if !cases.iter().all(|c| c.1 == slot)
                || stores.as_ref().is_none_or(|s| s.contains(&(slot as u32)))
            {
                continue;
            }
            let slot = slot as u32;
            let found = g.blocks.iter().enumerate().any(|(bi, b)| {
                body[bi]
                    && dom[bi].has(l.pre.index())
                    && b.insts.iter().any(|&v| {
                        let d = g.inst(v);
                        d.op == Op::LoadField { slot }
                            && (d.args[0] == orig
                                || (konst.is_some()
                                    && g.inst(d.args[0]).op == Op::ConstWord(konst.unwrap_or(0))))
                    })
            });
            if found && !loads.contains(&(o, slot)) {
                loads.push((o, slot));
                g.push(
                    l.pre,
                    Op::LoadField { slot },
                    vec![o],
                    Rep::Tagged,
                    Type::ANY,
                    Some(st),
                    l.pc,
                );
                hoisted += 1;
            }
        }
    }
    hoisted + hoist_unboxes(g, &bodies, &dom)
}

/// Number checks ([`Op::CheckedUnboxNumber`]) in a loop of a value defined
/// outside it are moved to the preheader (when the preheader dominates
/// them and no hoisted check of the instruction failed before), with the
/// hoisted checks' state. Returns how many were moved.
fn hoist_unboxes(g: &mut Graph, bodies: &[Vec<bool>], dom: &[super::super::verify::Bits]) -> usize {
    let mut moved: Vec<(ValueId, ValueId)> = Vec::new();
    for (li, body) in bodies.iter().enumerate() {
        let l = g.loops[li].clone();
        let mut cands: Vec<(ValueId, ValueId, u32)> = Vec::new();
        for (bi, b) in g.blocks.iter().enumerate() {
            if !body[bi] || !dom[bi].has(l.pre.index()) {
                continue;
            }
            for &v in &b.insts {
                let d = g.inst(v);
                if d.op != Op::CheckedUnboxNumber
                    || moved.iter().any(|&(m, _)| m == v)
                    || g.no_hoist.get(d.pc as usize).copied().unwrap_or(true)
                {
                    continue;
                }
                let x = d.args[0];
                if body[g.inst(x).block.index()] || matches!(g.inst(x).op, Op::ConstWord(_)) {
                    continue;
                }
                cands.push((v, x, d.pc));
            }
        }
        // One check per value.
        let mut done: Vec<(ValueId, ValueId)> = Vec::new();
        for (v, x, pc) in cands {
            if let Some(&(_, c)) = done.iter().find(|&&(y, _)| y == x) {
                moved.push((v, c));
                continue;
            }
            let st = g.add_state(FrameState {
                pc: l.pc,
                mode: Mode::Before,
                reason: REASON_HOISTED | pc,
                acc: None,
                regs: l.state_regs.clone(),
                inlined: Vec::new(),
                sunk: Vec::new(),
            });
            let c = g.push(
                l.pre,
                Op::CheckedUnboxNumber,
                vec![x],
                Rep::Float64,
                Type::NUMBER,
                Some(st),
                l.pc,
            );
            done.push((x, c));
            moved.push((v, c));
        }
    }
    if moved.is_empty() {
        return 0;
    }
    for b in g.blocks.iter_mut() {
        b.insts.retain(|v| !moved.iter().any(|&(m, _)| m == *v));
    }
    let map: std::collections::HashMap<ValueId, ValueId> = moved.iter().copied().collect();
    g.substitute(&|v| map.get(&v).copied().unwrap_or(v));
    moved.len()
}
