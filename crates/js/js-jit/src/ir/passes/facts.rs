//! Redundant check elimination, shape tracking and load forwarding
//! (design-jsir.md §5.1, §5.2), stage (b) form.
//!
//! One forward pass over the blocks in reverse post-order with a table of
//! facts valid at the current point:
//!
//! * *shape sets*: value -> the shapes (at most 4) a dominating
//!   [`Op::CheckShape`] proved; a check whose set includes the known one is
//!   removed, otherwise the fact becomes the intersection;
//!   [`Op::LoadFieldPoly`] becomes [`Op::LoadField`] when the known shapes
//!   agree on the slot;
//! * *available fields*: (object value, slot word) -> the value a
//!   dominating [`Op::LoadField`] read; a later load of the same word is
//!   replaced by it.
//!
//! Kills (the effects of §3.2 as they apply to the operations that exist):
//! a bridge ([`Op::Insn`], any instruction run by the VM: it may run
//! JavaScript or change shapes) clears everything; stores of a field whose
//! slot is not known clear the available fields; [`Op::StoreFieldNum`]
//! kills the available fields of its slot; a [`Op::Safepoint`] kills
//! nothing (a collection changes no shape and no field; a forwarded value
//! live across it gets an extra root slot, [`super::roots`]). Element and
//! typed-array stores, the built-ins' direct helpers and arithmetic change
//! no named property.
//!
//! At a join the shape sets of the values known on every incoming edge are
//! united (dropped above four shapes); a block parameter gets the union of
//! its arguments' sets; available fields are intersected. An entry starts
//! with no facts; a loop header with the shape sets its preheader has for
//! values defined outside the loop, if nothing in the loop may change a
//! shape ([`super::licm::changes_shapes`]), else with none; and with the
//! preheader's available fields of such values whose slot no store in the
//! loop may write ([`super::licm::stored_slots`]).

use std::collections::HashMap;

use super::super::graph::{BlockId, Graph, KINDS_ANY, Op, Term, ValueId};

/// What the pass did.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Stats {
    pub(crate) checks: usize,
    pub(crate) loads: usize,
}

#[derive(Clone, Default, PartialEq)]
struct Facts {
    /// Sorted, distinct shapes, the kinds the value is known to be one of
    /// (a mask as `CheckShape::kinds`; `KINDS_ANY` if none was checked),
    /// and whether the ids are layouts (only `CheckShape { lay: true }` proved it: the
    /// shape has one of those layouts, its prototype is not known).
    shapes: HashMap<ValueId, (Vec<u32>, u32, bool)>,
    fields: HashMap<(ValueId, u32), ValueId>,
}

const MAX_SHAPES: usize = 4;

fn union(a: &[u32], b: &[u32]) -> Option<Vec<u32>> {
    let mut u = a.to_vec();
    for &s in b {
        if !u.contains(&s) {
            u.push(s);
        }
    }
    u.sort_unstable();
    (u.len() <= MAX_SHAPES).then_some(u)
}

/// The fact of a value that has fact `a` on one path and `b` on another.
fn join(a: &(Vec<u32>, u32, bool), b: &(Vec<u32>, u32, bool)) -> Option<(Vec<u32>, u32, bool)> {
    if a.2 != b.2 {
        return None;
    }
    union(&a.0, &b.0).map(|u| (u, a.1 | b.1, a.2))
}

