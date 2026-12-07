//! Typed-array views and bounds checks in loops (design-jsir.md §5.5,
//! §5.6, stage (e); §14.29).
//!
//! **Views.** The builder emits, per typed element access, the array's
//! [`Op::TypedView`] (the checks of the array and its buffer, the data
//! address) with [`Op::TypedKind`] and [`Op::TypedLength`], then the
//! access through them. Only JavaScript can detach, resize or transfer a
//! buffer, so a view stays valid until the next operation that may run
//! JavaScript ([`may_run_js`]):
//!
//! * [`hoist_views`]: in a loop that runs no JavaScript, the views of
//!   arrays defined outside it move to its preheader (inner loops first,
//!   so a view climbs as far out as the loops allow) with the loop's entry
//!   state and the `REASON_HOISTED` reason of their access (the view may
//!   now run where the access did not: it may fail where the original
//!   never ran; the next compilation then hoists nothing of that access);
//! * [`share_views`]: a view, kind or length of an array whose value is
//!   available (computed on every path here with no JavaScript since)
//!   is replaced by it.
//!
//! **Bounds checks** ([`hoist_bounds`]), after [`super::ranges`] dropped
//! the ones it proves: in a loop whose access has a view from outside the
//! loop,
//!
//! * an index defined outside the loop is checked once in the preheader
//!   ([`Op::CheckBounds`]);
//! * an index `q + k` ([`super::ranges::affine`]) for an induction
//!   variable `q` of the loop (a header parameter that every back-edge
//!   sets to `q + step`, `step` a constant) is checked in the preheader
//!   for every iteration at once ([`Op::CheckIvBounds`]), when the loop's
//!   header ends in its test `p < bound` (`<=`; `>` / `>=` counting down)
//!   for an induction variable `p` stepping by one and a `bound` defined
//!   outside the loop, and the access is under the test's stay edge.
//!   The check knows the iterations the test lets run, so a loop that
//!   runs none checks nothing.
//!
//! The access then has no check of its own. A hoisted check that fails
//! deopts with `REASON_HOISTED | pc` of the access; the next compilation
//! keeps that access's check in the loop.
//!
//! **Dense elements** (design-jsir.md §14.30) go the same way: a dense
//! access whose site never missed is a [`Op::DenseView`] (the object's
//! checks, the address of its elements) with its [`Op::DenseLength`] and
//! the access; the view stays valid until an operation that may change
//! elements ([`may_change_elements`]). [`hoist_dense`] moves the views and
//! the Arrays' `length` loads out of loops that change no elements, with a
//! `CheckPacked` when both move (the loop test on `length` then bounds the
//! accesses); [`share_views`] shares them; [`hoist_bounds`] hoists their
//! bounds checks. The hole check stays in every access.

use std::collections::HashMap;

use super::super::analysis::{REASON_HOISTED, REASON_PACKED};
use super::super::effects::{may_change_elements, may_run_js};
use super::super::graph::{Arith, BlockId, Cmp, Graph, Loop, Op, Term, ValueId};
use super::super::state::{FrameState, Mode};
use super::super::types::{Rep, Type};
use super::ranges::{affine, dominates, idoms};

/// What the pass did.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Stats {
    pub(crate) views_hoisted: usize,
    pub(crate) views_shared: usize,
    pub(crate) checks_hoisted: usize,
    /// Dense views and Array lengths moved to preheaders, and
    /// `CheckPacked`s made there.
    pub(crate) dense_hoisted: usize,
    pub(crate) lengths_hoisted: usize,
    pub(crate) packed: usize,
}

/// Whether anything in `body` (a loop's blocks) may run JavaScript.
pub(crate) fn runs_js(g: &Graph, body: &[bool]) -> bool {
    g.blocks.iter().enumerate().any(|(bi, b)| {
        body[bi]
            && (matches!(b.term, Term::Bridge { .. })
                || b.insts.iter().any(|&v| may_run_js(g, g.inst(v).op)))
    })
}

