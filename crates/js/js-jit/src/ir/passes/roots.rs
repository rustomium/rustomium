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
//!   may be written after it; only the values that may need a root
//!   ([`is_ref`]) are tracked, as dense bit sets;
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

use std::collections::HashMap;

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

/// A set of values that may need a root, by their [`Refs`] index.
#[derive(Clone, PartialEq)]
struct Bits(Vec<u64>);

impl Bits {
    fn new(k: usize) -> Bits {
        Bits(vec![0; k.div_ceil(64)])
    }
    fn insert(&mut self, i: u32) {
        self.0[i as usize / 64] |= 1 << (i % 64);
    }
    fn remove(&mut self, i: u32) {
        self.0[i as usize / 64] &= !(1 << (i % 64));
    }
    fn union(&mut self, o: &Bits) {
        for (a, b) in self.0.iter_mut().zip(&o.0) {
            *a |= b;
        }
    }
    fn ones(&self) -> impl Iterator<Item = u32> + '_ {
        self.0.iter().enumerate().flat_map(|(w, &x)| {
            let mut x = x;
            std::iter::from_fn(move || {
                if x == 0 {
                    return None;
                }
                let t = x.trailing_zeros();
                x &= x - 1;
                Some(w as u32 * 64 + t)
            })
        })
    }
}

/// The values that may need a root ([`is_ref`]), numbered densely: the
/// liveness of the other values does not matter here.
struct Refs {
    /// By value: its index, or `u32::MAX`.
    index: Vec<u32>,
    /// By index: the value.
    value: Vec<ValueId>,
    /// By value: whether the slot contents track it (a reference, or an
    /// argument of a reference block parameter).
    track: Vec<bool>,
}

impl Refs {
    fn new(g: &Graph) -> Refs {
        let mut index = vec![u32::MAX; g.insts.len()];
        let mut value = Vec::new();
        for (i, slot) in index.iter_mut().enumerate() {
            let v = ValueId(i as u32);
            if is_ref(g, v) {
                *slot = value.len() as u32;
                value.push(v);
            }
        }
        let mut track: Vec<bool> = index.iter().map(|&i| i != u32::MAX).collect();
        for bd in &g.blocks {
            for e in bd.term.edges() {
                let params = &g.block(e.to).params;
                for (&a, &p) in e.args.iter().zip(params) {
                    if index[p.index()] != u32::MAX {
                        track[a.index()] = true;
                    }
                }
            }
        }
        Refs { index, value, track }
    }

    fn get(&self, v: ValueId) -> Option<u32> {
        let i = self.index[v.index()];
        (i != u32::MAX).then_some(i)
    }

    fn add(&self, set: &mut Bits, v: ValueId) {
        if let Some(i) = self.get(v) {
            set.insert(i);
        }
    }

    /// Adds the operands of `v` and the values of its state.
    fn add_uses(&self, g: &Graph, set: &mut Bits, v: ValueId) {
        let d = g.inst(v);
        for &a in &d.args {
            self.add(set, a);
        }
        if let Some(s) = d.state {
            for x in g.state(s).values() {
                self.add(set, x);
            }
        }
    }

    /// Adds the values block `b`'s terminator uses (a branch condition is
    /// never a reference).
    fn add_term_uses(&self, g: &Graph, set: &mut Bits, b: BlockId) {
        let bd = g.block(b);
        if let Term::Bridge { state, .. } | Term::Leave(state) = &bd.term {
            for x in g.state(*state).values() {
                self.add(set, x);
            }
        }
        for e in bd.term.edges() {
            for &a in &e.args {
                self.add(set, a);
            }
        }
    }
}

/// Whether block `b` has a safepoint (an instruction or its terminator).
fn has_safepoint(g: &Graph, b: BlockId) -> bool {
    let bd = g.block(b);
    matches!(bd.term, Term::Bridge { .. })
        || bd
            .insts
            .iter()
            .any(|&v| g.inst(v).op.is_safepoint())
}