/// Runs the pass on `g`.
pub(crate) fn run(g: &mut Graph) -> Stats {
    let mut stats = Stats::default();
    let order = g.rpo();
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
    let bodies = super::licm::bodies(g);
    let kills: Vec<bool> = bodies
        .iter()
        .map(|b| super::licm::changes_shapes(g, b))
        .collect();
    let stored: Vec<Option<Vec<u32>>> = bodies
        .iter()
        .map(|b| super::licm::stored_slots(g, b))
        .collect();
    let mut header_of: Vec<Option<usize>> = vec![None; n];
    for (li, l) in g.loops.iter().enumerate() {
        header_of[l.header.index()] = Some(li);
    }
    let mut out: Vec<Option<Facts>> = vec![None; n];
    let mut subst: Vec<Option<ValueId>> = vec![None; g.insts.len()];
    let resolve = |s: &[Option<ValueId>], mut v: ValueId| {
        while let Some(w) = s.get(v.index()).copied().flatten() {
            v = w;
        }
        v
    };
    let mut dead = vec![false; g.insts.len()];
    // Constant words (objects of a prototype chain) by value: one key per
    // object, wherever its constant is made.
    let mut canon: HashMap<u64, ValueId> = HashMap::new();
    for &b in &order {
        let bi = b.index();
        // ----------------------------------------------------- meet
        let back = preds[bi].iter().any(|&(p, _)| rank[p.index()] >= rank[bi]);
        let mut f = if let Some(li) = header_of[bi].filter(|_| back && !is_entry[bi]) {
            // A loop header: the preheader's shape facts about values
            // defined outside the loop, if the loop changes no shape.
            let l = &g.loops[li];
            let forward_only_pre = preds[bi]
                .iter()
                .all(|&(p, _)| p == l.pre || rank[p.index()] >= rank[bi]);
            let mut f = Facts::default();
            if forward_only_pre
                && !kills[li]
                && let Some(o) = out[l.pre.index()].as_ref()
            {
                let outside = |v: ValueId| is_const(g, v) || !bodies[li][g.inst(v).block.index()];
                for (&v, s) in &o.shapes {
                    if outside(v) {
                        f.shapes.insert(v, s.clone());
                    }
                }
                if let Some(st) = &stored[li] {
                    for (&(v, slot), &w) in &o.fields {
                        if outside(v) && !st.contains(&slot) {
                            f.fields.insert((v, slot), w);
                        }
                    }
                }
            }
            f
        } else if is_entry[bi] || back || preds[bi].is_empty() {
            Facts::default()
        } else {
            let ins: Vec<(&Facts, BlockId, usize)> = preds[bi]
                .iter()
                .map(|&(p, ei)| (out[p.index()].as_ref().expect("processed"), p, ei))
                .collect();
            let mut m = ins[0].0.clone();
            for &(o, _, _) in &ins[1..] {
                m.shapes
                    .retain(|v, s| match o.shapes.get(v).and_then(|t| join(s, t)) {
                        Some(u) => {
                            *s = u;
                            true
                        }
                        None => false,
                    });
                m.fields.retain(|k, v| o.fields.get(k) == Some(v));
            }
            // Block parameters: the union of their arguments' sets.
            let params = g.block(b).params.clone();
            for (i, &p) in params.iter().enumerate() {
                let mut acc: Option<(Vec<u32>, u32, bool)> = None;
                let mut ok = true;
                for &(o, from, ei) in &ins {
                    let a = resolve(&subst, g.block(from).term.edges()[ei].args[i]);
                    let Some(s) = o.shapes.get(&a) else {
                        ok = false;
                        break;
                    };
                    let next = match &acc {
                        None => Some(s.clone()),
                        Some(u) => join(u, s),
                    };
                    if next.is_none() {
                        ok = false;
                        break;
                    }
                    acc = next;
                }
                if let (true, Some(s)) = (ok, acc) {
                    m.shapes.insert(p, s);
                }
            }
            m
        };
        // ----------------------------------------------- instructions
        let insts = g.block(b).insts.clone();
        for v in insts {
            let op = g.inst(v).op;
            match op {
                Op::CheckShape { set, kinds, lay } => {
                    let o = key(&mut canon, g, resolve(&subst, g.inst(v).args[0]));
                    let mut want: Vec<u32> =
                        g.shape_sets[set as usize].iter().map(|c| c.0).collect();
                    want.sort_unstable();
                    let want_l = if lay { g.set_layouts(set) } else { None };
                    // The facts in the check's terms: shapes for a shape
                    // check; layouts for a layout check (a shape fact gives
                    // its shapes' layouts, unknown ones make it useless).
                    let have = f
                        .shapes
                        .get(&o)
                        .and_then(|(h, p, hl)| match (&want_l, *hl) {
                            (None, false) => Some((h.clone(), *p, false)),
                            (None, true) => None,
                            (Some(_), true) => Some((h.clone(), *p, true)),
                            (Some(_), false) => h
                                .iter()
                                .map(|&s| g.layout_of(s))
                                .collect::<Option<Vec<u32>>>()
                                .map(|mut l| {
                                    l.sort_unstable();
                                    l.dedup();
                                    (l, *p, false)
                                }),
                        });
                    let target = want_l.clone().unwrap_or_else(|| want.clone());
                    match have {
                        Some((h, p, _))
                            if h.iter().all(|s| target.contains(s)) && p & !kinds == 0 =>
                        {
                            dead[v.index()] = true;
                            stats.checks += 1;
                        }
                        Some((h, p, hl)) if want_l.is_none() || hl => {
                            // Same terms: the intersection.
                            let both: Vec<u32> =
                                h.iter().copied().filter(|s| target.contains(s)).collect();
                            let p = p & kinds;
                            f.shapes.insert(
                                o,
                                (
                                    if both.is_empty() { target } else { both },
                                    p,
                                    want_l.is_some(),
                                ),
                            );
                        }
                        Some((_, p, _)) => {
                            // A shape fact the layout check does not cover:
                            // the object now has one of the layouts (the
                            // shape fact is dropped, which is weaker).
                            f.shapes.insert(o, (target, p & kinds, true));
                        }
                        None => {
                            // No fact, or a layout fact before a shape check
                            // (which proves more): the check's own.
                            let p = kinds & f.shapes.get(&o).map_or(KINDS_ANY, |x| x.1);
                            f.shapes.insert(o, (target, p, want_l.is_some()));
                        }
                    }
                }
                Op::LoadField { .. } | Op::LoadFieldPoly { .. } => {
                    let o = key(&mut canon, g, resolve(&subst, g.inst(v).args[0]));
                    let slot = match op {
                        Op::LoadField { slot } => Some(slot),
                        Op::LoadFieldPoly { set } => {
                            // One slot for every shape known.
                            let cases = &g.shape_sets[set as usize];
                            // (Shape facts only: a layout fact's ids are not
                            // the cases' shapes.)
                            let slots: Option<Vec<u64>> =
                                f.shapes.get(&o).filter(|h| !h.2).map(|have| {
                                    have.0
                                        .iter()
                                        .filter_map(|s| {
                                            cases.iter().find(|c| c.0 == *s).map(|c| c.1)
                                        })
                                        .collect()
                                });
                            match (slots, f.shapes.get(&o)) {
                                (Some(k), Some(have))
                                    if k.len() == have.0.len()
                                        && !k.is_empty()
                                        && k.iter().all(|&x| x == k[0]) =>
                                {
                                    let slot = k[0] as u32;
                                    g.insts[v.index()].op = Op::LoadField { slot };
                                    Some(slot)
                                }
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    if let Some(slot) = slot {
                        if let Some(&w) = f.fields.get(&(o, slot)) {
                            subst[v.index()] = Some(w);
                            dead[v.index()] = true;
                            stats.loads += 1;
                        } else {
                            f.fields.insert((o, slot), v);
                        }
                    }
                }
                Op::StoreFieldNum { slot } => {
                    f.fields.retain(|&(_, k), _| k != slot);
                }
                Op::StoreField { slot } => {
                    // Any object may be the one written; this one now holds
                    // the value.
                    f.fields.retain(|&(_, k), _| k != slot);
                    let o = key(&mut canon, g, resolve(&subst, g.inst(v).args[0]));
                    let x = resolve(&subst, g.inst(v).args[1]);
                    f.fields.insert((o, slot), x);
                }
                Op::StoreNamedOwnNum { .. } => {
                    f.fields.clear();
                }
                // A store through a site may change the object's shape.
                Op::Insn(_)
                | Op::ExecInlined { .. }
                | Op::CallLazy { .. }
                | Op::CallWasm { .. }
                | Op::NamedSetV { .. } => f = Facts::default(),
                _ => {}
            }
        }
        if matches!(g.block(b).term, Term::Bridge { .. }) {
            f = Facts::default();
        }
        out[bi] = Some(f);
    }
    if stats.checks + stats.loads > 0 {
        for b in g.blocks.iter_mut() {
            b.insts.retain(|v| !dead[v.index()]);
        }
        let s = subst;
        g.substitute(&|v| resolve(&s, v));
    }
    stats
}

/// Whether `v` is a constant word.
fn is_const(g: &Graph, v: ValueId) -> bool {
    matches!(g.inst(v).op, Op::ConstWord(_))
}

/// The fact key of value `v`: a constant word's first value (constants
/// are the same object wherever they are made), else `v`.
fn key(canon: &mut HashMap<u64, ValueId>, g: &Graph, v: ValueId) -> ValueId {
    match g.inst(v).op {
        Op::ConstWord(w) => *canon.entry(w).or_insert(v),
        _ => v,
    }
}