/// Whether anything in `body` (a loop's blocks) may add or remove
/// elements, move an element vector or change an Array's `length`
/// ([`may_change_elements`]).
pub(crate) fn changes_elements(g: &Graph, body: &[bool]) -> bool {
    g.blocks.iter().enumerate().any(|(bi, b)| {
        body[bi]
            && (matches!(b.term, Term::Bridge { .. })
                || b.insts
                    .iter()
                    .any(|&v| may_change_elements(g, g.inst(v).op)))
    })
}

/// The loops of `g` with their bodies, inner loops (smaller bodies) first.
fn loops_inner_first(g: &Graph) -> Vec<(usize, Vec<bool>)> {
    let mut ls: Vec<(usize, Vec<bool>)> = super::licm::bodies(g).into_iter().enumerate().collect();
    ls.sort_by_key(|(_, b)| b.iter().filter(|&&x| x).count());
    ls
}

/// The deopt state of a check hoisted into `l`'s preheader for the
/// access at `pc`.
fn hoisted_state(g: &mut Graph, l: &Loop, pc: u32) -> super::super::graph::StateId {
    g.add_state(FrameState {
        pc: l.pc,
        mode: Mode::Before,
        reason: REASON_HOISTED | pc,
        acc: None,
        regs: l.state_regs.clone(),
        inlined: Vec::new(),
        sunk: Vec::new(),
    })
}

fn no_hoist(g: &Graph, pc: u32) -> bool {
    g.no_hoist.get(pc as usize).copied().unwrap_or(true)
}

/// What [`hoist_dense`] found of one object in a loop.
struct DenseUses {
    o: ValueId,
    /// The views, the first one's pc, whether one is for a store, whether
    /// one of their accesses must not be hoisted.
    views: Vec<ValueId>,
    view_pc: u32,
    store: bool,
    stop: bool,
    /// The `length` loads, the first one's pc, whether one must not be
    /// hoisted.
    lens: Vec<ValueId>,
    len_pc: u32,
    len_stop: bool,
}

