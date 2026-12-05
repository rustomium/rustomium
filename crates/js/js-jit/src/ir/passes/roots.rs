//! Root slots (design-jsir.md §6.2), run after the other passes.
//!
//! The collector never moves a cell, so a reference held in a machine
//! register across a safepoint is valid afterwards if and only if something
//! the collector scans kept the object alive. Register values are in their
//! home slots there (the builder stores dirty registers before every bridge
//! and a back-edge safepoint writes its state before the call); what is
//! left are values the passes made live across a safepoint without a slot:
//! a field load forwarded or hoisted past a loop's back-edge, say. Each such
//! value is stored, right before the safepoint, into an *extra root slot*:
//! a word of `Vm::stack` above the frame's registers (the frame is extended
//! at the entry, `rt::h_reserve_roots`).
//!
//! Two analyses:
//!
//! * *liveness* of values after each safepoint ([`Op::Safepoint`],
//!   [`Op::Insn`], a bridging terminator), counting the frame states that
//!   may be written after it;
//! * *slot contents*, forward: which value each frame slot (register or
//!   accumulator) holds, from the graph's [`Op::FrameStore`]s; a bridge
//!   forgets the registers its instruction writes and the accumulator (a
//!   call runs other frames, which share `Vm::acc`); a join keeps what
//!   every incoming edge agrees on (a block parameter is in a slot that
//!   holds its argument on every edge); a block with an edge from a later
//!   block (a loop header) starts knowing nothing.
//!
//! A value needs a root slot at a safepoint when it is live after it, is
//! tagged, may be a reference (its type is not only Numbers, Booleans,
//! `undefined`, `null` and the hole), is not a constant word (the code
//! checks a constant object's generation before using it) and is not held
//! by a slot during the safepoint (for a back-edge safepoint, also the
//! values of its state, written before the call). Slots are numbered per
//! safepoint, the values in order (each safepoint stores what it needs; a
//! slot keeps a stale value alive at most until the frame returns).
//!
//! [`check`] recomputes the same and fails if a value that needs a root has
//! none (the verifier's rooting rule, design-jsir.md §9.3).

use std::collections::{HashMap, HashSet};

use oxide_js_bytecode::code::Insn;

use super::super::graph::{BlockId, Graph, Op, Slot, Term, ValueId};
use super::super::types::{Rep, Type};

/// The values each safepoint must store in extra root slots.
#[derive(Debug, Clone, Default)]
pub(crate) struct Roots {
    /// By safepoint instruction ([`Op::Safepoint`], [`Op::Insn`]).
    pub(crate) at: HashMap<ValueId, Vec<ValueId>>,
    /// By block, for bridging terminators.
    pub(crate) at_term: HashMap<BlockId, Vec<ValueId>>,
    /// The number of extra slots the frame needs.
    pub(crate) slots: u32,
}

/// Types that are never references.
const PLAIN: Type =
    Type(Type::NUMBER.0 | Type::BOOL.0 | Type::UNDEFINED.0 | Type::NULL.0 | Type::HOLE.0);

/// Whether `v` must be kept alive by scanned storage while it is live.
fn is_ref(g: &Graph, v: ValueId) -> bool {
    let d = g.inst(v);
    d.rep == Rep::Tagged
        && d.op.has_result()
        && !d.ty.is_subset(PLAIN)
        && !matches!(d.op, Op::ConstWord(_))
}

/// The registers bridge instruction `insn` writes.
fn writes(insn: &Insn) -> Vec<u32> {
    let mut w = Vec::new();
    super::super::analysis::writes(insn, &mut w);
    w
}

type Held = HashMap<Slot, ValueId>;

