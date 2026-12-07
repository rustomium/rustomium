//! Range analysis, overflow-check removal and bounds-check elimination
//! (design-jsir.md §5.5, stage (e); §14.29).
//!
//! **Ranges.** Every `Int32` value gets an interval `[lo, hi]` (`i64`
//! bounds within the int32 range; a `>>>` result is its bits, read as a
//! signed int32). The analysis walks the dominator tree (children in
//! reverse post-order, so every forward predecessor of a join is done
//! before the join) with *refinements* scoped to the subtree they hold in:
//!
//! * a block whose only predecessor ends in a branch on `Int32Compare`
//!   (or a `Float64Compare` of int32s converted to doubles and integral
//!   constants, which are never NaN) gets the comparison's facts on its
//!   operands (the negated comparison on the else edge);
//! * after a typed element access whose index is checked, the index is
//!   in `[0, length - 1]`.
//!
//! A block parameter is the union of its arguments' ranges at the end of
//! each predecessor (with the edge's own refinement). Loop headers are
//! iterated: their parameters start empty and grow pass after pass; from
//! the third pass a bound that still grows goes to the int32 limit
//! (widening), and after [`MAX_PASSES`] every header parameter is the
//! full range. Only then is the graph changed (one more pass over the
//! final ranges), so every fact used is a fixpoint.
//!
//! **Overflow checks.** `CheckedInt32Arith` (`Add`, `Sub`, `Mul`) and
//! `CheckedInt32Step` whose result range fits in int32 (and, for `Mul`, no
//! operand range lets a zero meet a negative: no -0) become the wrapping
//! operations [`Op::Int32Arith`] / [`Op::Int32Step`]. A checked operation's
//! own result range is intersected with int32 (it deopts otherwise).
//!
//! **Bounds checks.** A [`Op::TypedLoadAt`] / [`Op::TypedStoreAt`] index is
//! written `root + k` ([`affine`]: int32 additions of constants, then
//! possibly a conversion to double, all exact). Its check is dropped when
//! `root`'s range keeps `root + k >= 0` and below the length's smallest
//! value, or when a dominating checked access of the same view length at
//! `root + k1` (`k1 >= k`) and one at `root + k0` (`k0 <= k`) passed (the
//! facts are SSA values: a length value is one view's, see
//! [`super::bounds`]).
//!
//! Symbolic facts from comparisons (§14.30): on the edges of a test
//! `x < y` (`<=`, `>`, `>=`, negated on the other edge) of int32s, `x`
//! written `root + k` gives the fact `root + k < y` used as above, so a
//! loop test `i < a.length` bounds `a[i]` when the access's length is the
//! hoisted `length` itself (a dense view with a `CheckPacked`).
//!
//! What is deliberately not done: ranges of doubles; a typed array's
//! `length` as a loop bound (it is a prototype getter, so `i < a.length`
//! is not the view's length value).

use std::collections::HashMap;

use super::super::graph::{Arith, BlockId, Cmp, Graph, Op, Term, ValueId};
use super::super::types::Rep;

type R = (i64, i64);

const MIN: i64 = i32::MIN as i64;
const MAX: i64 = i32::MAX as i64;
const FULL: R = (MIN, MAX);
/// Passes over the graph before every loop header parameter is taken as
/// the full range.
const MAX_PASSES: usize = 6;
/// Offsets [`affine`] follows.
const MAX_OFFSET: i64 = 1 << 20;

/// What the pass did.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Stats {
    pub(crate) overflow: usize,
    pub(crate) bounds: usize,
    pub(crate) passes: usize,
}

