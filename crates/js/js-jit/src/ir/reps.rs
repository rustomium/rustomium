//! Phi representation selection (design-jsir.md §5.7), stage (a) form.
//!
//! The builder takes the representations of opt1's plan, per register. This
//! pass selects them per value at joins. A tagged block parameter becomes an
//! `Int32` or `Float64` parameter when every value reaching it is a box of a
//! Number of that kind, another parameter selected the same way, or (on an
//! edge from a loop or handler entry) a word loaded from the frame that may
//! be speculated to be a Number (a checked unbox on that edge, `REASON_ENTRY`
//! on failure, not again once it failed). This catches the Numbers that live
//! in registers the plan keeps boxed (reused temporaries, registers also used
//! as objects elsewhere, loop variables without a numeric definition the plan
//! accepts).
//!
//! Uses of a selected parameter that unbox it read it directly; every other
//! use reads one box made at the start of its block. Nothing else changes:
//! the home slots still receive every tagged write, so frame states and
//! rooting are as before (a slot holds the boxed Number of the parameter).

use std::collections::HashMap;

use super::analysis::REASON_ENTRY;
use super::graph::{BlockId, BlockKind, Graph, InstData, Op, Slot, Term, ValueId};
use super::state::{FrameState, Mode};
use super::types::{Rep, Type};

/// Where a value reaching a candidate parameter comes from.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Src {
    /// `BoxInt32(x)`.
    Int(ValueId),
    /// `BoxFloat64(x)`.
    Float(ValueId),
    /// Another candidate parameter.
    Param(ValueId),
    /// A word of register `r` loaded by a loop or handler entry.
    Entry(u32),
    /// Anything else (the parameter stays tagged).
    Bad,
}

/// One argument of an edge into a candidate parameter.
struct Incoming {
    /// The block whose terminator has the edge, the edge's index among its
    /// edges, the argument's index.
    from: BlockId,
    edge: usize,
    arg: usize,
    param: ValueId,
    src: Src,
}

