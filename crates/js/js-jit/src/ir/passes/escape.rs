//! Escape analysis and scalar replacement of allocations (design-jsir.md
//! §5.4, §14.31), stage (d), first part: the receivers of `new`s run inline
//! ([`Op::NewThis`]).
//!
//! An allocation *escapes* when its object may be seen by anything but the
//! operations this pass understands: stored into a real object or the
//! frame where the VM reads it, passed to a call or a helper, returned,
//! held by a loop-carried value or a join of different objects, or seen by
//! a state the VM uses while compiled code goes on (a bridge's, a
//! safepoint's). An allocation that does not escape is replaced by its
//! fields:
//!
//! * the object's shape is known at every point (the empty shape with the
//!   constructor's prototype, then the `ADD` transitions of its stores), so
//!   its shape checks pass or fail statically (a failure: it escapes);
//! * stores (`StoreField`, `StoreFieldNum`, an `ADD` or own-data
//!   [`Op::NamedSetV`]) go into a per-object field map; loads are forwarded
//!   from it;
//! * identity is decided: the object is never equal to anything but itself
//!   (`===`; `==` only against itself, another object, `null` and
//!   `undefined`);
//! * frame states that only deopt refer to it by a placeholder
//!   ([`Op::Virtual`]) and list it as a [`SunkObj`] (its shape, its
//!   constructor and prototype, its fields), from which the exit builds it
//!   (`Vm::jit_materialize_receiver`).
//!
//! What stays is the prototype lookup ([`Op::CtorProto`]) and a check that
//! it is the prototype the snapshot saw ([`Op::CheckWord`]): the empty
//! shape implies it.
//!
//! Frame states: tagged registers of the compiled function live in their
//! frame slots. A slot that holds an object the pass removes is tracked
//! (the store to it is removed); a later load of it is the object; a state
//! that only deopts gets the register (if live there) as a value; a
//! bridge or safepoint that may read it makes the object escape.
//!
//! Slow paths: every inlined call has one (the call as a call when the
//! inlining guard fails, a store's miss), and it would see the object. The
//! builder records them ([`Graph::slow_arms`]); the pass replaces those
//! that would see a remaining object by a deopt that re-runs the
//! instruction (`REASON_SINK`: the next compilation keeps them).
//!
//! Cycles: a store that would make an object reachable from itself makes
//! it escape (cycles are not materialized). Phis of allocations: only a
//! join where every edge passes the same object (no loop-carried objects),
//! and objects whose fields differ between the edges of a join escape.
//!
//! `OXJS_IR_ESCAPE=0` turns the pass (and the builder's recording) off.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

use oxide_js_bytecode::code::BinOp;
use oxide_js_vm::value::{RawValue, raw_layout as L};

use super::super::graph::{BlockId, Graph, KINDS_ANY, Op, Slot, StateId, StoreSite, Term, ValueId};
use super::super::state::{FrameState, Mode, SunkObj};
use super::super::types::{Rep, Type};

/// Whether escape analysis runs (`OXJS_IR_ESCAPE=1`). Off by default until
/// it pays on real code (design-jsir.md §14.31); on in this crate's tests.
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        super::super::env_flag("OXJS_IR_ESCAPE").unwrap_or(cfg!(test))
            && super::enabled("escape")
            && !super::super::mid_profile()
    })
}

/// `OXJS_IR_ESCAPE_DEBUG`: why candidates escape, on stderr.
fn debug() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_IR_ESCAPE_DEBUG").is_some())
}

/// Allocations removed, process-wide (`OXJS_JIT_STATS`, tests).
pub(crate) static SUNK: AtomicU64 = AtomicU64::new(0);
/// Slow paths replaced by deopts, process-wide.
pub(crate) static ARMS: AtomicU64 = AtomicU64::new(0);
/// Candidates that escaped, process-wide.
pub(crate) static ESCAPED: AtomicU64 = AtomicU64::new(0);

/// What one run did.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Stats {
    pub(crate) candidates: usize,
    pub(crate) sunk: usize,
    pub(crate) arms: usize,
}

/// A candidate allocation.
#[derive(Debug, Clone)]
struct Cand {
    /// The `NewThis`.
    t: ValueId,
    ctor: ValueId,
    proto: u64,
    shape: u32,
    /// The `new`'s deopt state.
    state: StateId,
    block: BlockId,
}

/// An object's contents at a point.
#[derive(Debug, Clone, PartialEq)]
struct ObjSt {
    shape: u32,
    /// By slot word.
    fields: Vec<(u32, ValueId)>,
}

impl ObjSt {
    fn field(&self, slot: u32) -> Option<ValueId> {
        self.fields.iter().find(|f| f.0 == slot).map(|f| f.1)
    }
}

/// What a frame slot holds, if a candidate.
#[derive(Debug, Clone, PartialEq)]
enum Held {
    Obj(usize),
    /// One of these on some path (a load of it is ambiguous).
    Maybe(Vec<usize>),
}

impl Held {
    fn objs(&self) -> Vec<usize> {
        match self {
            Held::Obj(o) => vec![*o],
            Held::Maybe(v) => v.clone(),
        }
    }
}

/// The abstract state at a point.
#[derive(Debug, Clone, PartialEq)]
struct Ab {
    objs: Vec<Option<ObjSt>>,
    slots: HashMap<Slot, Held>,
}

/// Where a state is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Use {
    Inst(ValueId),
    /// A block's terminator, or a replaced slow path (the block).
    Term(BlockId),
    /// The `CheckWord` of candidate `.0`.
    New(usize),
}

/// A state use that refers to removed objects.
#[derive(Debug, Clone)]
struct StateUse {
    state: StateId,
    /// Registers (and the accumulator) whose slots hold an object.
    fixups: Vec<(Slot, usize)>,
    /// The objects the state needs, contents before containers.
    objs: Vec<(usize, ObjSt)>,
}

/// An instruction's replacement.
#[derive(Debug, Clone, Copy)]
enum Fold {
    Bool(bool),
    Word(u64),
}

/// The result of one round of the analysis.
#[derive(Default)]
struct Round {
    /// Candidates found to escape in this round.
    escaped: Vec<bool>,
    /// (container, content) of stores of one object into another.
    contains: Vec<(usize, usize)>,
    alias: HashMap<ValueId, usize>,
    folds: HashMap<ValueId, Fold>,
    removes: HashSet<ValueId>,
    loads: HashMap<ValueId, ValueId>,
    /// `NamedSetV`s that store into an object: (object, site, the miss's
    /// deopt state).
    setv: HashMap<ValueId, (usize, StoreSite, StateId)>,
    /// `InlineGuard` / `InlineGuardV` whose `this` is an object.
    guards: Vec<ValueId>,
    uses: HashMap<Use, StateUse>,
    /// Blocks where each candidate is referenced.
    use_blocks: Vec<HashSet<BlockId>>,
}