/// `v` as `root + k`: through additions and subtractions of constants and
/// conversions that are exact. With `exact`, only int32 operations (and a
/// final conversion of an int32 to a double), whose results are the
/// mathematical ones (a checked operation deopts otherwise, an unchecked
/// one was proved not to wrap); without, also double additions of
/// integral constants (exact for the magnitudes a later check accepts:
/// [`super::bounds`]'s hoisted checks test them).
pub(crate) fn affine(g: &Graph, mut v: ValueId, exact: bool) -> (ValueId, i64) {
    let mut k: i64 = 0;
    let konst = |v: ValueId| -> Option<i64> {
        match g.inst(v).op {
            Op::ConstInt32(c) => Some(i64::from(c)),
            Op::ConstFloat64(b) if !exact => {
                let f = f64::from_bits(b);
                (f.fract() == 0.0 && f.abs() <= MAX_OFFSET as f64).then_some(f as i64)
            }
            Op::Int32ToFloat64 if !exact => match g.inst(g.inst(v).args[0]).op {
                Op::ConstInt32(c) => Some(i64::from(c)),
                _ => None,
            },
            _ => None,
        }
    };
    for _ in 0..16 {
        let d = g.inst(v);
        let next = match d.op {
            Op::CheckedInt32Step(s) | Op::Int32Step(s) => Some((d.args[0], i64::from(s))),
            Op::CheckedInt32Arith(a) | Op::Int32Arith(a) => {
                match (a, konst(d.args[0]), konst(d.args[1])) {
                    (Arith::Add, _, Some(c)) => Some((d.args[0], c)),
                    (Arith::Add, Some(c), _) => Some((d.args[1], c)),
                    (Arith::Sub, _, Some(c)) => Some((d.args[0], -c)),
                    _ => None,
                }
            }
            Op::Float64Arith(a) if !exact => match (a, konst(d.args[0]), konst(d.args[1])) {
                (Arith::Add, _, Some(c)) => Some((d.args[0], c)),
                (Arith::Add, Some(c), _) => Some((d.args[1], c)),
                (Arith::Sub, _, Some(c)) => Some((d.args[0], -c)),
                _ => None,
            },
            // Exact conversions (a double that is not an int32 deopts).
            Op::Int32ToFloat64 => Some((d.args[0], 0)),
            Op::CheckedFloat64ToInt32 if !exact => Some((d.args[0], 0)),
            _ => None,
        };
        let Some((w, c)) = next else {
            break;
        };
        if exact && d.op == Op::Int32ToFloat64 && k != 0 {
            // Double additions above the conversion are not exact.
            break;
        }
        if (k + c).abs() > MAX_OFFSET {
            break;
        }
        k += c;
        v = w;
    }
    (v, k)
}

fn meet(a: R, b: R) -> Option<R> {
    let r = (a.0.max(b.0), a.1.min(b.1));
    (r.0 <= r.1).then_some(r)
}

fn join(a: Option<R>, b: Option<R>) -> Option<R> {
    match (a, b) {
        (None, x) | (x, None) => x,
        (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.max(b.1))),
    }
}

/// `r` if it is within int32, else the full range (a wrapping result).
fn wrap(r: R) -> R {
    if r.0 >= MIN && r.1 <= MAX { r } else { FULL }
}

/// `r` cut to int32 (a checked result: outside, the operation deopts).
fn clamp(r: R) -> Option<R> {
    meet(r, FULL)
}

fn negate(c: Cmp) -> Cmp {
    match c {
        Cmp::Lt => Cmp::Ge,
        Cmp::Le => Cmp::Gt,
        Cmp::Gt => Cmp::Le,
        Cmp::Ge => Cmp::Lt,
        Cmp::Eq => Cmp::Ne,
        Cmp::Ne => Cmp::Eq,
    }
}

fn swap(c: Cmp) -> Cmp {
    match c {
        Cmp::Lt => Cmp::Gt,
        Cmp::Le => Cmp::Ge,
        Cmp::Gt => Cmp::Lt,
        Cmp::Ge => Cmp::Le,
        x => x,
    }
}