/// Moves the dense views ([`Op::DenseView`], with their lengths) of
/// objects defined outside loops that change no elements
/// ([`changes_elements`]), and the `length` loads of such Arrays
/// ([`Op::LoadArrayLength`]), to the loops' preheaders (inner loops
/// first), with the loop's entry state and the `REASON_HOISTED` reason of
/// their instruction. When both move, an [`Op::CheckPacked`] (reason
/// `REASON_HOISTED | REASON_PACKED` of the `length` load) makes the
/// hoisted `length` the view's length, so a loop test `i < a.length`
/// bounds the accesses ([`super::ranges`]). Returns how many views and
/// lengths moved and how many `CheckPacked`s were made.
pub(crate) fn hoist_dense(g: &mut Graph) -> (usize, usize, usize) {
    let mut moved = (0, 0, 0);
    if g.loops.is_empty() {
        return moved;
    }
    for (li, body) in loops_inner_first(g) {
        if changes_elements(g, &body) {
            continue;
        }
        let order = g.rpo();
        let idom = idoms(g, &order);
        let l = g.loops[li].clone();
        if idom[l.header.index()] != Some(l.pre) {
            continue;
        }
        let mut objs: Vec<DenseUses> = Vec::new();
        for (bi, b) in g.blocks.iter().enumerate() {
            if !body[bi] || !dominates(&idom, l.pre, BlockId(bi as u32)) {
                continue;
            }
            for &v in &b.insts {
                let d = g.inst(v);
                let store = match d.op {
                    Op::DenseView { store } => Some(store),
                    Op::LoadArrayLength => None,
                    _ => continue,
                };
                let o = d.args[0];
                if body[g.inst(o).block.index()] {
                    continue;
                }
                let stop = no_hoist(g, d.pc);
                let i = match objs.iter().position(|x| x.o == o) {
                    Some(i) => i,
                    None => {
                        objs.push(DenseUses {
                            o,
                            views: Vec::new(),
                            view_pc: d.pc,
                            store: false,
                            stop: false,
                            lens: Vec::new(),
                            len_pc: d.pc,
                            len_stop: false,
                        });
                        objs.len() - 1
                    }
                };
                let x = &mut objs[i];
                match store {
                    Some(st) => {
                        if x.views.is_empty() {
                            x.view_pc = d.pc;
                        }
                        x.views.push(v);
                        x.store |= st;
                        x.stop |= stop;
                    }
                    None => {
                        if x.lens.is_empty() {
                            x.len_pc = d.pc;
                        }
                        x.lens.push(v);
                        x.len_stop |= stop;
                    }
                }
            }
        }
        let mut map: HashMap<ValueId, ValueId> = HashMap::new();
        let mut gone: Vec<ValueId> = Vec::new();
        for x in objs {
            let mut len0 = None;
            if !x.lens.is_empty() && !x.len_stop {
                let st = hoisted_state(g, &l, x.len_pc);
                let v = g.push(
                    l.pre,
                    Op::LoadArrayLength,
                    vec![x.o],
                    Rep::Int32,
                    Type::INT32,
                    Some(st),
                    l.pc,
                );
                for &w in &x.lens {
                    map.insert(w, v);
                    gone.push(w);
                }
                len0 = Some(v);
                moved.1 += 1;
            }
            if x.views.is_empty() || x.stop {
                continue;
            }
            let st = hoisted_state(g, &l, x.view_pc);
            let view = g.push(
                l.pre,
                Op::DenseView { store: x.store },
                vec![x.o],
                Rep::Word,
                Type::ANY,
                Some(st),
                l.pc,
            );
            let packed =
                len0.filter(|_| !g.no_packed.get(x.len_pc as usize).copied().unwrap_or(true));
            let len = match packed {
                Some(n) => {
                    let st = g.add_state(FrameState {
                        reason: REASON_HOISTED | REASON_PACKED | x.len_pc,
                        ..g.state(st).clone()
                    });
                    g.push(
                        l.pre,
                        Op::CheckPacked,
                        vec![x.o, view],
                        Rep::Tagged,
                        Type::BOT,
                        Some(st),
                        l.pc,
                    );
                    moved.2 += 1;
                    n
                }
                None => g.push(
                    l.pre,
                    Op::DenseLength,
                    vec![x.o, view],
                    Rep::Int32,
                    Type::INT32,
                    None,
                    l.pc,
                ),
            };
            moved.0 += 1;
            for &v in &x.views {
                map.insert(v, view);
                gone.push(v);
            }
            // The lengths of the moved views.
            for b in &g.blocks {
                for &w in &b.insts {
                    let d = g.inst(w);
                    if d.op == Op::DenseLength && map.get(&d.args[1]) == Some(&view) {
                        map.insert(w, len);
                        gone.push(w);
                    }
                }
            }
        }
        if gone.is_empty() {
            continue;
        }
        for b in g.blocks.iter_mut() {
            b.insts.retain(|v| !gone.contains(v));
        }
        g.substitute(&|v| map.get(&v).copied().unwrap_or(v));
    }
    moved
}