struct Ctx<'a> {
    g: &'a Graph,
    cands: Vec<Cand>,
    by_t: HashMap<ValueId, usize>,
    rpo: Vec<BlockId>,
    index: Vec<usize>,
    /// Loop headers and their bodies.
    bodies: HashMap<BlockId, HashSet<BlockId>>,
    /// The deopt state of each `NamedSetV` miss arm, by the `NamedSetV`.
    miss_state: HashMap<ValueId, StateId>,
}

/// Runs the pass on `g`.
pub(crate) fn run(g: &mut Graph) -> Stats {
    let mut stats = Stats::default();
    if !enabled() || g.receivers.is_empty() {
        return stats;
    }
    let rpo = g.rpo();
    let mut index = vec![usize::MAX; g.blocks.len()];
    for (i, &b) in rpo.iter().enumerate() {
        index[b.index()] = i;
    }
    let mut cands: Vec<Cand> = g
        .receivers
        .iter()
        .filter(|(t, _)| index[g.inst(**t).block.index()] != usize::MAX)
        .filter(|(t, _)| g.block(g.inst(**t).block).insts.contains(t))
        .map(|(&t, &(proto, shape, state))| Cand {
            t,
            ctor: g.inst(t).args[0],
            proto,
            shape,
            state,
            block: g.inst(t).block,
        })
        .collect();
    cands.sort_by_key(|c| c.t);
    if cands.is_empty() {
        return stats;
    }
    stats.candidates = cands.len();
    let by_t = cands.iter().enumerate().map(|(i, c)| (c.t, i)).collect();
    let bodies = loop_bodies(g, &rpo, &index);
    // The miss arm of each `NamedSetV` (the `else` of the branch on it).
    let arm_state: HashMap<BlockId, StateId> =
        g.slow_arms.iter().map(|a| (a.arm, a.state)).collect();
    let mut miss_state = HashMap::new();
    for bd in &g.blocks {
        if let Term::Branch { cond, else_, .. } = &bd.term
            && matches!(g.inst(*cond).op, Op::NamedSetV { .. })
            && let Some(&s) = arm_state.get(&else_.to)
        {
            miss_state.insert(*cond, s);
        }
    }
    let cx = Ctx {
        g,
        cands,
        by_t,
        rpo,
        index,
        bodies,
        miss_state,
    };
    // Optimistic: every slow path replaced; then only those that would
    // see a remaining object. Any set is sound with its own analysis (a
    // slow path kept is analysed like any code); the sets only trade
    // survivors against deopts.
    let all: HashMap<BlockId, StateId> = arm_state;
    let (esc1, r1) = analyze(&cx, &all);
    let none = |e: &[bool]| e.iter().all(|&x| x);
    if none(&esc1) {
        ESCAPED.fetch_add(cx.cands.len() as u64, Ordering::Relaxed);
        return stats;
    }
    let mut cut = needed_arms(&cx, &all, &esc1, &r1);
    let (mut esc, mut r) = analyze(&cx, &cut);
    let count = |e: &[bool]| e.iter().filter(|&&x| !x).count();
    if count(&esc) < count(&esc1) {
        // Slow paths kept made objects escape: replace them all.
        cut = all;
        esc = esc1;
        r = r1;
    } else {
        let next = needed_arms(&cx, &cut, &esc, &r);
        if next.len() < cut.len() {
            let (e3, r3) = analyze(&cx, &next);
            if count(&e3) >= count(&esc) {
                cut = next;
                esc = e3;
                r = r3;
            }
        }
    }
    let cands = cx.cands.clone();
    drop(cx);
    stats.sunk = count(&esc);
    if stats.sunk == 0 {
        ESCAPED.fetch_add(cands.len() as u64, Ordering::Relaxed);
        return stats;
    }
    stats.arms = rewrite(g, &cands, &esc, &r, &cut);
    #[cfg(test)]
    TOTALS.with(|t| {
        let mut v = t.get();
        v[0] += stats.sunk;
        v[1] += stats.arms;
        t.set(v);
    });
    SUNK.fetch_add(stats.sunk as u64, Ordering::Relaxed);
    ARMS.fetch_add(stats.arms as u64, Ordering::Relaxed);
    ESCAPED.fetch_add((cands.len() - stats.sunk) as u64, Ordering::Relaxed);
    stats
}