/// The range of `x` given `x c y` with `y` in `yr`.
fn refine_by(c: Cmp, xr: R, yr: R) -> Option<R> {
    match c {
        Cmp::Lt => meet(xr, (MIN, yr.1 - 1)),
        Cmp::Le => meet(xr, (MIN, yr.1)),
        Cmp::Gt => meet(xr, (yr.0 + 1, MAX)),
        Cmp::Ge => meet(xr, (yr.0, MAX)),
        Cmp::Eq => meet(xr, yr),
        Cmp::Ne if yr.0 == yr.1 => {
            let mut r = xr;
            if r.0 == yr.0 {
                r.0 += 1;
            }
            if r.1 == yr.0 {
                r.1 -= 1;
            }
            (r.0 <= r.1).then_some(r)
        }
        Cmp::Ne => Some(xr),
    }
}

/// The dominator tree: each block's immediate dominator (`None`: an
/// entry or an unreachable block), by Cooper, Harvey and Kennedy's
/// iteration over the reverse post-order `order`.
pub(crate) fn idoms(g: &Graph, order: &[BlockId]) -> Vec<Option<BlockId>> {
    let n = g.blocks.len();
    // Rank 0 is a virtual root above every entry.
    let mut rank = vec![usize::MAX; n];
    for (i, b) in order.iter().enumerate() {
        rank[b.index()] = i + 1;
    }
    const ROOT: usize = usize::MAX;
    let mut idom: Vec<Option<usize>> = vec![None; n];
    for &(_, e) in &g.entries {
        idom[e.index()] = Some(ROOT);
    }
    let preds = g.preds();
    let rank_of = |b: usize| if b == ROOT { 0 } else { rank[b] };
    let mut changed = true;
    while changed {
        changed = false;
        for &b in order {
            let bi = b.index();
            if idom[bi] == Some(ROOT) && g.entries.iter().any(|&(_, e)| e == b) {
                continue;
            }
            let mut new: Option<usize> = None;
            for &(p, _) in &preds[bi] {
                let pi = p.index();
                if idom[pi].is_none() || rank[pi] == usize::MAX {
                    continue;
                }
                new = Some(match new {
                    None => pi,
                    Some(mut a) => {
                        let mut c = pi;
                        while a != c {
                            while rank_of(a) > rank_of(c) {
                                a = idom[a].expect("processed");
                            }
                            while rank_of(c) > rank_of(a) {
                                c = idom[c].expect("processed");
                            }
                        }
                        a
                    }
                });
            }
            if new.is_some() && idom[bi] != new {
                idom[bi] = new;
                changed = true;
            }
        }
    }
    idom.into_iter()
        .map(|d| d.filter(|&d| d != ROOT).map(|d| BlockId(d as u32)))
        .collect()
}

/// Whether `a` dominates `b` (walking `b`'s immediate dominators).
pub(crate) fn dominates(idom: &[Option<BlockId>], a: BlockId, mut b: BlockId) -> bool {
    loop {
        if a == b {
            return true;
        }
        match idom[b.index()] {
            Some(d) => b = d,
            None => return false,
        }
    }
}

/// A change the last pass makes.
enum Change {
    Overflow(ValueId),
    Bounds(ValueId),
}

struct Walk<'g> {
    g: &'g Graph,
    /// Ranges at definitions (`None`: not reached yet).
    rng: Vec<Option<R>>,
    /// Scoped refinements and their undo log.
    scoped: HashMap<ValueId, R>,
    undo: Vec<(ValueId, Option<R>)>,
    /// Scoped facts of passed accesses: (root, length) -> the largest
    /// offset proved below the length; root -> the smallest offset proved
    /// non-negative.
    ub: HashMap<(ValueId, ValueId), i64>,
    lb: HashMap<ValueId, i64>,
    ub_undo: Vec<((ValueId, ValueId), Option<i64>)>,
    lb_undo: Vec<(ValueId, Option<i64>)>,
    /// The ranges of each block's edge arguments at its end.
    out: Vec<Vec<Vec<Option<R>>>>,
    /// Widened loop header parameters: at least this range.
    floor: HashMap<ValueId, R>,
    changes: Vec<Change>,
}