/// Moves the views (and their kinds and lengths) of arrays defined
/// outside loops that run no JavaScript to the loops' preheaders.
/// Returns how many views moved.
pub(crate) fn hoist_views(g: &mut Graph) -> usize {
    if g.loops.is_empty() {
        return 0;
    }
    let mut moved = 0;
    for (li, body) in loops_inner_first(g) {
        if runs_js(g, &body) {
            continue;
        }
        let order = g.rpo();
        let idom = idoms(g, &order);
        let l = g.loops[li].clone();
        if idom[l.header.index()] != Some(l.pre) {
            continue;
        }
        // The views to move: array value -> (the first access pc, the
        // views, whether one of its accesses must not be hoisted).
        let mut views: Vec<(ValueId, u32, Vec<ValueId>, bool)> = Vec::new();
        for (bi, b) in g.blocks.iter().enumerate() {
            if !body[bi] || !dominates(&idom, l.pre, BlockId(bi as u32)) {
                continue;
            }
            for &v in &b.insts {
                let d = g.inst(v);
                if d.op != Op::TypedView {
                    continue;
                }
                let o = d.args[0];
                if body[g.inst(o).block.index()] {
                    continue;
                }
                // One failed hoisted view of an array keeps all of its views
                // in the loop (they would fail the same way).
                let stop = no_hoist(g, d.pc);
                match views.iter_mut().find(|x| x.0 == o) {
                    Some(x) => {
                        x.2.push(v);
                        x.3 |= stop;
                    }
                    None => views.push((o, d.pc, vec![v], stop)),
                }
            }
        }
        if views.is_empty() {
            continue;
        }
        let mut map: HashMap<ValueId, ValueId> = HashMap::new();
        let mut gone: Vec<ValueId> = Vec::new();
        for (o, pc, vs, _) in views.into_iter().filter(|x| !x.3) {
            let st = hoisted_state(g, &l, pc);
            let view = g.push(
                l.pre,
                Op::TypedView,
                vec![o],
                Rep::Word,
                Type::ANY,
                Some(st),
                l.pc,
            );
            let kind = g.push(
                l.pre,
                Op::TypedKind,
                vec![o, view],
                Rep::Int32,
                Type::INT32,
                None,
                l.pc,
            );
            let len = g.push(
                l.pre,
                Op::TypedLength,
                vec![o, view],
                Rep::Int32,
                Type::INT32,
                None,
                l.pc,
            );
            moved += 1;
            for v in vs {
                map.insert(v, view);
                gone.push(v);
            }
            // The kinds and lengths of the moved views.
            for b in &g.blocks {
                for &x in &b.insts {
                    let d = g.inst(x);
                    if matches!(d.op, Op::TypedKind | Op::TypedLength)
                        && map.get(&d.args[1]) == Some(&view)
                    {
                        map.insert(x, if d.op == Op::TypedKind { kind } else { len });
                        gone.push(x);
                    }
                }
            }
        }
        for b in g.blocks.iter_mut() {
            b.insts.retain(|v| !gone.contains(v));
        }
        g.substitute(&|v| map.get(&v).copied().unwrap_or(v));
    }
    moved
}

/// [`share_views`]' keys of typed-array views, kinds and lengths (the
/// others are dense ones, which operations that change elements end).
const TYPED_TAGS: u8 = 2;

/// Replaces views, kinds and lengths available on every path (with no
/// operation that may run JavaScript since; for dense views and lengths and
/// Array lengths, none that may change elements) by the earlier value, and
/// drops a `CheckPacked` of an object that passed one. Returns how many
/// were replaced.
pub(crate) fn share_views(g: &mut Graph) -> usize {
    type Avail = HashMap<(u8, ValueId), ValueId>;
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
    let mut header_of: Vec<Option<usize>> = vec![None; n];
    for (li, l) in g.loops.iter().enumerate() {
        header_of[l.header.index()] = Some(li);
    }
    let pure_loop: Vec<bool> = bodies.iter().map(|b| !runs_js(g, b)).collect();
    let fixed_elems: Vec<bool> = bodies.iter().map(|b| !changes_elements(g, b)).collect();
    let mut out: Vec<Option<Avail>> = vec![None; n];
    let mut subst: HashMap<ValueId, ValueId> = HashMap::new();
    let mut dead: Vec<ValueId> = Vec::new();
    let resolve = |s: &HashMap<ValueId, ValueId>, mut v: ValueId| {
        while let Some(&w) = s.get(&v) {
            v = w;
        }
        v
    };
    for &b in &order {
        let bi = b.index();
        let back = preds[bi].iter().any(|&(p, _)| rank[p.index()] >= rank[bi]);
        let mut a: Avail = if let Some(li) = header_of[bi].filter(|_| back && !is_entry[bi]) {
            // A loop header: the preheader's views, if the loop runs no
            // JavaScript (the values are defined before the loop).
            let l = &g.loops[li];
            let only = preds[bi]
                .iter()
                .all(|&(p, _)| p == l.pre || rank[p.index()] >= rank[bi]);
            match (&out[l.pre.index()], only && pure_loop[li]) {
                (Some(o), true) => {
                    let mut o = o.clone();
                    if !fixed_elems[li] {
                        o.retain(|k, _| k.0 <= TYPED_TAGS);
                    }
                    o
                }
                _ => Avail::new(),
            }
        } else if is_entry[bi] || back || preds[bi].is_empty() {
            Avail::new()
        } else {
            let mut ins = preds[bi].iter().map(|&(p, _)| out[p.index()].as_ref());
            let first = ins.next().flatten().cloned().unwrap_or_default();
            ins.fold(first, |mut m, o| {
                match o {
                    Some(o) => m.retain(|k, v| o.get(k) == Some(v)),
                    None => m.clear(),
                }
                m
            })
        };
        for &v in &g.block(b).insts {
            let d = g.inst(v);
            let tag = match d.op {
                Op::TypedView => 0,
                Op::TypedKind => 1,
                Op::TypedLength => 2,
                Op::DenseView { store: false } => 3,
                Op::DenseLength => 4,
                Op::LoadArrayLength => 5,
                Op::DenseView { store: true } => 6,
                Op::CheckPacked => 7,
                op if may_run_js(g, op) => {
                    a.clear();
                    continue;
                }
                op if may_change_elements(g, op) => {
                    a.retain(|k, _| k.0 <= TYPED_TAGS);
                    continue;
                }
                _ => continue,
            };
            let o = resolve(&subst, d.args[0]);
            match a.get(&(tag, o)) {
                Some(&w) => {
                    subst.insert(v, w);
                    dead.push(v);
                }
                None => {
                    a.insert((tag, o), v);
                    // A store view serves loads too.
                    if tag == 6 {
                        a.entry((3, o)).or_insert(v);
                    }
                }
            }
        }
        if matches!(g.block(b).term, Term::Bridge { .. }) {
            a.clear();
        }
        out[bi] = Some(a);
    }
    if dead.is_empty() {
        return 0;
    }
    for b in g.blocks.iter_mut() {
        b.insts.retain(|v| !dead.contains(v));
    }
    let s = subst;
    g.substitute(&|v| resolve(&s, v));
    dead.len()
}