/// Computes the roots of `g` (whose bytecode is `insns`).
pub(crate) fn compute(g: &Graph, insns: &[Insn]) -> Roots {
    let (live_out, order) = liveness(g);
    let mut roots = Roots::default();
    let held_in = slot_contents(g, insns, &order);
    for &b in &order {
        let bd = g.block(b);
        // Liveness after each instruction, backwards.
        let mut live = live_out[b.index()].clone();
        let mut after: HashMap<ValueId, HashSet<ValueId>> = HashMap::new();
        let term_live = {
            let mut l = live.clone();
            if let Term::Bridge { state, .. } = &bd.term {
                l.extend(g.state(*state).values());
            }
            l
        };
        live.extend(term_uses(g, b));
        for &v in bd.insts.iter().rev() {
            let d = g.inst(v);
            if matches!(d.op, Op::Safepoint(_) | Op::Insn(_)) {
                let mut l = live.clone();
                // The state is written after the call.
                if let Some(s) = d.state {
                    l.extend(g.state(s).values());
                }
                after.insert(v, l);
            }
            live.remove(&v);
            live.extend(inst_uses(g, v));
        }
        // Slot contents forwards.
        let mut held = held_in[b.index()].clone();
        for &v in &bd.insts {
            let d = g.inst(v);
            match d.op {
                Op::Safepoint(_) => {
                    let mut during: HashSet<ValueId> = held.values().copied().collect();
                    if let Some(s) = d.state {
                        during.extend(g.state(s).values());
                    }
                    let need = needs(g, &after[&v], &during);
                    if !need.is_empty() {
                        roots.slots = roots.slots.max(need.len() as u32);
                        roots.at.insert(v, need);
                    }
                }
                Op::Insn(pc) => {
                    let insn = insns[pc as usize];
                    forget(&mut held, &insn);
                    let during: HashSet<ValueId> = held.values().copied().collect();
                    let need = needs(g, &after[&v], &during);
                    if !need.is_empty() {
                        roots.slots = roots.slots.max(need.len() as u32);
                        roots.at.insert(v, need);
                    }
                }
                _ => transfer(g, &mut held, v),
            }
        }
        if let Term::Bridge { pc, .. } = bd.term {
            forget(&mut held, &insns[pc as usize]);
            let during: HashSet<ValueId> = held.values().copied().collect();
            let need = needs(g, &term_live, &during);
            if !need.is_empty() {
                roots.slots = roots.slots.max(need.len() as u32);
                roots.at_term.insert(b, need);
            }
        }
    }
    roots
}

/// The values of `live` that need a root slot when the slots hold `held`.
fn needs(g: &Graph, live: &HashSet<ValueId>, held: &HashSet<ValueId>) -> Vec<ValueId> {
    let mut n: Vec<ValueId> = live
        .iter()
        .copied()
        .filter(|&x| is_ref(g, x) && !held.contains(&x))
        .collect();
    n.sort();
    n
}

/// What a bridge of `insn` does to the slots: the registers it writes and
/// the accumulator are no longer known.
fn forget(held: &mut Held, insn: &Insn) {
    held.remove(&Slot::Acc);
    for r in writes(insn) {
        held.remove(&Slot::Reg(r));
    }
}

/// The effect of instruction `v` (not a safepoint) on the slots.
fn transfer(g: &Graph, held: &mut Held, v: ValueId) {
    let d = g.inst(v);
    match d.op {
        Op::FrameStore(s) => {
            held.insert(s, d.args[0]);
        }
        Op::FromCharCode { .. } => {
            held.remove(&Slot::Acc);
        }
        _ => {}
    }
}