impl Walk<'_> {
    fn at(&self, v: ValueId) -> Option<R> {
        if self.g.inst(v).rep != Rep::Int32 {
            return None;
        }
        let r = self.rng[v.index()]?;
        match self.scoped.get(&v) {
            Some(&s) => meet(r, s).or(Some(s)),
            None => Some(r),
        }
    }

    fn full(&self, v: ValueId) -> R {
        self.at(v).unwrap_or(FULL)
    }

    fn refine(&mut self, v: ValueId, r: R) {
        if self.g.inst(v).rep != Rep::Int32 {
            return;
        }
        let old = self.scoped.get(&v).copied();
        let cur = self.at(v).unwrap_or(FULL);
        if let Some(m) = meet(cur, r) {
            self.undo.push((v, old));
            self.scoped.insert(v, m);
        }
    }

    /// The refinements an edge of `p`'s terminator implies (`then`: the
    /// true edge).
    fn edge_facts(&self, p: BlockId, then: bool) -> Vec<(ValueId, R)> {
        let Term::Branch { cond, .. } = self.g.block(p).term else {
            return Vec::new();
        };
        let (mut c, mut sense) = (cond, then);
        while let Op::BoolNot = self.g.inst(c).op {
            c = self.g.inst(c).args[0];
            sense = !sense;
        }
        let d = self.g.inst(c);
        let (cmp, x, y) = match d.op {
            Op::Int32Compare(cmp) => (cmp, Some(d.args[0]), Some(d.args[1])),
            // Doubles that are never NaN: int32s converted, integral
            // constants (the negation then holds too).
            Op::Float64Compare(cmp) => {
                let int = |v: ValueId| match self.g.inst(v).op {
                    Op::Int32ToFloat64 => Some(self.g.inst(v).args[0]),
                    _ => None,
                };
                let konst = |v: ValueId| match self.g.inst(v).op {
                    Op::ConstFloat64(b) => {
                        let f = f64::from_bits(b);
                        (f.fract() == 0.0 && f >= MIN as f64 && f <= MAX as f64).then_some(f as i64)
                    }
                    _ => None,
                };
                let (a, b) = (d.args[0], d.args[1]);
                let ok = |v: ValueId| int(v).is_some() || konst(v).is_some();
                if !ok(a) || !ok(b) {
                    return Vec::new();
                }
                let mut out = Vec::new();
                let c = if sense { cmp } else { negate(cmp) };
                let ra = int(a).map(|v| self.full(v)).or(konst(a).map(|k| (k, k)));
                let rb = int(b).map(|v| self.full(v)).or(konst(b).map(|k| (k, k)));
                let (Some(ra), Some(rb)) = (ra, rb) else {
                    return Vec::new();
                };
                if let Some(x) = int(a)
                    && let Some(r) = refine_by(c, ra, rb)
                {
                    out.push((x, r));
                }
                if let Some(y) = int(b)
                    && let Some(r) = refine_by(swap(c), rb, ra)
                {
                    out.push((y, r));
                }
                return out;
            }
            _ => return Vec::new(),
        };
        let c = if sense { cmp } else { negate(cmp) };
        let (x, y) = (x.expect("set"), y.expect("set"));
        let (rx, ry) = (self.full(x), self.full(y));
        let mut out = Vec::new();
        if let Some(r) = refine_by(c, rx, ry) {
            out.push((x, r));
        }
        if let Some(r) = refine_by(swap(c), ry, rx) {
            out.push((y, r));
        }
        out
    }

    /// The range of `v`'s definition (an `Int32` value).
    fn def(&mut self, v: ValueId) -> Option<R> {
        let g = self.g;
        let d = g.inst(v);
        let arg = |w: &Self, i: usize| w.at(d.args[i]);
        Some(match d.op {
            Op::ConstInt32(c) => (i64::from(c), i64::from(c)),
            Op::CheckedInt32Arith(k) | Op::Int32Arith(k) => {
                let (x, y) = (arg(self, 0)?, arg(self, 1)?);
                let r = match k {
                    Arith::Add => (x.0 + y.0, x.1 + y.1),
                    Arith::Sub => (x.0 - y.1, x.1 - y.0),
                    _ => {
                        let p = [x.0 * y.0, x.0 * y.1, x.1 * y.0, x.1 * y.1];
                        (*p.iter().min().expect("4"), *p.iter().max().expect("4"))
                    }
                };
                if matches!(d.op, Op::CheckedInt32Arith(_)) {
                    clamp(r)?
                } else {
                    wrap(r)
                }
            }
            Op::CheckedInt32Step(s) => {
                let x = arg(self, 0)?;
                clamp((x.0 + i64::from(s), x.1 + i64::from(s)))?
            }
            Op::Int32Step(s) => {
                let x = arg(self, 0)?;
                wrap((x.0 + i64::from(s), x.1 + i64::from(s)))
            }
            Op::CheckedInt32Neg => {
                let x = arg(self, 0)?;
                clamp((-x.1, -x.0))?
            }
            Op::CheckedInt32Rem => {
                let (x, y) = (arg(self, 0)?, arg(self, 1)?);
                // The divisor is positive (else a deopt); |result| < divisor,
                // with the dividend's sign.
                let m = (y.1 - 1).max(0);
                meet((-m, m), (x.0.min(0), x.1.max(0)))?
            }
            Op::Int32Not => {
                let x = arg(self, 0)?;
                (-x.1 - 1, -x.0 - 1)
            }
            Op::Int32Bits(b) => {
                let (x, y) = (self.full(d.args[0]), self.full(d.args[1]));
                let shift = match g.inst(d.args[1]).op {
                    Op::ConstInt32(c) => Some(i64::from(c & 31)),
                    _ => None,
                };
                let pow = |h: i64| -> i64 { (h.max(0) as u64 + 1).next_power_of_two() as i64 - 1 };
                use super::super::graph::Bits as B;
                match (b, shift) {
                    (B::And, _) if x.0 >= 0 && y.0 >= 0 => (0, x.1.min(y.1)),
                    (B::And, _) if x.0 >= 0 => (0, x.1),
                    (B::And, _) if y.0 >= 0 => (0, y.1),
                    (B::Or | B::Xor, _) if x.0 >= 0 && y.0 >= 0 => (0, pow(x.1.max(y.1)).min(MAX)),
                    (B::Shl, Some(c)) => wrap((x.0 << c, x.1 << c)),
                    (B::Sar, Some(c)) => (x.0 >> c, x.1 >> c),
                    (B::Sar, None) if x.0 >= 0 => (0, x.1),
                    // `>>> 0` keeps the bits.
                    (B::Shr, Some(0)) => x,
                    (B::Shr, Some(c)) if x.0 >= 0 => (x.0 >> c, x.1 >> c),
                    (B::Shr, Some(c)) => (0, (u32::MAX >> c) as i64),
                    (B::Shr, None) if x.0 >= 0 => (0, x.1),
                    _ => FULL,
                }
            }
            Op::ArrayLength(_)
            | Op::StrLength(_)
            | Op::TypedLength
            | Op::DenseLength
            | Op::LoadArrayLength => (0, MAX),
            Op::CharCodeAt { .. } => (0, 0xFFFF),
            _ => FULL,
        })
    }

    /// Whether the checked access `v` (index `args[3]`, length
    /// `args[2]`) is proved in bounds; then (or after its check) records
    /// its facts.
    fn access(&mut self, v: ValueId, last: bool) {
        let d = self.g.inst(v);
        let (bounds, len, idx) = match d.op {
            Op::TypedLoadAt { bounds, .. } | Op::TypedStoreAt { bounds } => {
                (bounds, d.args[2], d.args[3])
            }
            Op::DenseLoadAt { bounds } | Op::DenseStoreAt { bounds } => {
                (bounds, d.args[1], d.args[2])
            }
            _ => return,
        };
        let (root, k) = affine(self.g, idx, true);
        if self.g.inst(root).rep != Rep::Int32 {
            return;
        }
        let rr = self.full(root);
        let lr = self.full(len);
        let lower = rr.0 + k >= 0 || self.lb.get(&root).is_some_and(|&m| m <= k);
        let upper = rr.1 + k < lr.0 || self.ub.get(&(root, len)).is_some_and(|&m| m >= k);
        if bounds && last && lower && upper {
            self.changes.push(Change::Bounds(v));
        }
        // After the access: `root + k` is in `[0, len)`.
        self.below(root, len, k);
        let old = self.lb.get(&root).copied();
        if old.is_none_or(|m| m > k) {
            self.lb_undo.push((root, old));
            self.lb.insert(root, k);
        }
        self.refine(root, (-k, lr.1 - 1 - k));
        if self.g.inst(idx).rep == Rep::Int32 {
            self.refine(idx, (0, lr.1 - 1));
        }
    }

    /// Records that `root + k < len` (scoped).
    fn below(&mut self, root: ValueId, len: ValueId, k: i64) {
        let old = self.ub.get(&(root, len)).copied();
        if old.is_none_or(|m| m < k) {
            self.ub_undo.push(((root, len), old));
            self.ub.insert((root, len), k);
        }
    }

    /// The symbolic facts an edge of `p`'s terminator implies (`then`: the
    /// true edge): `(root, len, k)` for `root + k < len`, from a comparison
    /// of int32s (or of int32s converted to doubles, never NaN, so the
    /// negation holds too). A loop test `i < a.length` thus bounds `a[i]`
    /// when the access's length is the same value (design-jsir.md §5.5:
    /// a hoisted `CheckPacked`, [`super::bounds::hoist_dense`]).
    fn edge_bounds(&self, p: BlockId, then: bool) -> Option<(ValueId, ValueId, i64)> {
        let Term::Branch { cond, .. } = self.g.block(p).term else {
            return None;
        };
        let (mut c, mut sense) = (cond, then);
        while let Op::BoolNot = self.g.inst(c).op {
            c = self.g.inst(c).args[0];
            sense = !sense;
        }
        let d = self.g.inst(c);
        let (cmp, x, y) = match d.op {
            Op::Int32Compare(cmp) => (cmp, d.args[0], d.args[1]),
            Op::Float64Compare(cmp) => {
                let int = |v: ValueId| match self.g.inst(v).op {
                    Op::Int32ToFloat64 => Some(self.g.inst(v).args[0]),
                    _ => None,
                };
                (cmp, int(d.args[0])?, int(d.args[1])?)
            }
            _ => return None,
        };
        let c = if sense { cmp } else { negate(cmp) };
        let (a, b, k) = match c {
            Cmp::Lt => (x, y, 0),
            Cmp::Le => (x, y, -1),
            Cmp::Gt => (y, x, 0),
            Cmp::Ge => (y, x, -1),
            _ => return None,
        };
        let (root, ka) = affine(self.g, a, true);
        (self.g.inst(root).rep == Rep::Int32).then_some((root, b, ka + k))
    }

    fn overflow(&mut self, v: ValueId) {
        let d = self.g.inst(v);
        let ok = match d.op {
            Op::CheckedInt32Arith(k) => {
                let (Some(x), Some(y)) = (self.at(d.args[0]), self.at(d.args[1])) else {
                    return;
                };
                let r = match k {
                    Arith::Add => (x.0 + y.0, x.1 + y.1),
                    Arith::Sub => (x.0 - y.1, x.1 - y.0),
                    Arith::Mul => {
                        let p = [x.0 * y.0, x.0 * y.1, x.1 * y.0, x.1 * y.1];
                        // -0: a zero times a negative.
                        let zx = x.0 <= 0 && x.1 >= 0;
                        let zy = y.0 <= 0 && y.1 >= 0;
                        if (zx && y.0 < 0) || (zy && x.0 < 0) {
                            return;
                        }
                        (*p.iter().min().expect("4"), *p.iter().max().expect("4"))
                    }
                    _ => return,
                };
                r.0 >= MIN && r.1 <= MAX
            }
            Op::CheckedInt32Step(s) => {
                let Some(x) = self.at(d.args[0]) else {
                    return;
                };
                x.0 + i64::from(s) >= MIN && x.1 + i64::from(s) <= MAX
            }
            _ => return,
        };
        if ok {
            self.changes.push(Change::Overflow(v));
        }
    }

    /// One pass over the dominator tree; `last`: record the changes.
    fn pass(
        &mut self,
        roots: &[BlockId],
        kids: &[Vec<BlockId>],
        preds: &[Vec<(BlockId, usize)>],
        entry: &[bool],
        last: bool,
    ) {
        let g = self.g;
        // (block, entering?)
        let mut stack: Vec<(BlockId, bool, usize, usize, usize)> =
            roots.iter().rev().map(|&b| (b, true, 0, 0, 0)).collect();
        while let Some((b, enter, m, mu, ml)) = stack.pop() {
            if !enter {
                // Leave: undo the block's refinements and facts.
                while self.undo.len() > m {
                    let (v, old) = self.undo.pop().expect("len");
                    match old {
                        Some(r) => self.scoped.insert(v, r),
                        None => self.scoped.remove(&v),
                    };
                }
                while self.ub_undo.len() > mu {
                    let (k, old) = self.ub_undo.pop().expect("len");
                    match old {
                        Some(r) => self.ub.insert(k, r),
                        None => self.ub.remove(&k),
                    };
                }
                while self.lb_undo.len() > ml {
                    let (k, old) = self.lb_undo.pop().expect("len");
                    match old {
                        Some(r) => self.lb.insert(k, r),
                        None => self.lb.remove(&k),
                    };
                }
                continue;
            }
            stack.push((
                b,
                false,
                self.undo.len(),
                self.ub_undo.len(),
                self.lb_undo.len(),
            ));
            let bi = b.index();
            // Parameters: the union of the arguments' ranges.
            let params = g.block(b).params.clone();
            for (i, &p) in params.iter().enumerate() {
                if g.inst(p).rep != Rep::Int32 {
                    continue;
                }
                let r = if entry[bi] || preds[bi].is_empty() {
                    Some(FULL)
                } else {
                    preds[bi]
                        .iter()
                        .map(|&(q, ei)| {
                            self.out[q.index()]
                                .get(ei)
                                .and_then(|a| a.get(i).copied().flatten())
                        })
                        .fold(None, join)
                };
                self.rng[p.index()] = join(r, self.floor.get(&p).copied());
            }
            // The edge into a block with one predecessor that branches.
            if let [(p, ei)] = preds[bi][..]
                && matches!(g.block(p).term, Term::Branch { .. })
            {
                for (v, r) in self.edge_facts(p, ei == 0) {
                    self.refine(v, r);
                }
                if let Some((root, len, k)) = self.edge_bounds(p, ei == 0) {
                    self.below(root, len, k);
                }
            }
            for &v in &g.block(b).insts {
                let d = g.inst(v);
                if last {
                    self.overflow(v);
                }
                if d.rep == Rep::Int32 && d.op.has_result() {
                    self.rng[v.index()] = self.def(v);
                }
                self.access(v, last);
            }
            // The edge arguments at the end of the block.
            let term = &g.block(b).term;
            let edges = term.edges();
            let mut outs = Vec::with_capacity(edges.len());
            for (ei, e) in edges.iter().enumerate() {
                let facts = if matches!(term, Term::Branch { .. }) {
                    self.edge_facts(b, ei == 0)
                } else {
                    Vec::new()
                };
                let a: Vec<Option<R>> = e
                    .args
                    .iter()
                    .map(|&x| {
                        let r = self.at(x)?;
                        Some(
                            facts
                                .iter()
                                .filter(|f| f.0 == x)
                                .fold(r, |r, f| meet(r, f.1).unwrap_or(r)),
                        )
                    })
                    .collect();
                outs.push(a);
            }
            self.out[bi] = outs;
            for &c in kids[bi].iter().rev() {
                stack.push((c, true, 0, 0, 0));
            }
        }
    }
}