/// Computes the roots of `g` (whose bytecode is `insns`).
pub(crate) fn compute(g: &Graph, insns: &[Insn]) -> Roots {
    let mut roots = Roots::default();
    let with_sp: Vec<bool> = (0..g.blocks.len())
        .map(|i| has_safepoint(g, BlockId(i as u32)))
        .collect();
    if !with_sp.iter().any(|&s| s) {
        return roots;
    }
    let refs = Refs::new(g);
    if refs.value.is_empty() {
        return roots;
    }
    let (live_out, order) = liveness(g, &refs);
    let held_in = slot_contents(g, &refs, insns, &order);
    for &b in &order {
        if !with_sp[b.index()] {
            continue;
        }
        let bd = g.block(b);
        // Liveness after each safepoint, backwards (its state is written
        // after the call: live after it).
        let mut live = live_out[b.index()].clone();
        let mut term_live = live.clone();
        if let Term::Bridge { state, .. } = &bd.term {
            for x in g.state(*state).values() {
                refs.add(&mut term_live, x);
            }
        }
        refs.add_term_uses(g, &mut live, b);
        let mut after: HashMap<ValueId, Bits> = HashMap::new();
        for &v in bd.insts.iter().rev() {
            let d = g.inst(v);
            if d.op.is_safepoint() {
                let mut l = live.clone();
                if let Some(s) = d.state {
                    for x in g.state(s).values() {
                        refs.add(&mut l, x);
                    }
                }
                after.insert(v, l);
            }
            if let Some(i) = refs.get(v) {
                live.remove(i);
            }
            refs.add_uses(g, &mut live, v);
        }
        // Slot contents forwards.
        let mut held = held_in[b.index()].clone();
        for &v in &bd.insts {
            let d = g.inst(v);
            match d.op {
                Op::Safepoint(_) => {
                    let written: Vec<ValueId> = d
                        .state
                        .map(|s| g.state(s).values().collect())
                        .unwrap_or_default();
                    let need = needs(&refs, &after[&v], &held, &written);
                    if !need.is_empty() {
                        roots.slots = roots.slots.max(need.len() as u32);
                        roots.at.insert(v, need);
                    }
                }
                Op::Insn(pc) => {
                    let insn = insns[pc as usize];
                    forget(&mut held, &insn);
                    let need = needs(&refs, &after[&v], &held, &[]);
                    if !need.is_empty() {
                        roots.slots = roots.slots.max(need.len() as u32);
                        roots.at.insert(v, need);
                    }
                }
                Op::ExecInlined { .. } => {
                    // The state's values and the callee's accumulator are
                    // written into the materialized frames before the VM
                    // runs (scanned while it does); the VM's accumulator
                    // receives the result.
                    held.remove(&Slot::Acc);
                    let mut written: Vec<ValueId> = d
                        .state
                        .map(|s| g.state(s).values().collect())
                        .unwrap_or_default();
                    written.extend(d.args.iter().copied());
                    let need = needs(&refs, &after[&v], &held, &written);
                    if !need.is_empty() {
                        roots.slots = roots.slots.max(need.len() as u32);
                        roots.at.insert(v, need);
                    }
                }
                Op::CallLazy { .. } => {
                    // Lazy inlined frames (design-jsir.md §14.25): the
                    // operands are stored in extra slots before the call
                    // (or the frames are materialized with them); the
                    // state's other values are not written on the direct
                    // path, so they need root slots.
                    held.remove(&Slot::Acc);
                    let need = needs(&refs, &after[&v], &held, &d.args);
                    if !need.is_empty() {
                        roots.slots = roots.slots.max(need.len() as u32);
                        roots.at.insert(v, need);
                    }
                }
                _ => transfer(g, &refs, &mut held, v),
            }
        }
        if let Term::Bridge { pc, .. } = bd.term {
            forget(&mut held, &insns[pc as usize]);
            let need = needs(&refs, &term_live, &held, &[]);
            if !need.is_empty() {
                roots.slots = roots.slots.max(need.len() as u32);
                roots.at_term.insert(b, need);
            }
        }
    }
    roots
}