/// The natural loops of `g`: header -> body (the header included).
fn loop_bodies(g: &Graph, rpo: &[BlockId], index: &[usize]) -> HashMap<BlockId, HashSet<BlockId>> {
    let preds = g.preds();
    let mut out: HashMap<BlockId, HashSet<BlockId>> = HashMap::new();
    for &b in rpo {
        for s in g.succs(b) {
            if index[s.index()] <= index[b.index()] {
                let body = out.entry(s).or_insert_with(|| {
                    let mut h = HashSet::new();
                    h.insert(s);
                    h
                });
                let mut work = vec![b];
                while let Some(x) = work.pop() {
                    if body.insert(x) {
                        for &(p, _) in &preds[x.index()] {
                            if index[p.index()] != usize::MAX {
                                work.push(p);
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

/// The slow paths of `all` that would see a remaining object: one where
/// the object is referenced is reachable from it without passing the
/// object's allocation again.
fn needed_arms(
    cx: &Ctx<'_>,
    all: &HashMap<BlockId, StateId>,
    esc: &[bool],
    r: &Round,
) -> HashMap<BlockId, StateId> {
    let g = cx.g;
    let mut out = HashMap::new();
    for (&arm, &st) in all {
        let need = cx.cands.iter().enumerate().any(|(o, c)| {
            if esc[o] || r.use_blocks[o].is_empty() {
                return false;
            }
            let mut seen = HashSet::new();
            let mut work = vec![arm];
            while let Some(b) = work.pop() {
                if b == c.block || !seen.insert(b) {
                    continue;
                }
                if r.use_blocks[o].contains(&b) {
                    return true;
                }
                work.extend(g.succs(b));
            }
            false
        });
        if need {
            out.insert(arm, st);
        }
    }
    out
}

/// Whether register `r` of the compiled function may be read from `pc` on
/// (`after`: or from `pc + 1` on).
fn live_reg(g: &Graph, pc: u32, r: u32, after: bool) -> bool {
    let at = |p: u32| g.live.get(p as usize).is_none_or(|l| l.has(r));
    at(pc) || (after && at(pc + 1))
}

fn live_acc(g: &Graph, pc: u32, after: bool) -> bool {
    let at = |p: u32| g.acc_live.get(p as usize).copied().unwrap_or(true);
    at(pc) || (after && at(pc + 1))
}

fn live_slot(g: &Graph, pc: u32, s: Slot, after: bool) -> bool {
    match s {
        Slot::Reg(r) => live_reg(g, pc, r, after),
        Slot::Acc => live_acc(g, pc, after),
    }
}

/// The registers of the compiled function's frame an operation reads
/// directly (opt1-style operations naming registers), and whether it reads
/// the accumulator.
fn frame_regs(op: Op) -> (Vec<u32>, bool) {
    match op {
        Op::MathCall { callee, .. } | Op::FromCharCode { callee, .. } => (vec![callee], false),
        Op::CharCodeAt { callee, this, .. } => (vec![callee, this], false),
        Op::ArrayPush {
            callee, this, arg, ..
        } => (vec![callee, this, arg], false),
        Op::ArrayLength(r) | Op::StrLength(r) => (vec![r], false),
        Op::TypedLoad { reg, .. }
        | Op::TypedStore { reg, .. }
        | Op::StoreNamedOwnNum { reg, .. }
        | Op::LoadDenseElement { reg } => (vec![reg], false),
        Op::StoreDenseElement { reg } => (vec![reg], true),
        _ => (Vec::new(), false),
    }
}

/// Runs rounds until no candidate newly escapes. Returns which escaped and
/// the last round.
fn analyze(cx: &Ctx<'_>, cut: &HashMap<BlockId, StateId>) -> (Vec<bool>, Round) {
    let n = cx.cands.len();
    let mut esc = vec![false; n];
    loop {
        let r = round(cx, cut, &esc);
        let mut new = r.escaped.clone();
        // An object stored into one that escapes escapes too.
        loop {
            let mut ch = false;
            for &(a, b) in &r.contains {
                if (esc[a] || new[a]) && !esc[b] && !new[b] {
                    new[b] = true;
                    ch = true;
                }
            }
            if !ch {
                break;
            }
        }
        if !new.iter().any(|&x| x) {
            return (esc, r);
        }
        for (e, x) in esc.iter_mut().zip(new) {
            *e |= x;
        }
        if esc.iter().all(|&e| e) {
            return (esc, r);
        }
    }
}

struct Walk<'a, 'b> {
    cx: &'a Ctx<'b>,
    esc: &'a [bool],
    r: Round,
}

impl Walk<'_, '_> {
    /// The candidate value `x` is, if it does not escape.
    fn al(&self, x: ValueId) -> Option<usize> {
        self.r
            .alias
            .get(&x)
            .copied()
            .filter(|&o| !self.esc[o] && !self.r.escaped[o])
    }

    /// The constant word `x` is (a `ConstWord`, or a word this round
    /// folded, such as a decided equality).
    fn const_word(&self, x: ValueId) -> Option<u64> {
        match (self.cx.g.inst(x).op, self.r.folds.get(&x)) {
            (_, Some(Fold::Word(w))) => Some(*w),
            (Op::ConstWord(w), _) => Some(w),
            _ => None,
        }
    }

    #[track_caller]
    fn escape(&mut self, o: usize) {
        if !self.r.escaped[o] && debug() {
            eprintln!(
                "; escape: {:?} escapes ({})",
                self.cx.cands[o].t,
                std::panic::Location::caller()
            );
        }
        self.r.escaped[o] = true;
    }

    fn touch(&mut self, o: usize, b: BlockId) {
        self.r.use_blocks[o].insert(b);
    }

    /// A state the VM uses while compiled code goes on (a bridge's, a
    /// safepoint's, an instruction run by the VM): its objects escape.
    fn escape_values(&mut self, vals: impl IntoIterator<Item = ValueId>) {
        for v in vals {
            if let Some(o) = self.al(v) {
                self.escape(o);
            }
        }
    }

    /// The frame may be read at `pc` (`after`: or after it): objects in
    /// live slots escape.
    fn escape_live_slots(&mut self, ab: &Ab, pc: u32, after: bool) {
        let g = self.cx.g;
        let hit: Vec<usize> = ab
            .slots
            .iter()
            .filter(|(s, _)| live_slot(g, pc, **s, after))
            .flat_map(|(_, h)| h.objs())
            .collect();
        for o in hit {
            self.escape(o);
        }
    }

    /// A state that only deopts, used at `u` in block `b`: records the
    /// objects it needs.
    fn deopt_use(&mut self, u: Use, s: StateId, ab: &Ab, b: BlockId) {
        let g = self.cx.g;
        let st = g.state(s);
        let mut refs: Vec<usize> = st.values().filter_map(|v| self.al(v)).collect();
        let mut fixups = Vec::new();
        if !ab.slots.is_empty() {
            let after = st.mode == Mode::After || !st.inlined.is_empty();
            let mut esc = Vec::new();
            for (slot, h) in &ab.slots {
                let (listed, live) = match *slot {
                    Slot::Reg(r) => (
                        st.regs.iter().any(|x| x.0 == r),
                        live_reg(g, st.pc, r, after),
                    ),
                    // The outermost frame's accumulator matters for a
                    // `Before` state of the compiled function only.
                    Slot::Acc => (
                        st.acc.is_some(),
                        st.inlined.is_empty()
                            && st.mode == Mode::Before
                            && live_acc(g, st.pc, false),
                    ),
                };
                if listed || !live {
                    continue;
                }
                match h {
                    Held::Obj(o) if !self.esc[*o] && !self.r.escaped[*o] => {
                        fixups.push((*slot, *o));
                        refs.push(*o);
                    }
                    Held::Obj(_) => {}
                    Held::Maybe(v) => esc.extend(v.iter().copied()),
                }
            }
            for o in esc {
                self.escape(o);
            }
        }
        if refs.is_empty() {
            return;
        }
        // The objects reachable through fields, contents first.
        let mut order: Vec<usize> = Vec::new();
        let mut on: HashSet<usize> = HashSet::new();
        let mut bad = Vec::new();
        fn visit(
            w: &Walk<'_, '_>,
            ab: &Ab,
            o: usize,
            order: &mut Vec<usize>,
            on: &mut HashSet<usize>,
            bad: &mut Vec<usize>,
        ) {
            if !on.insert(o) {
                return;
            }
            match &ab.objs[o] {
                Some(os) => {
                    for &(_, x) in &os.fields {
                        if let Some(o2) = w.al(x) {
                            visit(w, ab, o2, order, on, bad);
                        }
                    }
                }
                None => bad.push(o),
            }
            order.push(o);
        }
        for &o in &refs {
            visit(self, ab, o, &mut order, &mut on, &mut bad);
        }
        for o in bad {
            self.escape(o);
        }
        for &o in &order {
            self.touch(o, b);
        }
        let objs = order
            .iter()
            .filter_map(|&o| ab.objs[o].clone().map(|os| (o, os)))
            .collect();
        fixups.sort_by_key(|f| match f.0 {
            Slot::Reg(r) => r as i64,
            Slot::Acc => -1,
        });
        self.r.uses.insert(
            u,
            StateUse {
                state: s,
                fixups,
                objs,
            },
        );
    }

    /// Whether `o2` reaches `o` through fields (or is it).
    fn reaches(&self, ab: &Ab, from: usize, to: usize) -> bool {
        let mut seen = HashSet::new();
        let mut work = vec![from];
        while let Some(x) = work.pop() {
            if x == to {
                return true;
            }
            if !seen.insert(x) {
                continue;
            }
            if let Some(os) = &ab.objs[x] {
                for &(_, f) in &os.fields {
                    if let Some(y) = self.al(f) {
                        work.push(y);
                    }
                }
            }
        }
        false
    }

    /// A store of `x` into slot `slot` of object `o` (`add`: a new
    /// property, the shape after it).
    fn store(
        &mut self,
        ab: &mut Ab,
        o: usize,
        slot: u32,
        x: ValueId,
        add: Option<u32>,
        b: BlockId,
    ) -> bool {
        if let Some(o2) = self.al(x) {
            if self.reaches(ab, o2, o) {
                // A cycle: not materialized.
                self.escape(o);
                self.escape(o2);
                return false;
            }
            self.r.contains.push((o, o2));
            self.touch(o2, b);
        }
        let Some(os) = ab.objs[o].as_mut() else {
            self.escape(o);
            return false;
        };
        match add {
            Some(to) => {
                if os.field(slot).is_some() {
                    self.escape(o);
                    return false;
                }
                os.fields.push((slot, x));
                os.shape = to;
            }
            None => match os.fields.iter_mut().find(|f| f.0 == slot) {
                Some(f) => f.1 = x,
                None => {
                    self.escape(o);
                    return false;
                }
            },
        }
        true
    }

    /// Processes instruction `v` of block `b`.
    fn inst(&mut self, v: ValueId, ab: &mut Ab, b: BlockId) {
        let g = self.cx.g;
        let d = g.inst(v);
        let args = d.args.clone();
        let a0 = args.first().and_then(|&a| self.al(a));
        let mut handled = false;
        match d.op {
            Op::NewThis => {
                if let Some(&o) = self.cx.by_t.get(&v)
                    && !self.esc[o]
                    && !self.r.escaped[o]
                {
                    let c = &self.cx.cands[o];
                    self.deopt_use(Use::New(o), c.state, ab, b);
                    ab.objs[o] = Some(ObjSt {
                        shape: c.shape,
                        fields: Vec::new(),
                    });
                    self.r.alias.insert(v, o);
                    self.touch(o, b);
                    return;
                }
            }
            Op::FrameStore(slot) => {
                match args.first().and_then(|&a| self.al(a)) {
                    Some(o) => {
                        ab.slots.insert(slot, Held::Obj(o));
                        self.r.removes.insert(v);
                        self.touch(o, b);
                    }
                    None => {
                        ab.slots.remove(&slot);
                    }
                }
                return;
            }
            Op::FrameLoad(slot) => {
                match ab.slots.get(&slot).cloned() {
                    Some(Held::Obj(o)) if !self.esc[o] && !self.r.escaped[o] => {
                        self.r.alias.insert(v, o);
                        self.r.removes.insert(v);
                        self.touch(o, b);
                    }
                    Some(h) => {
                        for o in h.objs() {
                            self.escape(o);
                        }
                    }
                    None => {}
                }
                return;
            }
            Op::TruthyAcc => {
                match ab.slots.get(&Slot::Acc).cloned() {
                    Some(Held::Obj(o)) if !self.esc[o] && !self.r.escaped[o] => {
                        self.r.folds.insert(v, Fold::Bool(true));
                        self.touch(o, b);
                    }
                    Some(h) => {
                        for o in h.objs() {
                            self.escape(o);
                        }
                    }
                    None => {}
                }
                return;
            }
            Op::InlineGuard { callee, this, .. } => {
                if let Some(h) = ab.slots.get(&Slot::Reg(callee)).cloned() {
                    for o in h.objs() {
                        self.escape(o);
                    }
                }
                if this != callee {
                    match ab.slots.get(&Slot::Reg(this)).cloned() {
                        Some(Held::Obj(o)) if !self.esc[o] && !self.r.escaped[o] => {
                            self.r.guards.push(v);
                            self.touch(o, b);
                        }
                        Some(h) => {
                            for o in h.objs() {
                                self.escape(o);
                            }
                        }
                        None => {}
                    }
                }
                return;
            }
            Op::CheckShape { set, kinds, .. } if a0.is_some() => {
                let o = a0.unwrap_or_default();
                let ordinary = 1u32 << oxide_js_vm::object::kind_tags::ORDINARY;
                let ok = ab.objs[o].as_ref().is_some_and(|os| {
                    g.shape_sets[set as usize].iter().any(|c| c.0 == os.shape)
                        && (kinds == KINDS_ANY || kinds & ordinary != 0)
                });
                if ok {
                    self.r.removes.insert(v);
                    self.touch(o, b);
                } else {
                    self.escape(o);
                }
                handled = true;
            }
            Op::LoadField { .. } | Op::LoadFieldPoly { .. } if a0.is_some() => {
                let o = a0.unwrap_or_default();
                let slot = match (d.op, ab.objs[o].as_ref()) {
                    (Op::LoadField { slot }, _) => Some(slot),
                    (Op::LoadFieldPoly { set }, Some(os)) => g.shape_sets[set as usize]
                        .iter()
                        .find(|c| c.0 == os.shape)
                        .map(|c| c.1 as u32),
                    _ => None,
                };
                match slot.and_then(|s| ab.objs[o].as_ref().and_then(|os| os.field(s))) {
                    Some(x) => {
                        self.r.loads.insert(v, x);
                        if let Some(o2) = self.al(x) {
                            self.r.alias.insert(v, o2);
                            self.touch(o2, b);
                        }
                        self.touch(o, b);
                    }
                    None => self.escape(o),
                }
                handled = true;
            }
            Op::StoreField { slot } | Op::StoreFieldNum { slot } if a0.is_some() => {
                let o = a0.unwrap_or_default();
                if self.store(ab, o, slot, args[1], None, b) {
                    self.r.removes.insert(v);
                    self.touch(o, b);
                }
                return;
            }
            Op::NamedSetV { .. } if a0.is_some() => {
                let o = a0.unwrap_or_default();
                let site = g.store_sites.get(&v).cloned();
                let st = self.cx.miss_state.get(&v).copied();
                let shape = ab.objs[o].as_ref().map(|os| os.shape);
                match (site, st) {
                    (Some(ss), Some(st)) if Some(ss.shape) == shape => {
                        // The chain checks deopt with the miss's state,
                        // before the store.
                        self.deopt_use(Use::Inst(v), st, ab, b);
                        if self.store(ab, o, ss.slot, args[1], ss.to, b) {
                            self.r.setv.insert(v, (o, ss, st));
                            self.r.folds.insert(v, Fold::Bool(true));
                            self.touch(o, b);
                        }
                    }
                    _ => {
                        self.escape(o);
                        if let Some(o2) = self.al(args[1]) {
                            self.escape(o2);
                        }
                    }
                }
                return;
            }
            Op::IsNotHole | Op::IsObject | Op::IsNullish | Op::IsUndefined
                if let Some(c) = self.const_word(args[0])
                    && let Some(r) = const_test(d.op, c) =>
            {
                // On a constant (an inlined constructor's `return`): the
                // branch is decided, so the edge it does not take passes
                // no other value to a join.
                self.r.folds.insert(v, Fold::Bool(r));
                return;
            }
            Op::IsNotHole | Op::IsObject | Op::IsNullish | Op::IsUndefined if a0.is_some() => {
                let o = a0.unwrap_or_default();
                let r = matches!(d.op, Op::IsNotHole | Op::IsObject);
                self.r.folds.insert(v, Fold::Bool(r));
                self.touch(o, b);
                return;
            }
            Op::EqWords { op } => {
                let (x, y) = (self.al(args[0]), self.al(args[1]));
                if x.is_some() || y.is_some() {
                    let strict = matches!(op, BinOp::StrictEq | BinOp::StrictNotEq);
                    let neg = matches!(op, BinOp::NotEq | BinOp::StrictNotEq);
                    let other = if x.is_some() { args[1] } else { args[0] };
                    let decided = match (x, y) {
                        (Some(a), Some(c)) => Some(a == c),
                        _ if strict => Some(false),
                        _ => match g.inst(other).op {
                            Op::ConstWord(w) if w == L::NULL || w == L::UNDEFINED => Some(false),
                            _ => None,
                        },
                    };
                    match decided {
                        Some(eq) => {
                            self.r
                                .folds
                                .insert(v, Fold::Word(RawValue::Bool(eq != neg).bits()));
                            for o in x.into_iter().chain(y) {
                                self.touch(o, b);
                            }
                        }
                        None => {
                            for o in x.into_iter().chain(y) {
                                self.escape(o);
                            }
                        }
                    }
                    return;
                }
            }
            Op::InlineGuardV { .. } => {
                if let Some(o) = self.al(args[0]) {
                    self.escape(o);
                }
                if let Some(o) = self.al(args[1]) {
                    self.r.guards.push(v);
                    self.touch(o, b);
                }
                return;
            }
            Op::Insn(pc) => {
                self.escape_live_slots(ab, pc, true);
                if let Some(s) = d.state {
                    self.escape_values(g.state(s).values().collect::<Vec<_>>());
                }
                forget(ab);
                return;
            }
            Op::Safepoint(_)
            | Op::ExecInlined { .. }
            | Op::CallLazy { .. }
            | Op::CallWasm { .. } => {
                for &a in &args {
                    if let Some(o) = self.al(a) {
                        self.escape(o);
                    }
                }
                self.escape_live_slots(ab, d.pc, true);
                let vals = g.state_values_after(v);
                self.escape_values(vals);
                if let Some(s) = d.state {
                    let st = g.state(s);
                    for &(r, _) in &st.regs {
                        ab.slots.remove(&Slot::Reg(r));
                    }
                }
                forget(ab);
                return;
            }
            _ => {}
        }
        if !handled {
            for &a in &args {
                if let Some(o) = self.al(a) {
                    if debug() && !self.r.escaped[o] {
                        eprintln!("; escape: operand of {:?}", g.inst(v).op);
                    }
                    self.escape(o);
                }
            }
            let (regs, acc) = frame_regs(d.op);
            for r in regs {
                if let Some(h) = ab.slots.get(&Slot::Reg(r)).cloned() {
                    for o in h.objs() {
                        self.escape(o);
                    }
                }
            }
            if acc && let Some(h) = ab.slots.get(&Slot::Acc).cloned() {
                for o in h.objs() {
                    self.escape(o);
                }
            }
            if matches!(d.op, Op::FromCharCode { .. }) {
                ab.slots.remove(&Slot::Acc);
            }
        }
        if let Some(s) = d.state
            && !self.r.removes.contains(&v)
            && !self.r.folds.contains_key(&v)
        {
            self.deopt_use(Use::Inst(v), s, ab, b);
        }
    }
}

/// After the VM ran code that may write the frame: a slot that held an
/// object (dead there, or the object escaped) may hold anything now, so a
/// later load of it makes the object escape.
fn forget(ab: &mut Ab) {
    for h in ab.slots.values_mut() {
        *h = Held::Maybe(h.objs());
    }
}

/// Test `op` of constant word `c`, if known.
fn const_test(op: Op, c: u64) -> Option<bool> {
    let special = matches!(c, L::UNDEFINED | L::NULL | L::TRUE | L::FALSE | L::EMPTY);
    match op {
        Op::IsNotHole if special => Some(c != L::EMPTY),
        Op::IsObject if special => Some(false),
        Op::IsObject if c >> L::TAG_SHIFT == L::TAG_OBJECT => Some(true),
        Op::IsNullish if special => Some(c == L::UNDEFINED || c == L::NULL),
        Op::IsUndefined if special => Some(c == L::UNDEFINED),
        _ => None,
    }
}

/// Merges `abs` (the states at the ends of a join's processed incoming
/// edges).
fn merge(w: &mut Walk<'_, '_>, abs: &[&Ab]) -> Ab {
    let n = w.cx.cands.len();
    let mut out = Ab {
        objs: vec![None; n],
        slots: HashMap::new(),
    };
    for o in 0..n {
        let first = abs[0].objs[o].clone();
        let all_some = abs.iter().all(|a| a.objs[o].is_some());
        if !all_some {
            continue;
        }
        if abs.iter().all(|a| a.objs[o] == first) {
            out.objs[o] = first;
        } else {
            // Different shapes or fields on different edges.
            w.escape(o);
        }
    }
    let keys: HashSet<Slot> = abs.iter().flat_map(|a| a.slots.keys().copied()).collect();
    for k in keys {
        let hs: Vec<Option<&Held>> = abs.iter().map(|a| a.slots.get(&k)).collect();
        let same = hs.iter().all(|h| *h == hs[0]);
        match (&hs[0], same) {
            (Some(Held::Obj(o)), true) if out.objs[*o].is_some() => {
                out.slots.insert(k, Held::Obj(*o));
            }
            _ => {
                let mut v: Vec<usize> = hs.iter().flatten().flat_map(|h| h.objs()).collect();
                v.sort_unstable();
                v.dedup();
                if !v.is_empty() {
                    out.slots.insert(k, Held::Maybe(v));
                }
            }
        }
    }
    out
}

/// One pass over the graph with escapes `esc` known.
fn round(cx: &Ctx<'_>, cut: &HashMap<BlockId, StateId>, esc: &[bool]) -> Round {
    let g = cx.g;
    let n = cx.cands.len();
    let nb = g.blocks.len();
    let mut w = Walk {
        cx,
        esc,
        r: Round {
            escaped: vec![false; n],
            use_blocks: vec![HashSet::new(); n],
            ..Round::default()
        },
    };
    let mut reached = vec![false; nb];
    for &(_, e) in &g.entries {
        reached[e.index()] = true;
    }
    let mut out: Vec<Option<Ab>> = vec![None; nb];
    let mut ins: Vec<Option<Ab>> = vec![None; nb];
    // Live edges into each block: (from, edge index).
    let mut live_in: Vec<Vec<(BlockId, usize)>> = vec![Vec::new(); nb];
    let empty = Ab {
        objs: vec![None; n],
        slots: HashMap::new(),
    };
    for &b in &cx.rpo {
        if !reached[b.index()] {
            continue;
        }
        let bd = g.block(b);
        let bi = cx.index[b.index()];
        let fwd: Vec<(BlockId, usize)> = live_in[b.index()]
            .iter()
            .copied()
            .filter(|(p, _)| cx.index[p.index()] < bi)
            .collect();
        let mut ab = if fwd.is_empty() {
            empty.clone()
        } else {
            let abs: Vec<&Ab> = fwd
                .iter()
                .map(|(p, _)| out[p.index()].as_ref().expect("a processed predecessor"))
                .collect();
            let abs: Vec<Ab> = abs.into_iter().cloned().collect();
            let refs: Vec<&Ab> = abs.iter().collect();
            merge(&mut w, &refs)
        };
        let header = cx.bodies.get(&b);
        if let Some(body) = header {
            // Objects made in the loop are new each iteration.
            for (o, c) in cx.cands.iter().enumerate() {
                if body.contains(&c.block) {
                    ab.objs[o] = None;
                }
            }
            let held: Vec<(Slot, Held)> = ab.slots.iter().map(|(k, h)| (*k, h.clone())).collect();
            for (k, h) in held {
                if h.objs().iter().any(|&o| body.contains(&cx.cands[o].block)) {
                    if live_slot(g, bd.pc, k, false) {
                        for o in h.objs() {
                            w.escape(o);
                        }
                    }
                    ab.slots.remove(&k);
                }
            }
        }
        // Parameters: one object on every edge (not at a loop header).
        for (i, &p) in bd.params.iter().enumerate() {
            let args: Vec<ValueId> = fwd
                .iter()
                .map(|&(from, ei)| g.block(from).term.edges()[ei].args[i])
                .collect();
            let objs: Vec<Option<usize>> = args.iter().map(|&a| w.al(a)).collect();
            if objs.iter().all(Option::is_none) {
                continue;
            }
            let same = objs.iter().all(|o| *o == objs[0]);
            match objs[0] {
                Some(o) if same && header.is_none() && ab.objs[o].is_some() => {
                    w.r.alias.insert(p, o);
                    w.touch(o, b);
                    for &(from, _) in &fwd {
                        w.touch(o, from);
                    }
                }
                _ => {
                    for o in objs.into_iter().flatten() {
                        w.escape(o);
                    }
                }
            }
        }
        ins[b.index()] = Some(ab.clone());
        if let Some(&st) = cut.get(&b) {
            w.deopt_use(Use::Term(b), st, &ab, b);
            out[b.index()] = Some(ab);
            continue;
        }
        for &v in &bd.insts {
            w.inst(v, &mut ab, b);
        }
        // The terminator.
        let mut taken: Vec<usize> = (0..bd.term.edges().len()).collect();
        match &bd.term {
            Term::Branch { cond, .. } => match w.r.folds.get(cond) {
                Some(Fold::Bool(true)) => taken = vec![0],
                Some(Fold::Bool(false)) => taken = vec![1],
                _ => {}
            },
            Term::Return { .. } => {
                if let Some(h) = ab.slots.get(&Slot::Acc).cloned() {
                    for o in h.objs() {
                        w.escape(o);
                    }
                }
            }
            Term::Bridge { pc, state, .. } => {
                w.escape_live_slots(&ab, *pc, true);
                w.escape_values(g.state(*state).values().collect::<Vec<_>>());
                forget(&mut ab);
            }
            Term::Leave(s) | Term::Deopt(s) => w.deopt_use(Use::Term(b), *s, &ab, b),
            Term::Jump(_) | Term::Unset => {}
        }
        // Edge arguments into loop headers (back-edges) are checked below;
        // forward ones by the target's parameters.
        let edges = bd.term.edges();
        for ei in taken {
            let e = &edges[ei];
            reached[e.to.index()] = true;
            live_in[e.to.index()].push((b, ei));
        }
        out[b.index()] = Some(ab);
    }
    // Back-edges: what reaches a loop header again must match what entered
    // it (objects made outside the loop), or not be referenced there
    // (objects made in it).
    for (&h, body) in &cx.bodies {
        let Some(hin) = ins[h.index()].clone() else {
            continue;
        };
        let hpc = g.block(h).pc;
        let hi = cx.index[h.index()];
        for &(from, ei) in &live_in[h.index()] {
            if cx.index[from.index()] < hi {
                continue;
            }
            let Some(ab) = out[from.index()].clone() else {
                continue;
            };
            let args = g.block(from).term.edges()[ei].args.clone();
            for a in args {
                if let Some(o) = w.al(a) {
                    w.escape(o);
                }
            }
            for (o, c) in cx.cands.iter().enumerate() {
                if body.contains(&c.block) {
                    continue;
                }
                if ab.objs[o] != hin.objs[o] {
                    w.escape(o);
                }
            }
            let keys: HashSet<Slot> = ab.slots.keys().chain(hin.slots.keys()).copied().collect();
            for k in keys {
                let (x, y) = (ab.slots.get(&k), hin.slots.get(&k));
                if x != y && live_slot(g, hpc, k, false) {
                    for o in x.into_iter().chain(y).flat_map(Held::objs) {
                        w.escape(o);
                    }
                }
            }
        }
    }
    w.r
}

/// Applies the analysis: replaces the slow paths `cut`, removes the
/// objects that do not escape. Returns the slow paths replaced.
fn rewrite(
    g: &mut Graph,
    cands: &[Cand],
    esc: &[bool],
    r: &Round,
    cut: &HashMap<BlockId, StateId>,
) -> usize {
    let n = cands.len();
    let alive = |o: usize| !esc[o];
    // Placeholders.
    let mut ph: Vec<Option<ValueId>> = vec![None; n];
    for (o, c) in cands.iter().enumerate() {
        if !alive(o) {
            continue;
        }
        let v = ValueId(g.insts.len() as u32);
        g.insts.push(super::super::graph::InstData {
            op: Op::Virtual(o as u32),
            args: Vec::new(),
            ty: Type::ANY,
            rep: Rep::Tagged,
            state: None,
            block: c.block,
            pc: g.inst(c.t).pc,
        });
        ph[o] = Some(v);
    }
    let alias_of = |v: ValueId| r.alias.get(&v).copied().filter(|&o| alive(o));
    // Rebuilt states, deduplicated.
    let mut made: HashMap<FrameState, StateId> = HashMap::new();
    let mut rebuild = |g: &mut Graph, u: &StateUse| -> StateId {
        let mut st = g.state(u.state).clone();
        let map = |v: ValueId| alias_of(v).and_then(|o| ph[o]).unwrap_or(v);
        if let Some(a) = st.acc.as_mut() {
            *a = map(*a);
        }
        for (_, v) in st.regs.iter_mut() {
            *v = map(*v);
        }
        for f in st.inlined.iter_mut() {
            for v in f.values_mut() {
                *v = map(*v);
            }
        }
        for &(slot, o) in &u.fixups {
            let p = ph[o].expect("a remaining object");
            match slot {
                Slot::Reg(reg) => st.regs.push((reg, p)),
                Slot::Acc => st.acc = Some(p),
            }
        }
        st.sunk = u
            .objs
            .iter()
            .filter(|(o, _)| alive(*o))
            .map(|(o, os)| SunkObj {
                v: ph[*o].expect("a remaining object"),
                shape: os.shape,
                inputs: vec![cands[*o].ctor, cands[*o].t],
                fields: os.fields.iter().map(|&(s, x)| (s, map(x))).collect(),
            })
            .collect();
        if let Some(&id) = made.get(&st) {
            return id;
        }
        let id = g.add_state(st.clone());
        made.insert(st, id);
        id
    };
    // Slow paths become deopts.
    let mut arms = 0;
    let mut cut_sorted: Vec<(BlockId, StateId)> = cut.iter().map(|(&b, &s)| (b, s)).collect();
    cut_sorted.sort_by_key(|x| x.0);
    for (b, s) in cut_sorted {
        let st = match r.uses.get(&Use::Term(b)) {
            Some(u) => rebuild(g, u),
            None => s,
        };
        let bd = g.block_mut(b);
        bd.insts.clear();
        bd.term = Term::Deopt(st);
        arms += 1;
    }
    // The allocations: their prototype, checked.
    for (o, c) in cands.iter().enumerate() {
        if !alive(o) {
            continue;
        }
        let st = match r.uses.get(&Use::New(o)) {
            Some(u) => rebuild(g, u),
            None => c.state,
        };
        g.insts[c.t.index()].op = Op::CtorProto;
        let pc = g.inst(c.t).pc;
        let chk = ValueId(g.insts.len() as u32);
        g.insts.push(super::super::graph::InstData {
            op: Op::CheckWord(c.proto),
            args: vec![c.t],
            ty: Type::BOT,
            rep: Rep::Tagged,
            state: Some(st),
            block: c.block,
            pc,
        });
        let insts = &mut g.block_mut(c.block).insts;
        let at = insts
            .iter()
            .position(|&x| x == c.t)
            .expect("the allocation in its block")
            + 1;
        insts.insert(at, chk);
    }
    // Instructions.
    let mut uses: Vec<(Use, StateUse)> = r.uses.iter().map(|(u, s)| (*u, s.clone())).collect();
    uses.sort_by_key(|(u, _)| match u {
        Use::Inst(v) => (0, v.index()),
        Use::Term(b) => (1, b.index()),
        Use::New(o) => (2, *o),
    });
    for (u, su) in &uses {
        match *u {
            Use::Inst(v) => {
                if r.removes.contains(&v) {
                    continue;
                }
                let st = rebuild(g, su);
                if r.setv.contains_key(&v) {
                    // The chain checks' state (the store itself is folded).
                    chain_checks(g, v, st, r);
                } else if g.inst(v).state.is_some() {
                    g.insts[v.index()].state = Some(st);
                }
            }
            Use::Term(b) if !cut.contains_key(&b) => {
                let st = rebuild(g, su);
                if let Term::Leave(s) | Term::Deopt(s) = &mut g.block_mut(b).term {
                    *s = st;
                }
            }
            Use::Term(_) | Use::New(_) => {}
        }
    }
    // Stores whose state use recorded nothing still need their checks.
    let mut setv: Vec<ValueId> = r.setv.keys().copied().collect();
    setv.sort();
    for v in setv {
        if !r.uses.contains_key(&Use::Inst(v)) {
            let st = r.setv[&v].2;
            chain_checks(g, v, st, r);
        }
    }
    // Everything the last round recorded is about remaining objects (it
    // found no new escape).
    let mut subst: HashMap<ValueId, ValueId> = HashMap::new();
    for (&v, &x) in &r.loads {
        let box_op = match g.inst(x).rep {
            Rep::Tagged | Rep::Word => {
                subst.insert(v, x);
                r_remove(g, v);
                continue;
            }
            Rep::Int32 => Op::BoxInt32,
            Rep::Float64 => Op::BoxFloat64,
            Rep::Bool => Op::BoxBool,
        };
        let d = &mut g.insts[v.index()];
        d.op = box_op;
        d.args = vec![x];
        d.state = None;
    }
    for &v in &r.removes {
        r_remove(g, v);
    }
    for (&v, &f) in &r.folds {
        let d = &mut g.insts[v.index()];
        d.args.clear();
        d.state = None;
        match f {
            Fold::Bool(b) => {
                d.op = Op::ConstBool(b);
                d.rep = Rep::Bool;
                d.ty = Type::BOOL;
            }
            Fold::Word(w) => {
                d.op = Op::ConstWord(w);
                d.rep = Rep::Tagged;
            }
        }
    }
    for &v in &r.guards {
        match g.inst(v).op {
            Op::InlineGuard {
                callee,
                code_word,
                this_object,
                ..
            } => {
                g.insts[v.index()].op = Op::InlineGuard {
                    callee,
                    this: callee,
                    code_word,
                    this_object,
                };
            }
            Op::InlineGuardV { .. } if alias_of(g.inst(v).args[1]).is_some() => {
                let c = g.inst(v).args[0];
                g.insts[v.index()].args[1] = c;
            }
            _ => {}
        }
    }
    // Parameters that are an object.
    let preds = g.preds();
    for (bi, pr) in preds.iter().enumerate() {
        let mut i = g.blocks[bi].params.len();
        while i > 0 {
            i -= 1;
            let p = g.blocks[bi].params[i];
            if alias_of(p).is_none() {
                continue;
            }
            g.blocks[bi].params.remove(i);
            for &(from, ei) in pr {
                let mut es = g.block_mut(from).term.edges_mut();
                es[ei].args.remove(i);
            }
            // Renumber the remaining parameters.
            for (k, &q) in g.blocks[bi].params.clone().iter().enumerate() {
                g.insts[q.index()].op = Op::Param(k as u32);
            }
        }
    }
    // Constant branches.
    for bi in 0..g.blocks.len() {
        let t = match &g.blocks[bi].term {
            Term::Branch { cond, then, else_ } => match g.inst(*cond).op {
                Op::ConstBool(true) => Some(then.clone()),
                Op::ConstBool(false) => Some(else_.clone()),
                _ => None,
            },
            _ => None,
        };
        if let Some(e) = t {
            g.blocks[bi].term = Term::Jump(e);
        }
    }
    prune(g);
    let resolve = |mut v: ValueId| {
        let mut k = 0;
        while let Some(&x) = subst.get(&v) {
            v = x;
            k += 1;
            if k > 64 {
                break;
            }
        }
        v
    };
    g.substitute(&resolve);
    if cfg!(debug_assertions) {
        // The allocations themselves are their prototypes now.
        check_no_uses(g, &|v| {
            alias_of(v).is_some() && !cands.iter().any(|c| c.t == v)
        });
    }
    arms
}

fn r_remove(g: &mut Graph, v: ValueId) {
    let b = g.inst(v).block;
    g.block_mut(b).insts.retain(|&i| i != v);
}

/// The prototype-chain checks of an `ADD` store into a removed object
/// (`NamedSetV` `v`), with state `st`, before it.
fn chain_checks(g: &mut Graph, v: ValueId, st: StateId, r: &Round) {
    let (_, ss, _) = r.setv[&v].clone();
    let b = g.inst(v).block;
    let pc = g.inst(v).pc;
    let mut new = Vec::new();
    for (obj, shape) in &ss.chain {
        let Some(shape) = *shape else {
            continue;
        };
        let c = ValueId(g.insts.len() as u32);
        g.insts.push(super::super::graph::InstData {
            op: Op::ConstWord(*obj),
            args: Vec::new(),
            ty: Type::ANY,
            rep: Rep::Tagged,
            state: None,
            block: b,
            pc,
        });
        let set = g.add_shape_set(vec![(shape, u64::from(ss.slot))]);
        let k = ValueId(g.insts.len() as u32);
        g.insts.push(super::super::graph::InstData {
            op: Op::CheckShape {
                set,
                kinds: KINDS_ANY,
                lay: false,
            },
            args: vec![c],
            ty: Type::BOT,
            rep: Rep::Tagged,
            state: Some(st),
            block: b,
            pc,
        });
        new.push(c);
        new.push(k);
    }
    let insts = &mut g.block_mut(b).insts;
    let at = insts.iter().position(|&x| x == v).unwrap_or(insts.len());
    for (k, x) in new.into_iter().enumerate() {
        insts.insert(at + k, x);
    }
}

/// Disconnects the blocks no entry reaches (their instructions removed).
fn prune(g: &mut Graph) {
    let mut seen = vec![false; g.blocks.len()];
    let mut work: Vec<BlockId> = g.entries.iter().map(|e| e.1).collect();
    while let Some(b) = work.pop() {
        if std::mem::replace(&mut seen[b.index()], true) {
            continue;
        }
        work.extend(g.succs(b));
    }
    for (bi, bd) in g.blocks.iter_mut().enumerate() {
        if !seen[bi] {
            bd.insts.clear();
            bd.term = Term::Return { pc: bd.pc };
        }
    }
}

/// Debug check: no operand, condition or edge argument of a reachable
/// block is a removed object.
fn check_no_uses(g: &Graph, gone: &dyn Fn(ValueId) -> bool) {
    for (bi, bd) in g.blocks.iter().enumerate() {
        for &v in &bd.insts {
            for &a in &g.inst(v).args {
                assert!(
                    !gone(a),
                    "escape: {a:?} still used by {v:?} {:?} in b{bi}",
                    g.inst(v).op
                );
            }
        }
        if let Term::Branch { cond, .. } = &bd.term {
            assert!(!gone(*cond), "escape: {cond:?} a branch condition");
        }
        for e in bd.term.edges() {
            for &a in &e.args {
                assert!(!gone(a), "escape: {a:?} an edge argument in b{bi}");
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Allocations sunk and slow paths replaced by the compilations of this
    /// thread (tests compile synchronously when the opt threshold is even).
    static TOTALS: std::cell::Cell<[usize; 2]> = const { std::cell::Cell::new([0; 2]) };
}

/// [`TOTALS`] so far.
#[cfg(test)]
pub(crate) fn totals() -> [usize; 2] {
    TOTALS.with(std::cell::Cell::get)
}