/// Runs the pass on `g`.
pub(crate) fn run(g: &mut Graph) -> Stats {
    let mut stats = Stats::default();
    let order = g.rpo();
    let n = g.blocks.len();
    let idom = idoms(g, &order);
    let mut kids: Vec<Vec<BlockId>> = vec![Vec::new(); n];
    let mut roots = Vec::new();
    for &b in &order {
        match idom[b.index()] {
            Some(p) => kids[p.index()].push(b),
            None => roots.push(b),
        }
    }
    let preds = g.preds();
    let mut entry = vec![false; n];
    for &(_, b) in &g.entries {
        entry[b.index()] = true;
    }
    let headers: Vec<ValueId> = g
        .loops
        .iter()
        .flat_map(|l| g.block(l.header).params.iter().copied())
        .filter(|&p| g.inst(p).rep == Rep::Int32)
        .collect();
    let mut w = Walk {
        g,
        rng: vec![None; g.insts.len()],
        scoped: HashMap::new(),
        undo: Vec::new(),
        ub: HashMap::new(),
        lb: HashMap::new(),
        ub_undo: Vec::new(),
        lb_undo: Vec::new(),
        out: vec![Vec::new(); n],
        floor: HashMap::new(),
        changes: Vec::new(),
    };
    let mut prev: Vec<Option<R>> = Vec::new();
    let mut stable = false;
    for pass in 0..MAX_PASSES {
        stats.passes += 1;
        w.pass(&roots, &kids, &preds, &entry, false);
        let now: Vec<Option<R>> = headers.iter().map(|p| w.rng[p.index()]).collect();
        if pass > 0 && now == prev {
            stable = true;
            break;
        }
        if pass >= 2 {
            // Widening: a bound that still grows goes to the limit.
            for (i, &p) in headers.iter().enumerate() {
                if let (Some(o), Some(c)) = (prev[i], now[i])
                    && o != c
                {
                    let wd = (
                        if c.0 < o.0 { MIN } else { c.0 },
                        if c.1 > o.1 { MAX } else { c.1 },
                    );
                    let f = join(w.floor.get(&p).copied(), Some(wd)).expect("some");
                    w.floor.insert(p, f);
                }
            }
        }
        prev = now;
    }
    if !stable {
        // Not converged: every header parameter is anything (nothing can
        // grow any more, so the next pass is a fixpoint).
        for &p in &headers {
            w.floor.insert(p, FULL);
        }
    }
    // The last pass records the changes, over fixpoint ranges.
    stats.passes += 1;
    w.pass(&roots, &kids, &preds, &entry, true);
    for c in std::mem::take(&mut w.changes) {
        match c {
            Change::Overflow(v) => {
                let d = &mut g.insts[v.index()];
                d.op = match d.op {
                    Op::CheckedInt32Arith(k) => Op::Int32Arith(k),
                    Op::CheckedInt32Step(s) => Op::Int32Step(s),
                    o => o,
                };
                d.state = None;
                stats.overflow += 1;
            }
            Change::Bounds(v) => {
                let d = &mut g.insts[v.index()];
                d.op = match d.op {
                    Op::TypedLoadAt { int, .. } => Op::TypedLoadAt { int, bounds: false },
                    Op::TypedStoreAt { .. } => Op::TypedStoreAt { bounds: false },
                    Op::DenseLoadAt { .. } => Op::DenseLoadAt { bounds: false },
                    Op::DenseStoreAt { .. } => Op::DenseStoreAt { bounds: false },
                    o => o,
                };
                stats.bounds += 1;
            }
        }
    }
    stats
}