/// The values of `live` that need a root slot when the slots hold `held`
/// and the safepoint writes the values `written` before the call.
fn needs(refs: &Refs, live: &Bits, held: &Held, written: &[ValueId]) -> Vec<ValueId> {
    let mut n: Vec<ValueId> = live
        .ones()
        .map(|i| refs.value[i as usize])
        .filter(|x| !written.contains(x) && !held.values().any(|h| h == x))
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

/// The effect of instruction `v` (not a safepoint) on the slots. Only
/// values that may need a root are tracked: a slot written with another
/// value is just no longer known.
fn transfer(g: &Graph, refs: &Refs, held: &mut Held, v: ValueId) {
    let d = g.inst(v);
    match d.op {
        Op::FrameStore(s) => {
            let x = d.args[0];
            if refs.track[x.index()] {
                held.insert(s, x);
            } else {
                held.remove(&s);
            }
        }
        Op::FromCharCode { .. } => {
            held.remove(&Slot::Acc);
        }
        _ => {}
    }
}

/// The slot contents at the start of each block (see the module docs).
fn slot_contents(g: &Graph, refs: &Refs, insns: &[Insn], order: &[BlockId]) -> Vec<Held> {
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
                if refs.get(p).is_none() {
                    continue;
                }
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
                Op::ExecInlined { .. } | Op::CallLazy { .. } => {
                    h.remove(&Slot::Acc);
                }
                _ => transfer(g, refs, &mut h, v),
            }
        }
        if let Term::Bridge { pc, .. } = g.block(b).term {
            forget(&mut h, &insns[pc as usize]);
        }
        out[bi] = Some(h);
    }
    held_in
}

/// The reference values live at the end of each block (before the
/// terminator's own uses), and the blocks in reverse post-order. A block's
/// parameters are defined at its start.
fn liveness(g: &Graph, refs: &Refs) -> (Vec<Bits>, Vec<BlockId>) {
    let n = g.blocks.len();
    let k = refs.value.len();
    let order = g.rpo();
    // Upward-exposed uses and definitions of each block.
    let mut uses: Vec<Bits> = vec![Bits::new(k); n];
    let mut defs: Vec<Bits> = vec![Bits::new(k); n];
    for &b in &order {
        let bd = g.block(b);
        let mut u = Bits::new(k);
        let mut d = Bits::new(k);
        refs.add_term_uses(g, &mut u, b);
        for &v in bd.insts.iter().rev() {
            if let Some(i) = refs.get(v) {
                u.remove(i);
                d.insert(i);
            }
            refs.add_uses(g, &mut u, v);
        }
        for &p in &bd.params {
            if let Some(i) = refs.get(p) {
                u.remove(i);
                d.insert(i);
            }
        }
        uses[b.index()] = u;
        defs[b.index()] = d;
    }
    let succs: Vec<Vec<BlockId>> = (0..n).map(|i| g.succs(BlockId(i as u32))).collect();
    let mut live_in: Vec<Bits> = uses.clone();
    let mut live_out: Vec<Bits> = vec![Bits::new(k); n];
    let mut changed = true;
    while changed {
        changed = false;
        for &b in order.iter().rev() {
            let bi = b.index();
            let mut out = Bits::new(k);
            for s in &succs[bi] {
                out.union(&live_in[s.index()]);
            }
            let mut inn = out.clone();
            for (a, (&d, &u)) in inn.0.iter_mut().zip(defs[bi].0.iter().zip(&uses[bi].0)) {
                *a = (*a & !d) | u;
            }
            live_out[bi] = out;
            if inn != live_in[bi] {
                live_in[bi] = inn;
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