/// The slot contents at the start of each block (see the module docs).
fn slot_contents(g: &Graph, insns: &[Insn], order: &[BlockId]) -> Vec<Held> {
    let n = g.blocks.len();
    let mut rank = vec![usize::MAX; n];
    for (i, b) in order.iter().enumerate() {
        rank[b.index()] = i;
    }
    let preds = g.preds();
    let mut is_entry = vec![false; n];
    for &(_, b) in &g.entries {
        is_entry[b.index()] = true;
    }
    let mut held_in: Vec<Held> = vec![Held::new(); n];
    let mut out: Vec<Option<Held>> = vec![None; n];
    for &b in order {
        let bi = b.index();
        let ps = &preds[bi];
        let known =
            !is_entry[bi] && !ps.is_empty() && ps.iter().all(|&(p, _)| rank[p.index()] < rank[bi]);
        let mut h = Held::new();
        if known {
            let outs: Vec<(&Held, BlockId, usize)> = ps
                .iter()
                .map(|&(p, ei)| (out[p.index()].as_ref().expect("processed"), p, ei))
                .collect();
            h = outs[0].0.clone();
            for &(o, _, _) in &outs[1..] {
                h.retain(|s, v| o.get(s) == Some(v));
            }
            // Block parameters held in the same slot on every edge.
            for (i, &p) in g.block(b).params.iter().enumerate() {
                let arg = |k: usize| g.block(outs[k].1).term.edges()[outs[k].2].args[i];
                let a0 = arg(0);
                let cands: Vec<Slot> = outs[0]
                    .0
                    .iter()
                    .filter(|&(_, &v)| v == a0)
                    .map(|(&s, _)| s)
                    .collect();
                for s in cands {
                    if (0..outs.len()).all(|k| outs[k].0.get(&s) == Some(&arg(k))) {
                        h.insert(s, p);
                    }
                }
            }
        }
        held_in[bi] = h.clone();
        for &v in &g.block(b).insts {
            match g.inst(v).op {
                Op::Insn(pc) => forget(&mut h, &insns[pc as usize]),
                _ => transfer(g, &mut h, v),
            }
        }
        if let Term::Bridge { pc, .. } = g.block(b).term {
            forget(&mut h, &insns[pc as usize]);
        }
        out[bi] = Some(h);
    }
    held_in
}

fn term_uses(g: &Graph, b: BlockId) -> Vec<ValueId> {
    let bd = g.block(b);
    let mut u = Vec::new();
    match &bd.term {
        Term::Branch { cond, .. } => u.push(*cond),
        Term::Bridge { state, .. } => u.extend(g.state(*state).values()),
        _ => {}
    }
    for e in bd.term.edges() {
        u.extend(e.args.iter().copied());
    }
    u
}

fn inst_uses(g: &Graph, v: ValueId) -> Vec<ValueId> {
    let d = g.inst(v);
    let mut u = d.args.clone();
    if let Some(s) = d.state {
        u.extend(g.state(s).values());
    }
    u
}

/// The values live at the end of each block (before the terminator's own
/// uses), and the blocks in reverse post-order.
fn liveness(g: &Graph) -> (Vec<HashSet<ValueId>>, Vec<BlockId>) {
    let n = g.blocks.len();
    let order = g.rpo();
    let mut live_in: Vec<HashSet<ValueId>> = vec![HashSet::new(); n];
    let mut live_out: Vec<HashSet<ValueId>> = vec![HashSet::new(); n];
    let mut changed = true;
    while changed {
        changed = false;
        for &b in order.iter().rev() {
            let mut out: HashSet<ValueId> = HashSet::new();
            for s in g.succs(b) {
                let params = &g.block(s).params;
                out.extend(live_in[s.index()].iter().filter(|v| !params.contains(v)));
            }
            let mut live = out.clone();
            live.extend(term_uses(g, b));
            for &v in g.block(b).insts.iter().rev() {
                live.remove(&v);
                live.extend(inst_uses(g, v));
            }
            live_out[b.index()] = out;
            if live != live_in[b.index()] {
                live_in[b.index()] = live;
                changed = true;
            }
        }
    }
    (live_out, order)
}

/// The verifier's rooting rule: every value that needs a root slot at a
/// safepoint (recomputed) is among the values `r` stores there.
pub(crate) fn check(g: &Graph, insns: &[Insn], r: &Roots) -> Result<(), String> {
    let want = compute(g, insns);
    for (v, need) in &want.at {
        let have = r.at.get(v).map(Vec::as_slice).unwrap_or(&[]);
        if let Some(x) = need.iter().find(|x| !have.contains(x)) {
            return Err(format!(
                "{x:?} is live across the safepoint {v:?} without a root slot"
            ));
        }
    }
    for (b, need) in &want.at_term {
        let have = r.at_term.get(b).map(Vec::as_slice).unwrap_or(&[]);
        if let Some(x) = need.iter().find(|x| !have.contains(x)) {
            return Err(format!(
                "{x:?} is live across the bridge ending {b:?} without a root slot"
            ));
        }
    }
    Ok(())
}