/// Selects the representations of tagged block parameters (see the module
/// docs). `entry_ok(r)`: whether register `r` may be speculated at an
/// entry. Returns how many parameters were unboxed.
pub(crate) fn select(g: &mut Graph, entry_ok: &dyn Fn(u32) -> bool) -> usize {
    // ------------------------------------------------------- candidates
    let mut is_cand: HashMap<ValueId, BlockId> = HashMap::new();
    for (bi, b) in g.blocks.iter().enumerate() {
        for &p in &b.params {
            if g.inst(p).rep == Rep::Tagged {
                is_cand.insert(p, BlockId(bi as u32));
            }
        }
    }
    let mut incoming = Vec::new();
    for (bi, b) in g.blocks.iter().enumerate() {
        for (ei, e) in b.term.edges().iter().enumerate() {
            let target = g.block(e.to);
            for (ai, (&a, &p)) in e.args.iter().zip(&target.params).enumerate() {
                if !is_cand.contains_key(&p) {
                    continue;
                }
                let d = g.inst(a);
                let src = match d.op {
                    Op::BoxInt32 => Src::Int(d.args[0]),
                    Op::BoxFloat64 => Src::Float(d.args[0]),
                    Op::Param(_) if is_cand.contains_key(&a) => Src::Param(a),
                    Op::FrameLoad(Slot::Reg(r))
                        if matches!(b.kind, BlockKind::PcEntry(_)) && entry_ok(r) =>
                    {
                        Src::Entry(r)
                    }
                    _ => Src::Bad,
                };
                incoming.push(Incoming {
                    from: BlockId(bi as u32),
                    edge: ei,
                    arg: ai,
                    param: p,
                    src,
                });
            }
        }
    }
    // Only parameters something unboxes, or that feed another candidate,
    // are worth it.
    let mut wanted: HashMap<ValueId, bool> = is_cand.keys().map(|&p| (p, false)).collect();
    for d in &g.insts {
        if matches!(
            d.op,
            Op::UnboxNumber | Op::CheckedUnboxNumber | Op::UnboxInt32
        ) && let Some(w) = wanted.get_mut(&d.args[0])
        {
            *w = true;
        }
    }
    for i in &incoming {
        if let Src::Param(q) = i.src
            && let Some(w) = wanted.get_mut(&q)
        {
            *w = true;
        }
    }
    let mut alive: HashMap<ValueId, bool> = wanted.clone();
    // A parameter some edge does not reach (no incoming) stays tagged.
    for (&p, a) in alive.iter_mut() {
        if !incoming.iter().any(|i| i.param == p) {
            *a = false;
        }
    }
    loop {
        let mut changed = false;
        for i in &incoming {
            if !alive[&i.param] {
                continue;
            }
            let bad = match i.src {
                Src::Bad => true,
                Src::Param(q) => !alive[&q],
                _ => false,
            };
            if bad {
                alive.insert(i.param, false);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    // Int32 where every source is an int32 (entries are speculated as
    // doubles: a double at an entry would deopt an int32 check).
    let mut int: HashMap<ValueId, bool> = alive.clone();
    loop {
        let mut changed = false;
        for i in &incoming {
            if !int[&i.param] {
                continue;
            }
            let ok = match i.src {
                Src::Int(_) => true,
                Src::Param(q) => int[&q],
                _ => false,
            };
            if !ok {
                int.insert(i.param, false);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let rep_of = |p: ValueId| -> Option<Rep> {
        match (alive.get(&p), int.get(&p)) {
            (Some(true), Some(true)) => Some(Rep::Int32),
            (Some(true), _) => Some(Rep::Float64),
            _ => None,
        }
    };
    let selected: Vec<ValueId> = alive.iter().filter(|&(_, &a)| a).map(|(&p, _)| p).collect();
    if selected.is_empty() {
        return 0;
    }

    // ---------------------------------------------------------- rewrite
    for &p in &selected {
        let rep = rep_of(p).expect("selected");
        let d = &mut g.insts[p.index()];
        d.rep = rep;
        d.ty = if rep == Rep::Int32 {
            Type::INT32
        } else {
            Type::NUMBER
        };
    }
    // Instructions made from here on take unboxed operands already.
    let built = g.insts.len();
    // Edge arguments into selected parameters: the unboxed values.
    for i in &incoming {
        let Some(prep) = rep_of(i.param) else {
            continue;
        };
        let pc = g.block(i.from).pc;
        let v = match i.src {
            Src::Int(x) | Src::Param(x) | Src::Float(x) => {
                let from_rep = match i.src {
                    Src::Int(_) => Rep::Int32,
                    Src::Float(_) => Rep::Float64,
                    _ => rep_of(x).expect("a selected parameter"),
                };
                if from_rep == prep {
                    x
                } else {
                    g.push(
                        i.from,
                        Op::Int32ToFloat64,
                        vec![x],
                        Rep::Float64,
                        Type::NUMBER,
                        None,
                        pc,
                    )
                }
            }
            Src::Entry(r) => {
                // A failed check leaves the frame as it is: the interpreter
                // runs from the entry pc.
                let st = g.add_state(FrameState {
                    pc,
                    mode: Mode::Before,
                    reason: REASON_ENTRY | r,
                    acc: None,
                    regs: Vec::new(),
                    inlined: None,
                });
                let w = edge_arg(g, i.from, i.edge, i.arg);
                g.push(
                    i.from,
                    Op::CheckedUnboxNumber,
                    vec![w],
                    Rep::Float64,
                    Type::NUMBER,
                    Some(st),
                    pc,
                )
            }
            Src::Bad => unreachable!("not selected"),
        };
        set_edge_arg(g, i.from, i.edge, i.arg, v);
    }
    // Other uses: unboxing reads the parameter, the rest a box.
    let mut boxes: HashMap<ValueId, ValueId> = HashMap::new();
    let mut subst: HashMap<ValueId, ValueId> = HashMap::new();
    let mut remove: Vec<ValueId> = Vec::new();
    let sel: HashMap<ValueId, Rep> = selected
        .iter()
        .map(|&p| (p, rep_of(p).expect("selected")))
        .collect();
    let mut box_of = |g: &mut Graph, p: ValueId| -> ValueId {
        if let Some(&b) = boxes.get(&p) {
            return b;
        }
        let blk = g.inst(p).block;
        let pc = g.block(blk).pc;
        let (op, ty) = if sel[&p] == Rep::Int32 {
            (Op::BoxInt32, Type::INT32)
        } else {
            (Op::BoxFloat64, Type::NUMBER)
        };
        let b = ValueId(g.insts.len() as u32);
        g.insts.push(InstData {
            op,
            args: vec![p],
            ty,
            rep: Rep::Tagged,
            state: None,
            block: blk,
            pc,
        });
        g.block_mut(blk).insts.insert(0, b);
        boxes.insert(p, b);
        b
    };
    for vi in 0..built {
        let v = ValueId(vi as u32);
        if matches!(g.inst(v).op, Op::Param(_)) || g.inst(v).args.is_empty() {
            continue;
        }
        let d = g.inst(v).clone();
        for (k, &a) in d.args.iter().enumerate() {
            let Some(&prep) = sel.get(&a) else {
                continue;
            };
            match (d.op, prep) {
                (Op::UnboxNumber | Op::CheckedUnboxNumber, Rep::Float64)
                | (Op::UnboxInt32, Rep::Int32) => {
                    subst.insert(v, a);
                    remove.push(v);
                }
                (Op::UnboxNumber | Op::CheckedUnboxNumber, _) => {
                    let m = &mut g.insts[vi];
                    m.op = Op::Int32ToFloat64;
                    m.state = None;
                }
                (Op::UnboxInt32, _) => {
                    g.insts[vi].op = Op::TruncateFloat64ToInt32;
                }
                _ => {
                    let b = box_of(g, a);
                    g.insts[vi].args[k] = b;
                }
            }
        }
    }
    // Terminators: branch conditions are Booleans; edge arguments into
    // parameters that stay tagged get the box.
    for bi in 0..g.blocks.len() {
        let b = BlockId(bi as u32);
        let edges = g.block(b).term.edges().len();
        for ei in 0..edges {
            let (to, nargs) = {
                let e = g.block(b).term.edges()[ei];
                (e.to, e.args.len())
            };
            for ai in 0..nargs {
                let a = edge_arg(g, b, ei, ai);
                let param = g.block(to).params[ai];
                if sel.contains_key(&a) && g.inst(param).rep == Rep::Tagged {
                    let bx = box_of(g, a);
                    set_edge_arg(g, b, ei, ai, bx);
                }
            }
        }
    }
    // Substitute removed unboxes (transitively) and drop them.
    let resolve = |mut v: ValueId| {
        while let Some(&w) = subst.get(&v) {
            v = w;
        }
        v
    };
    for d in g.insts.iter_mut() {
        for a in d.args.iter_mut() {
            *a = resolve(*a);
        }
    }
    for b in g.blocks.iter_mut() {
        if let Term::Branch { cond, .. } = &mut b.term {
            *cond = resolve(*cond);
        }
        for e in edges_mut(&mut b.term) {
            for a in e.args.iter_mut() {
                *a = resolve(*a);
            }
        }
    }
    for s in g.states.iter_mut() {
        if let Some(a) = s.acc.as_mut() {
            *a = resolve(*a);
        }
        for (_, v) in s.regs.iter_mut() {
            *v = resolve(*v);
        }
        if let Some(f) = s.inlined.as_mut() {
            f.acc = resolve(f.acc);
            for v in f.regs.iter_mut() {
                *v = resolve(*v);
            }
        }
    }
    for v in remove {
        let blk = g.inst(v).block;
        g.block_mut(blk).insts.retain(|&i| i != v);
    }
    selected.len()
}

fn edges_mut(t: &mut Term) -> Vec<&mut super::graph::Edge> {
    match t {
        Term::Unset | Term::Return { .. } => Vec::new(),
        Term::Jump(e) => vec![e],
        Term::Branch { then, else_, .. } => vec![then, else_],
        Term::Bridge { next, target, .. } => next.iter_mut().chain(target.iter_mut()).collect(),
    }
}

fn edge_arg(g: &Graph, b: BlockId, edge: usize, arg: usize) -> ValueId {
    g.block(b).term.edges()[edge].args[arg]
}

fn set_edge_arg(g: &mut Graph, b: BlockId, edge: usize, arg: usize, v: ValueId) {
    edges_mut(&mut g.block_mut(b).term)[edge].args[arg] = v;
}