/// A loop's test: the induction variable `p` (a header parameter, its
/// index), its start (the preheader's argument), the bound (defined
/// outside the loop), the comparison `p cmp bound` that keeps the loop
/// running, whether `p` counts down, and the block the stay edge enters.
struct Test {
    p0: ValueId,
    bound: ValueId,
    cmp: Cmp,
    dec: bool,
    stay: BlockId,
}

/// The constant step of header parameter `i` of loop `l` (every
/// back-edge sets it to the same `param + step`), if any.
fn iv_step(
    g: &Graph,
    l: &Loop,
    body: &[bool],
    preds: &[Vec<(BlockId, usize)>],
    i: usize,
) -> Option<i64> {
    let p = g.block(l.header).params[i];
    let mut arg: Option<ValueId> = None;
    for &(q, ei) in &preds[l.header.index()] {
        if q == l.pre {
            continue;
        }
        if !body[q.index()] {
            return None;
        }
        let a = g.block(q).term.edges()[ei].args[i];
        if arg.is_some_and(|x| x != a) {
            return None;
        }
        arg = Some(a);
    }
    let a = arg?;
    let d = g.inst(a);
    let int = |v: ValueId| match g.inst(v).op {
        Op::ConstInt32(c) => Some(i64::from(c)),
        _ => None,
    };
    let float = |v: ValueId| match g.inst(v).op {
        Op::ConstFloat64(b) => {
            let f = f64::from_bits(b);
            (f.fract() == 0.0 && f.abs() <= 65536.0).then_some(f as i64)
        }
        Op::Int32ToFloat64 => int(g.inst(v).args[0]),
        _ => None,
    };
    let s = match d.op {
        Op::CheckedInt32Step(s) | Op::Int32Step(s) if d.args[0] == p => i64::from(s),
        Op::CheckedInt32Arith(Arith::Add) | Op::Int32Arith(Arith::Add) if d.args[0] == p => {
            int(d.args[1])?
        }
        Op::CheckedInt32Arith(Arith::Add) | Op::Int32Arith(Arith::Add) if d.args[1] == p => {
            int(d.args[0])?
        }
        Op::CheckedInt32Arith(Arith::Sub) | Op::Int32Arith(Arith::Sub) if d.args[0] == p => {
            -int(d.args[1])?
        }
        Op::Float64Arith(Arith::Add) if d.args[0] == p => float(d.args[1])?,
        Op::Float64Arith(Arith::Add) if d.args[1] == p => float(d.args[0])?,
        Op::Float64Arith(Arith::Sub) if d.args[0] == p => -float(d.args[1])?,
        _ => return None,
    };
    (s != 0 && s.abs() <= 65536).then_some(s)
}

/// The test of loop `l` (see [`Test`]), if its header ends in one.
fn loop_test(g: &Graph, l: &Loop, body: &[bool], preds: &[Vec<(BlockId, usize)>]) -> Option<Test> {
    let hb = g.block(l.header);
    let Term::Branch { cond, then, else_ } = &hb.term else {
        return None;
    };
    let (stay, then_stays) = match (body[then.to.index()], body[else_.to.index()]) {
        (true, false) => (then.to, true),
        (false, true) => (else_.to, false),
        _ => return None,
    };
    if stay == l.header {
        return None;
    }
    let d = g.inst(*cond);
    let (cmp, float) = match d.op {
        Op::Int32Compare(c) => (c, false),
        Op::Float64Compare(c) => (c, true),
        _ => return None,
    };
    // A double comparison is false for NaN: its negation says nothing.
    if float && !then_stays {
        return None;
    }
    let cmp = if then_stays {
        cmp
    } else {
        match cmp {
            Cmp::Lt => Cmp::Ge,
            Cmp::Le => Cmp::Gt,
            Cmp::Gt => Cmp::Le,
            Cmp::Ge => Cmp::Lt,
            _ => return None,
        }
    };
    let pre_args = g
        .block(l.pre)
        .term
        .edges()
        .into_iter()
        .find(|e| e.to == l.header)?
        .args
        .clone();
    let param = |v: ValueId| -> Option<usize> {
        let v = match g.inst(v).op {
            Op::Int32ToFloat64 if float => g.inst(v).args[0],
            _ => v,
        };
        hb.params.iter().position(|&p| p == v)
    };
    // The bound: invariant (see [`invariant`]; computed again in the
    // preheader), without a conversion of an int32 to a double.
    let outside = |v: ValueId| -> Option<ValueId> {
        let v = match g.inst(v).op {
            Op::Int32ToFloat64 => g.inst(v).args[0],
            _ => v,
        };
        invariant(g, body, v, 3).then_some(v)
    };
    let (x, y) = (d.args[0], d.args[1]);
    let (i, bound, cmp) = match (param(x), param(y)) {
        (Some(i), _) if outside(y).is_some() => (i, outside(y)?, cmp),
        (_, Some(i)) if outside(x).is_some() => {
            let c = match cmp {
                Cmp::Lt => Cmp::Gt,
                Cmp::Le => Cmp::Ge,
                Cmp::Gt => Cmp::Lt,
                Cmp::Ge => Cmp::Le,
                c => c,
            };
            (i, outside(x)?, c)
        }
        _ => return None,
    };
    let dec = match (iv_step(g, l, body, preds, i)?, cmp) {
        (1, Cmp::Lt | Cmp::Le) => false,
        (-1, Cmp::Gt | Cmp::Ge) => true,
        _ => return None,
    };
    if !matches!(g.inst(bound).rep, Rep::Int32 | Rep::Float64) {
        return None;
    }
    Some(Test {
        p0: *pre_args.get(i)?,
        bound,
        cmp,
        dec,
        stay,
    })
}

/// Whether `v` is invariant in the loop with blocks `body`: defined
/// outside it, a constant, or (up to `depth` levels) a pure operation on
/// invariant values that [`materialize`] can compute in the preheader.
fn invariant(g: &Graph, body: &[bool], v: ValueId, depth: u32) -> bool {
    let d = g.inst(v);
    if !body[d.block.index()] {
        return true;
    }
    match d.op {
        Op::ConstInt32(_) | Op::ConstFloat64(_) => true,
        Op::Float64Arith(Arith::Add | Arith::Sub | Arith::Mul)
        | Op::Int32Arith(Arith::Add | Arith::Sub | Arith::Mul)
        | Op::Int32ToFloat64
            if depth > 0 && d.state.is_none() =>
        {
            d.args.iter().all(|&a| invariant(g, body, a, depth - 1))
        }
        _ => false,
    }
}

/// `v` (see [`invariant`]) available in the preheader `pre` of the loop
/// with blocks `body`: itself, or a copy of its computation at the end of
/// `pre` (`copies` maps the values copied).
fn materialize(
    g: &mut Graph,
    body: &[bool],
    pre: BlockId,
    pc: u32,
    v: ValueId,
    copies: &mut HashMap<ValueId, ValueId>,
) -> ValueId {
    if !body[g.inst(v).block.index()] {
        return v;
    }
    if let Some(&c) = copies.get(&v) {
        return c;
    }
    let d = g.inst(v);
    let (op, rep, ty, args) = (d.op, d.rep, d.ty, d.args.clone());
    let args: Vec<ValueId> = args
        .into_iter()
        .map(|a| materialize(g, body, pre, pc, a, copies))
        .collect();
    let c = g.push(pre, op, args, rep, ty, None, pc);
    copies.insert(v, c);
    c
}

/// `v` as `root + inv + k` for a loop with blocks `body`: `inv` a value
/// defined outside the loop (at most one), `k` a constant, through
/// additions and subtractions and exact conversions (see
/// [`super::ranges::affine`]; the hoisted check tests the magnitudes that
/// make the double additions exact).
fn affine_iv(g: &Graph, v: ValueId, body: &[bool]) -> Option<(ValueId, Option<ValueId>, i64)> {
    let (mut v, mut k) = affine(g, v, false);
    let mut inv = None;
    for _ in 0..4 {
        let d = g.inst(v);
        let (Op::CheckedInt32Arith(Arith::Add)
        | Op::Int32Arith(Arith::Add)
        | Op::Float64Arith(Arith::Add)) = d.op
        else {
            break;
        };
        let outside = |x: ValueId| !body[g.inst(x).block.index()];
        let (a, b) = (d.args[0], d.args[1]);
        let rest = match (inv, outside(a), outside(b)) {
            (None, true, false) => {
                inv = Some(a);
                b
            }
            (None, false, true) => {
                inv = Some(b);
                a
            }
            _ => break,
        };
        let (w, c) = affine(g, rest, false);
        v = w;
        k += c;
    }
    (k.abs() <= 1 << 20).then_some((v, inv, k))
}

/// Hoists the bounds checks of typed element accesses whose view comes
/// from outside their loop (see the module docs). Returns how many.
pub(crate) fn hoist_bounds(g: &mut Graph) -> usize {
    if g.loops.is_empty() {
        return 0;
    }
    let mut hoisted = 0;
    for (li, body) in loops_inner_first(g) {
        let order = g.rpo();
        let idom = idoms(g, &order);
        let preds = g.preds();
        let l = g.loops[li].clone();
        if idom[l.header.index()] != Some(l.pre) {
            continue;
        }
        let test = loop_test(g, &l, &body, &preds);
        let pre_args = g
            .block(l.pre)
            .term
            .edges()
            .into_iter()
            .find(|e| e.to == l.header)
            .map(|e| e.args.clone())
            .unwrap_or_default();
        // (access, check, operands, whether the addend is none: a zero).
        let mut todo: Vec<(ValueId, Op, Vec<ValueId>, bool)> = Vec::new();
        for (bi, b) in g.blocks.iter().enumerate() {
            let blk = BlockId(bi as u32);
            if !body[bi] || !dominates(&idom, l.pre, blk) {
                continue;
            }
            for &v in &b.insts {
                let d = g.inst(v);
                let (len, idx) = match d.op {
                    Op::TypedLoadAt { bounds: true, .. } | Op::TypedStoreAt { bounds: true } => {
                        (d.args[2], d.args[3])
                    }
                    Op::DenseLoadAt { bounds: true } | Op::DenseStoreAt { bounds: true } => {
                        (d.args[1], d.args[2])
                    }
                    _ => continue,
                };
                if body[g.inst(len).block.index()] || no_hoist(g, d.pc) {
                    continue;
                }
                // An index the loop does not change.
                if !body[g.inst(idx).block.index()] {
                    todo.push((v, Op::CheckBounds, vec![idx, len], false));
                    continue;
                }
                let Some(t) = &test else {
                    continue;
                };
                if !dominates(&idom, t.stay, blk) {
                    continue;
                }
                let Some((root, inv, k)) = affine_iv(g, idx, &body) else {
                    continue;
                };
                let hb = g.block(l.header);
                let Some(i) = hb.params.iter().position(|&p| p == root) else {
                    continue;
                };
                if !matches!(g.inst(root).rep, Rep::Int32 | Rep::Float64) {
                    continue;
                }
                let Some(step) = iv_step(g, &l, &body, &preds, i) else {
                    continue;
                };
                let Some(&q0) = pre_args.get(i) else {
                    continue;
                };
                let op = Op::CheckIvBounds {
                    cmp: t.cmp,
                    dec: t.dec,
                    step: step as i32,
                    k: k as i32,
                };
                todo.push((
                    v,
                    op,
                    vec![t.p0, t.bound, q0, len, inv.unwrap_or(q0)],
                    inv.is_none(),
                ));
            }
        }
        // A bound computed in the loop: computed again in the preheader.
        let mut copies = HashMap::new();
        for (v, op, mut args, zero) in todo {
            let pc = g.inst(v).pc;
            if matches!(op, Op::CheckIvBounds { .. }) {
                args[1] = materialize(g, &body, l.pre, l.pc, args[1], &mut copies);
            }
            if zero {
                args[4] = g.push(
                    l.pre,
                    Op::ConstInt32(0),
                    Vec::new(),
                    Rep::Int32,
                    Type::INT32,
                    None,
                    l.pc,
                );
            }
            let st = hoisted_state(g, &l, pc);
            g.push(l.pre, op, args, Rep::Tagged, Type::BOT, Some(st), l.pc);
            let d = &mut g.insts[v.index()];
            d.op = match d.op {
                Op::TypedLoadAt { int, .. } => Op::TypedLoadAt { int, bounds: false },
                Op::TypedStoreAt { .. } => Op::TypedStoreAt { bounds: false },
                Op::DenseLoadAt { .. } => Op::DenseLoadAt { bounds: false },
                Op::DenseStoreAt { .. } => Op::DenseStoreAt { bounds: false },
                o => o,
            };
            hoisted += 1;
        }
    }
    hoisted
}

/// The stage (e) passes on views and bounds (after the facts pass): views
/// hoisted and shared, ranges ([`super::ranges`]), bounds checks hoisted.
pub(crate) fn run(g: &mut Graph) -> (Stats, super::ranges::Stats) {
    let mut s = Stats {
        views_hoisted: hoist_views(g),
        ..Stats::default()
    };
    (s.dense_hoisted, s.lengths_hoisted, s.packed) = hoist_dense(g);
    s.views_shared = share_views(g);
    let r = super::ranges::run(g);
    s.checks_hoisted = hoist_bounds(g);
    #[cfg(test)]
    TOTALS.with(|t| {
        let mut v = t.get();
        v[0] += s.views_hoisted;
        v[1] += s.checks_hoisted;
        v[2] += r.overflow;
        v[3] += r.bounds;
        v[4] += s.dense_hoisted;
        v[5] += s.lengths_hoisted;
        v[6] += s.packed;
        t.set(v)
    });
    (s, r)
}

#[cfg(test)]
thread_local! {
    /// Views hoisted, checks hoisted, overflow checks and bounds checks
    /// removed, dense views, Array lengths and `CheckPacked`s hoisted by
    /// the compilations of this thread (tests compile synchronously when
    /// the opt threshold is even).
    static TOTALS: std::cell::Cell<[usize; 7]> = const { std::cell::Cell::new([0; 7]) };
}

/// [`TOTALS`] so far.
#[cfg(test)]
pub(crate) fn totals() -> [usize; 7] {
    TOTALS.with(std::cell::Cell::get)
}
