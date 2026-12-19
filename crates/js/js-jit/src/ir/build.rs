//! Building JSIR from bytecode (design-jsir.md §4.2), stage (a).
//!
//! One forward pass over the bytecode. The speculation decisions are opt1's
//! (the [`Plan`] of `super::analysis::analyze`, with the same transfer
//! functions), so stage (a) runs the same operations unboxed as opt1 does:
//!
//! * registers the plan unboxes are SSA values of representation `Int32` or
//!   `Float64`; they are block parameters at joins and are written to the
//!   frame only where compiled code may leave (frame states) or where an
//!   instruction reads them from the frame (bridges);
//! * every other register lives in its frame slot (its home slot, design
//!   §6.2's stage (a) form): a write stores the word, a read loads it once
//!   per block;
//! * the accumulator is an SSA value of any representation within a block
//!   and is in `Vm::acc` at joins when it is live there; a tagged
//!   accumulator is always in `Vm::acc` too;
//! * every instruction without a rule here becomes an [`Op::Insn`] bridge,
//!   as opt1's generic instructions do.

use std::collections::HashMap;

use oxide_js_bytecode::code::{BinOp, Insn, UnOp};
use oxide_js_vm::value::{RawValue, raw_layout as L};

use super::analysis::{
    self as opt, OpKind, Plan, REASON_DENSE, REASON_ENTRY, Rep as PRep, Ty, binary_kind, number_ty,
    unary_kind,
};
use super::graph::{
    Arith, Bits, BlockId, BlockKind, Cmp, Edge, Graph, KINDS_ANY, Op, Slot, SoftLoad, Term,
    ValueId, recv_kinds,
};
use super::state::{FrameState, InlinedFrame, Mode, PushValues};
use super::types::{Rep, Type};
use crate::codegen::{ConstKind, Source};

/// An inlined callee being built (design-jsir.md §5.3, stage (c)): its
/// call, the inlined frames below it and its incoming values.
struct Level<'c> {
    c: &'c crate::inline::InlineCall,
    /// The compiled function's `Call` the inlining chain starts at.
    call: usize,
    /// The compiled function's values at that call that are not in their
    /// slots (the outermost part of every state of the chain).
    caller_regs: Vec<(u32, ValueId)>,
    /// The inlined frames below this one, at their calls.
    parents: Vec<InlinedFrame>,
    /// The call site of the call that pushes this frame (`None`: the
    /// compiled function's `Call` at `call`).
    site: Option<i64>,
    callee_v: ValueId,
    this_v: ValueId,
    args_v: Vec<ValueId>,
    /// The function and arguments of every inlined frame of the chain up
    /// to this one (outermost first): what a call out of this level with
    /// lazy frames stores (design-jsir.md §14.25).
    chain: Vec<(ValueId, Vec<ValueId>)>,
    /// A frame no call site describes (an accessor; design-jsir.md
    /// §14.26): pushed from these values.
    push: Option<PushValues>,
}

impl Level<'_> {
    /// The receiver of a `new` run inline (`ConstructKnown`): its frame
    /// is a construct frame.
    fn receiver(&self) -> Option<ValueId> {
        (self.c.new_site != 0).then_some(self.this_v)
    }
}

/// The receiver kinds of a field operation of site `ic` of `s`
/// ([`recv_kinds`]: Arrays too unless the key is `length`).
fn recv_kinds_in(s: &Source, ic: u32) -> u32 {
    recv_kinds(s.ic_head(ic) & oxide_js_vm::ic::FLAG_LENGTH != 0)
}

/// The prototype depth of named-load site `ic` of `s` if compiled code
/// can read it in place: 0 for an own data property, 1-4 for a prototype
/// data property (the site is checked again at run time).
fn site_depth_in(s: &Source, ic: u32) -> Option<u8> {
    use oxide_js_vm::ic::{head_depth, kind};
    let head = s.ic_head(ic);
    match s.ic_kind(ic) {
        kind::OWN_DATA => Some(0),
        kind::PROTO_DATA => {
            let d = head_depth(head);
            (1..=4).contains(&d).then_some(d as u8)
        }
        _ => None,
    }
}

/// Adds the layouts the inlined callees' sites know to `g`'s
/// (design-jsir.md §14.17).
fn merge_layouts(g: &mut Graph, c: &crate::inline::InlineCall) {
    for &l in &c.src.layouts {
        if !g.layouts.contains(&l) {
            g.layouts.push(l);
        }
    }
    for n in &c.nested {
        merge_layouts(g, &n.2);
    }
    for a in &c.alts {
        merge_layouts(g, a);
    }
}

/// A slot's value in the builder's environment.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Val {
    /// In the frame, not loaded in this block yet (tagged slots only).
    Mem,
    /// Not defined yet (unboxed registers before their first write).
    Undef,
    /// This SSA value; a tagged register's value is also in the frame
    /// slot unless [`Env::dirty`] says otherwise.
    V(ValueId),
}

#[derive(Debug, Clone)]
struct Env {
    regs: Vec<Val>,
    acc: Val,
    /// Tagged registers whose value ([`Val::V`]) may not be in the frame
    /// slot yet (home-slot store elision, design-jsir.md §6.2): it is
    /// stored where the slot is read ([`Builder::flush`]: bridges, the
    /// native operations that read registers from the frame) and written by
    /// the exits of the states made while it is dirty.
    dirty: Vec<bool>,
}

/// An inline fast path split from its bridge (see [`Builder::split`]).
struct Split {
    cont: BlockId,
    env: Env,
}

/// A number during the build: an `Int32` (`int`) or a `Float64` value.
#[derive(Clone, Copy)]
struct Num {
    v: ValueId,
    int: bool,
}

/// The right operand of a binary operator.
#[derive(Clone, Copy)]
enum Rhs {
    Acc,
    Reg(u32),
    Imm(i32),
}

/// Why a function is not built (it is then compiled by opt1, see
/// `ir::translate`).
pub(crate) type Refusal = String;

struct Builder<'a> {
    src: &'a Source,
    plan: &'a Plan,
    g: Graph,
    /// The block starting at each pc (and at the end), if reachable.
    block_at: Vec<Option<BlockId>>,
    /// The preheader of the loop whose header is at each pc (see
    /// [`super::graph::Loop`]): forward edges and the entry go there.
    pre_at: Vec<Option<BlockId>>,
    /// Blocks with parameters: entry points and blocks with several
    /// predecessors (their environment is rebuilt from the parameters).
    joins: Vec<bool>,
    /// The registers each join takes as parameters.
    param_regs: Vec<Vec<u32>>,
    /// The environment of the single predecessor of a non-join block.
    incoming: Vec<Option<Env>>,
    /// The step-budget charge at each leader (`codegen::run_lengths`).
    runs: Vec<u32>,
    cur: BlockId,
    env: Env,
    /// The instruction being built.
    pc: usize,
    /// Whether the current block has its terminator.
    done: bool,
    /// States made so far, by content.
    states: HashMap<FrameState, super::graph::StateId>,
    /// Whether compiled code reads objects in place (the object layout).
    objects: bool,
    /// Whether the plan's inlined calls are inlined (off: the IR budget
    /// was exceeded with them, see `super::max_ir_insts`).
    inlining: bool,
    /// Home-slot store elision ([`super::home_elision`]).
    elide: bool,
    /// Per join, per parameter: whether the tagged register is in its slot
    /// (holds the parameter's value) on entry. At a loop header these are
    /// the tagged registers the loop does not write: every edge into the
    /// loop stores them first if they are dirty, so the loop body never
    /// stores them again. At another join, the registers clean on every
    /// edge built so far (all of them are forward edges); `None` before
    /// the first edge.
    clean_in: Vec<Option<Vec<bool>>>,
    /// The last `Before` state of inlined code and where it was made (the
    /// block and its instruction count then): a later `Before` state of
    /// the same frames with the same registers, with no effect in between,
    /// resumes there instead (design-jsir.md §14.26, [`exit_merge`]).
    checkpoint: Option<(super::graph::StateId, BlockId, usize)>,
}

/// Exits of inlined code share states (`OXJS_IR_EXIT_MERGE`, design-jsir.md
/// §14.26): a check in an inlined body whose frames and registers are those
/// of an earlier check in the same block, with nothing but pure operations
/// and checks between them, leaves through the earlier check's state (the
/// interpreter runs the instructions in between again: they have no effect
/// and see the same values), so the body has one exit per stretch of pure
/// code rather than one per check.
pub(crate) fn exit_merge() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_IR_EXIT_MERGE").map_or(true, |v| v.trim() != "0"))
}

/// Builds the graph of `src` with opt1's `plan`.
/// `inlining`: whether the plan's inlined calls are built inline.
pub(crate) fn build(
    src: &Source,
    plan: &Plan,
    objects: bool,
    inlining: bool,
) -> Result<Graph, Refusal> {
    let n = src.insns.len();
    if n == 0 || plan.entry.len() != n {
        return Err("empty".into());
    }
    let insns = &src.insns;
    // ------------------------------------------------- blocks, reachability
    let mut start = vec![false; n + 1];
    start[0] = true;
    start[n] = true;
    for (pc, insn) in insns.iter().enumerate() {
        if plan.entry[pc] {
            start[pc] = true;
        }
        if let Some(t) = crate::codegen::target(insn) {
            if t as usize > n {
                return Err("jump out of range".into());
            }
            start[t as usize] = true;
            start[pc + 1] = true;
        }
        if !opt::falls_through(insn) {
            start[pc + 1] = true;
        }
    }
    let succs = |pc: usize| -> Vec<usize> {
        let insn = &insns[pc];
        let mut v = Vec::new();
        if opt::falls_through(insn) {
            v.push(pc + 1);
        }
        if let Some(t) = crate::codegen::target(insn) {
            v.push(t as usize);
        }
        v
    };
    let mut reach = vec![false; n + 1];
    let mut work: Vec<usize> = (0..n).filter(|&pc| plan.entry[pc]).collect();
    for &pc in &work {
        reach[pc] = true;
    }
    while let Some(pc) = work.pop() {
        if pc >= n {
            continue;
        }
        for s in succs(pc) {
            if !reach[s] {
                reach[s] = true;
                work.push(s);
            }
        }
    }
    // Loop headers: targets of back-edges.
    let mut is_loop = vec![false; n + 1];
    // The last back-edge into each loop header.
    let mut loop_end = vec![0usize; n + 1];
    for pc in (0..n).filter(|&pc| reach[pc]) {
        if let Some(t) = crate::codegen::target(&insns[pc])
            && t as usize <= pc
        {
            is_loop[t as usize] = true;
            loop_end[t as usize] = loop_end[t as usize].max(pc);
        }
    }
    let mut preds = vec![0u32; n + 1];
    for pc in (0..n).filter(|&pc| reach[pc]) {
        for s in succs(pc) {
            if start[s] {
                preds[s] += 1;
            }
        }
    }
    let mut b = Builder {
        src,
        plan,
        g: Graph {
            num_insns: n as u32,
            layouts: src.layouts.clone(),
            ..Graph::default()
        },
        block_at: vec![None; n + 1],
        pre_at: vec![None; n + 1],
        joins: vec![false; n + 1],
        param_regs: vec![Vec::new(); n + 1],
        incoming: vec![None; n + 1],
        runs: crate::codegen::run_lengths(src),
        cur: BlockId(0),
        env: Env {
            regs: Vec::new(),
            acc: Val::Mem,
            dirty: Vec::new(),
        },
        pc: 0,
        done: true,
        states: HashMap::new(),
        objects,
        inlining,
        elide: super::home_elision(),
        clean_in: vec![None; n + 1],
        checkpoint: None,
    };
    for c in plan.inline.iter().flatten().filter(|_| inlining) {
        merge_layouts(&mut b.g, c);
    }
    let entry = b.g.add_block(BlockKind::Entry, 0);
    let tagged_phis = super::tagged_phis();
    for pc in 0..=n {
        if !(start[pc] && reach[pc]) {
            continue;
        }
        let blk = b.g.add_block(BlockKind::Normal, pc as u32);
        b.block_at[pc] = Some(blk);
        let join = plan.entry.get(pc).copied().unwrap_or(false) || preds[pc] != 1;
        b.joins[pc] = join;
        if join && pc < n {
            let regs: Vec<u32> = (0..plan.rep.len() as u32)
                .filter(|&r| {
                    if plan.unboxed(r) {
                        plan.mustdef[pc].has(r)
                    } else {
                        // Tagged registers live here are SSA values too (still
                        // stored in their home slots).
                        tagged_phis && plan.live[pc].has(r)
                    }
                })
                .collect();
            for &r in &regs {
                let rep = b.reg_rep(r);
                b.g.add_param(blk, rep, rep_type(rep));
            }
            if is_loop[pc] {
                let pre = b.g.add_block(BlockKind::Normal, pc as u32);
                for &r in &regs {
                    let rep = b.reg_rep(r);
                    b.g.add_param(pre, rep, rep_type(rep));
                }
                b.pre_at[pc] = Some(pre);
                if b.elide {
                    // Tagged registers no instruction between the header and
                    // its last back-edge writes stay in their slots through
                    // the loop (a guess about the loop's extent: the edges
                    // into the header store the claimed registers, so a
                    // wrong guess costs a store, not correctness).
                    let mut written = vec![false; plan.rep.len()];
                    let mut out = Vec::new();
                    for insn in &insns[pc..=loop_end[pc]] {
                        opt::writes(insn, &mut out);
                        for &r in &out {
                            if let Some(w) = written.get_mut(r as usize) {
                                *w = true;
                            }
                        }
                    }
                    b.clean_in[pc] = Some(
                        regs.iter()
                            .map(|&r| !plan.unboxed(r) && !written[r as usize])
                            .collect(),
                    );
                }
            }
            b.param_regs[pc] = regs;
        }
    }
    let first = b.pre_at[0].or(b.block_at[0]).ok_or("pc 0 unreachable")?;
    // Registers live at pc 0 (read before written: `undefined`) are the
    // entry's arguments, loaded from the frame (unboxed ones are never
    // defined there).
    b.cur = entry;
    b.done = false;
    let mut args = Vec::new();
    for r in b.param_regs[0].clone() {
        let rep = b.reg_rep(r);
        let v = if rep == Rep::Tagged {
            b.push(
                Op::FrameLoad(Slot::Reg(r)),
                Vec::new(),
                Rep::Tagged,
                Type::ANY,
            )
        } else {
            b.dummy(rep)
        };
        args.push(v);
    }
    b.terminate(Term::Jump(Edge { to: first, args }));
    b.g.entries.push((0, entry));
    if b.clean_in[0].is_none() {
        // The entry's arguments were loaded from their slots.
        b.clean_in[0] = Some(vec![true; b.param_regs[0].len()]);
    }

    // ----------------------------------------------------------- body
    for pc in 0..=n {
        if let Some(blk) = b.block_at[pc] {
            if !b.done {
                // Fall through into the block.
                b.pc = pc.saturating_sub(1);
                let e = b.edge(pc)?;
                b.terminate(Term::Jump(e));
            }
            b.enter(blk, pc)?;
        } else if b.done {
            // Unreachable instructions.
            continue;
        }
        b.pc = pc;
        if pc == n {
            // Past the last instruction: `return undefined`.
            let u = b.word(L::UNDEFINED);
            b.store(Slot::Acc, u);
            b.terminate(Term::Return { pc: n as u32 });
            continue;
        }
        if b.runs[pc] > 0 {
            b.push(Op::Charge(b.runs[pc]), Vec::new(), Rep::Tagged, Type::BOT);
        }
        b.insn(pc)?;
        if !b.done && b.block_at[pc + 1].is_none() && start[pc + 1] {
            return Err(format!(
                "fall-through into an unreachable block at {}",
                pc + 1
            ));
        }
    }

    // ------------------------------------------- loop and handler entries
    for pc in 1..n {
        if !plan.code_entry[pc] {
            continue;
        }
        let Some(target) = b.pre_at[pc].or(b.block_at[pc]) else {
            continue;
        };
        let blk = b.g.add_block(BlockKind::PcEntry(pc as u32), pc as u32);
        b.cur = blk;
        b.pc = pc;
        b.done = false;
        let mut args = Vec::new();
        for r in b.param_regs[pc].clone() {
            let rep = b.reg_rep(r);
            let v = if rep == Rep::Tagged {
                b.push(
                    Op::FrameLoad(Slot::Reg(r)),
                    Vec::new(),
                    Rep::Tagged,
                    Type::ANY,
                )
            } else if plan.entry_loads[pc].contains(&r) {
                // A failed check leaves the frame as it is: the
                // interpreter runs from the entry pc.
                let st = b.g.add_state(FrameState {
                    pc: pc as u32,
                    mode: Mode::Before,
                    reason: REASON_ENTRY | r,
                    acc: None,
                    regs: Vec::new(),
                    inlined: Vec::new(),
                    sunk: Vec::new(),
                });
                let w = b.push(
                    Op::FrameLoad(Slot::Reg(r)),
                    Vec::new(),
                    Rep::Tagged,
                    Type::ANY,
                );
                let f = b.push_state(Op::CheckedUnboxNumber, vec![w], Rep::Float64, st);
                if rep == Rep::Int32 {
                    b.push_state(Op::CheckedFloat64ToInt32, vec![f], Rep::Int32, st)
                } else {
                    f
                }
            } else {
                // Not live here: any value of the representation.
                b.dummy(rep)
            };
            args.push(v);
        }
        b.terminate(Term::Jump(Edge { to: target, args }));
        b.g.entries.push((pc as u32, blk));
    }
    // ------------------------------------------------------ preheaders
    for pc in 0..n {
        let (Some(pre), Some(header)) = (b.pre_at[pc], b.block_at[pc]) else {
            continue;
        };
        let params = b.g.block(pre).params.clone();
        let regs = b.param_regs[pc].clone();
        let mut state_regs: Vec<(u32, ValueId)> = b
            .plan
            .exit_regs(pc)
            .into_iter()
            .filter_map(|r| regs.iter().position(|&x| x == r).map(|k| (r, params[k])))
            .collect();
        if b.elide {
            // Tagged parameters may not be in their slots (home-slot store
            // elision): a deopt there writes them.
            for (k, &r) in regs.iter().enumerate() {
                if !b.unboxed(r) {
                    state_regs.push((r, params[k]));
                }
            }
        }
        b.g.block_mut(pre).term = Term::Jump(Edge {
            to: header,
            args: params,
        });
        b.g.loops.push(super::graph::Loop {
            pc: pc as u32,
            header,
            pre,
            state_regs,
        });
    }
    b.g.no_hoist = plan.no_hoist.clone();
    b.g.no_packed = plan.no_packed.clone();
    b.g.live = plan.live.clone();
    b.g.acc_live = plan.acc_live.clone();
    b.g.no_sink = plan.no_sink.clone();
    b.g.quiet = b
        .src
        .insns
        .iter()
        .map(super::effects::bridge_quiet)
        .collect();
    Ok(b.g)
}

fn rep_type(rep: Rep) -> Type {
    match rep {
        Rep::Int32 => Type::INT32,
        Rep::Float64 => Type::NUMBER,
        Rep::Bool => Type::BOOL,
        Rep::Tagged | Rep::Word => Type::ANY,
    }
}

impl Builder<'_> {
    fn reg_rep(&self, r: u32) -> Rep {
        match self.plan.rep[r as usize] {
            PRep::I32 => Rep::Int32,
            PRep::F64 => Rep::Float64,
            PRep::Boxed => Rep::Tagged,
        }
    }

    fn unboxed(&self, r: u32) -> bool {
        self.plan.unboxed(r)
    }

    /// Starts building block `blk` at `pc`.
    fn enter(&mut self, blk: BlockId, pc: usize) -> Result<(), Refusal> {
        self.cur = blk;
        self.done = false;
        let nr = self.plan.rep.len();
        if self.joins[pc] {
            let mut regs: Vec<Val> = (0..nr as u32)
                .map(|r| {
                    if self.unboxed(r) {
                        Val::Undef
                    } else {
                        Val::Mem
                    }
                })
                .collect();
            let params = self.g.block(blk).params.clone();
            let mut dirty = vec![false; nr];
            let clean = self.clean_in[pc].as_deref();
            for (k, (&r, v)) in self.param_regs[pc].iter().zip(params).enumerate() {
                regs[r as usize] = Val::V(v);
                // Dirty unless known to be in the slot on every incoming path.
                let in_slot = clean.is_some_and(|c| c[k]);
                dirty[r as usize] = self.elide && !self.unboxed(r) && !in_slot;
            }
            self.env = Env {
                regs,
                acc: Val::Mem,
                dirty,
            };
        } else {
            self.env = self.incoming[pc]
                .take()
                .ok_or_else(|| format!("no predecessor environment at {pc}"))?;
        }
        Ok(())
    }

    fn rep(&self, v: ValueId) -> Rep {
        self.g.inst(v).rep
    }

    fn push(&mut self, op: Op, args: Vec<ValueId>, rep: Rep, ty: Type) -> ValueId {
        debug_assert!(!self.done, "instruction after the terminator");
        self.g
            .push(self.cur, op, args, rep, ty, None, self.pc as u32)
    }

    fn push_state(
        &mut self,
        op: Op,
        args: Vec<ValueId>,
        rep: Rep,
        st: super::graph::StateId,
    ) -> ValueId {
        self.g.push(
            self.cur,
            op,
            args,
            rep,
            rep_type(rep),
            Some(st),
            self.pc as u32,
        )
    }

    fn terminate(&mut self, t: Term) {
        self.g.block_mut(self.cur).term = t;
        self.done = true;
    }

    fn word(&mut self, w: u64) -> ValueId {
        let ty = match w {
            L::UNDEFINED => Type::UNDEFINED,
            L::NULL => Type::NULL,
            L::EMPTY => Type::HOLE,
            L::TRUE | L::FALSE => Type::BOOL,
            _ => Type::ANY,
        };
        self.push(Op::ConstWord(w), Vec::new(), Rep::Tagged, ty)
    }

    fn c_i32(&mut self, i: i32) -> ValueId {
        self.push(Op::ConstInt32(i), Vec::new(), Rep::Int32, Type::INT32)
    }

    fn c_f64(&mut self, x: f64) -> ValueId {
        self.push(
            Op::ConstFloat64(x.to_bits()),
            Vec::new(),
            Rep::Float64,
            Type::NUMBER,
        )
    }

    /// Some value of representation `rep` (for registers that are not live).
    fn dummy(&mut self, rep: Rep) -> ValueId {
        match rep {
            Rep::Int32 => self.c_i32(0),
            Rep::Float64 => self.c_f64(0.0),
            Rep::Bool => self.push(Op::ConstBool(false), Vec::new(), Rep::Bool, Type::BOOL),
            Rep::Tagged | Rep::Word => self.word(L::UNDEFINED),
        }
    }

    fn store(&mut self, slot: Slot, v: ValueId) {
        self.push(Op::FrameStore(slot), vec![v], Rep::Tagged, Type::BOT);
    }

    /// Sets tagged register `r` to `v`: stored to its home slot, or (with
    /// home-slot store elision) marked dirty.
    fn set_tagged_reg(&mut self, r: u32, v: ValueId) {
        self.env.regs[r as usize] = Val::V(v);
        if self.elide {
            self.env.dirty[r as usize] = true;
        } else {
            self.store(Slot::Reg(r), v);
        }
    }

    /// Stores tagged register `r`'s value to its slot if it is not there
    /// (something reads the slot).
    fn flush(&mut self, r: u32) {
        if !std::mem::take(&mut self.env.dirty[r as usize]) {
            return;
        }
        if let Val::V(v) = self.env.regs[r as usize] {
            self.store(Slot::Reg(r), v);
        }
    }

    /// Stores every dirty register (before a bridge: the VM reads the frame,
    /// may leave it to a handler or the interpreter, and may collect).
    fn flush_all(&mut self) {
        for r in 0..self.env.dirty.len() as u32 {
            self.flush(r);
        }
    }

    /// The tagged value of `v` (boxed if it is not tagged).
    fn boxed(&mut self, v: ValueId) -> ValueId {
        let (op, ty) = match self.rep(v) {
            Rep::Tagged | Rep::Word => return v,
            Rep::Int32 => (Op::BoxInt32, Type::INT32),
            Rep::Float64 => (Op::BoxFloat64, Type::NUMBER),
            Rep::Bool => (Op::BoxBool, Type::BOOL),
        };
        self.push(op, vec![v], Rep::Tagged, ty)
    }

    /// The value of unboxed register `r` (a placeholder before it is
    /// defined: it is then neither live nor read).
    fn reg_value(&mut self, r: u32) -> ValueId {
        match self.env.regs[r as usize] {
            Val::V(v) => v,
            _ => {
                let rep = self.reg_rep(r);
                self.dummy(rep)
            }
        }
    }

    /// The word of tagged register `r`.
    fn tagged_reg(&mut self, r: u32) -> ValueId {
        match self.env.regs[r as usize] {
            Val::V(v) if self.rep(v) == Rep::Tagged => v,
            _ => {
                let ty = Type::from_opt(self.plan.reg_ty(r));
                let v = self.push(Op::FrameLoad(Slot::Reg(r)), Vec::new(), Rep::Tagged, ty);
                self.env.regs[r as usize] = Val::V(v);
                self.env.dirty[r as usize] = false;
                v
            }
        }
    }

    /// The accumulator's word (moved to `Vm::acc` if it is unboxed).
    fn tagged_acc(&mut self) -> ValueId {
        self.materialize_acc();
        match self.env.acc {
            Val::V(v) => v,
            _ => {
                let ty = Type::from_opt(self.plan.acc_in[self.pc]);
                let v = self.push(Op::FrameLoad(Slot::Acc), Vec::new(), Rep::Tagged, ty);
                self.env.acc = Val::V(v);
                v
            }
        }
    }

    /// Moves an unboxed accumulator to `Vm::acc`.
    fn materialize_acc(&mut self) {
        if let Val::V(v) = self.env.acc
            && self.rep(v) != Rep::Tagged
        {
            let b = self.boxed(v);
            self.store(Slot::Acc, b);
            self.env.acc = Val::V(b);
        }
    }

    /// Sets the accumulator to a tagged value that is not in `Vm::acc`.
    fn set_acc_word(&mut self, v: ValueId) {
        self.store(Slot::Acc, v);
        self.env.acc = Val::V(v);
    }

    /// The state for leaving compiled code at the current instruction:
    /// the unboxed registers defined there and an unboxed accumulator
    /// (`acc`: whether to include it).
    fn state(&mut self, mode: Mode, reason: u32, acc: bool) -> super::graph::StateId {
        let pc = self.pc;
        let regs: Vec<u32> = self.plan.exit_regs(pc);
        let mut regs: Vec<(u32, ValueId)> =
            regs.into_iter().map(|r| (r, self.reg_value(r))).collect();
        // Tagged registers not in their slots yet.
        for (r, &d) in self.env.dirty.iter().enumerate() {
            if let (true, Val::V(v)) = (d, self.env.regs[r]) {
                regs.push((r as u32, v));
            }
        }
        let acc = match self.env.acc {
            Val::V(v) if acc && self.rep(v) != Rep::Tagged => Some(v),
            _ => None,
        };
        let s = FrameState {
            pc: pc as u32,
            mode,
            reason,
            acc,
            regs,
            inlined: Vec::new(),
            sunk: Vec::new(),
        };
        if let Some(&id) = self.states.get(&s) {
            return id;
        }
        let id = self.g.add_state(s.clone());
        self.states.insert(s, id);
        id
    }

    /// The deopt state of the current instruction (it runs again).
    fn deopt_state(&mut self) -> super::graph::StateId {
        let pc = self.pc as u32;
        self.state(Mode::Before, pc, true)
    }

    // ------------------------------------------------------------ edges

    /// The edge from the current block to the block at `t` (`self.pc`
    /// branches there): the accumulator goes to `Vm::acc` for a join where
    /// it is live; a join takes the unboxed registers as arguments; a
    /// back-edge goes through a block with the budget check.
    fn edge(&mut self, t: usize) -> Result<Edge, Refusal> {
        let mut to = self.block_at[t].ok_or_else(|| format!("edge to unreachable {t}"))?;
        if !self.joins[t] {
            if self.incoming[t].is_some() {
                return Err(format!("second edge into {t}"));
            }
            self.incoming[t] = Some(self.env.clone());
            return Ok(Edge {
                to,
                args: Vec::new(),
            });
        }
        if self.plan.acc_live.get(t).copied().unwrap_or(false) {
            self.materialize_acc();
        }
        let args: Vec<ValueId> = self.param_regs[t]
            .clone()
            .into_iter()
            .map(|r| {
                if self.unboxed(r) {
                    self.reg_value(r)
                } else {
                    self.tagged_reg(r)
                }
            })
            .collect();
        if self.elide {
            let regs = self.param_regs[t].clone();
            if self.pre_at[t].is_some() {
                // The registers the loop keeps in their slots (see
                // `Builder::clean_in`) are stored on every edge into it.
                let claim = self.clean_in[t].clone().unwrap_or_default();
                for (k, &r) in regs.iter().enumerate() {
                    if claim.get(k).copied().unwrap_or(false) {
                        self.flush(r);
                    }
                }
            } else if t > self.pc {
                let dirty = &self.env.dirty;
                let now: Vec<bool> = regs.iter().map(|&r| !dirty[r as usize]).collect();
                match &mut self.clean_in[t] {
                    Some(c) => c.iter_mut().zip(now).for_each(|(c, n)| *c &= n),
                    c @ None => *c = Some(now),
                }
            }
        }
        if t > self.pc {
            // Forward edges into a loop go through its preheader.
            if let Some(p) = self.pre_at[t] {
                to = p;
            }
            return Ok(Edge { to, args });
        }
        // A back-edge: the safepoint check in a block of its own (it
        // writes the unboxed registers back if it leaves).
        let st = self.state(Mode::After, self.pc as u32, false);
        let from = self.cur;
        let done = self.done;
        let blk = self.g.add_block(BlockKind::BackEdge, self.pc as u32);
        self.cur = blk;
        self.done = false;
        self.push_state(Op::Safepoint(t as u32), Vec::new(), Rep::Tagged, st);
        self.terminate(Term::Jump(Edge { to, args }));
        self.cur = from;
        self.done = done;
        Ok(Edge {
            to: blk,
            args: Vec::new(),
        })
    }

    fn branch(&mut self, cond: ValueId, yes: usize, no: usize) -> Result<(), Refusal> {
        let then = self.edge(yes)?;
        let else_ = self.edge(no)?;
        self.terminate(Term::Branch { cond, then, else_ });
        Ok(())
    }

    // ---------------------------------------------------------- numbers

    /// The word `v` (of opt1 type `ty`) as a number; a deopt unless `ty`
    /// is a number type.
    fn word_num(&mut self, v: ValueId, ty: Ty) -> Num {
        if ty == Ty::I32 {
            let i = self.push(Op::UnboxInt32, vec![v], Rep::Int32, Type::INT32);
            return Num { v: i, int: true };
        }
        let f = if ty.is_num() {
            self.push(Op::UnboxNumber, vec![v], Rep::Float64, Type::NUMBER)
        } else {
            let st = self.deopt_state();
            self.push_state(Op::CheckedUnboxNumber, vec![v], Rep::Float64, st)
        };
        Num { v: f, int: false }
    }

    /// The accumulator as a number (before the current instruction).
    fn acc_num(&mut self) -> Num {
        if let Val::V(v) = self.env.acc {
            match self.rep(v) {
                Rep::Int32 => return Num { v, int: true },
                Rep::Float64 => return Num { v, int: false },
                _ => {}
            }
        }
        let w = self.tagged_acc();
        let ty = self.plan.acc_in[self.pc];
        self.word_num(w, ty)
    }

    /// Register `r` as a number.
    fn reg_num(&mut self, r: u32) -> Num {
        if self.unboxed(r) {
            let v = self.reg_value(r);
            return Num {
                v,
                int: self.rep(v) == Rep::Int32,
            };
        }
        let w = self.tagged_reg(r);
        let ty = self.plan.reg_ty(r);
        self.word_num(w, ty)
    }

    fn num_f64(&mut self, n: Num) -> ValueId {
        if n.int {
            self.push(Op::Int32ToFloat64, vec![n.v], Rep::Float64, Type::NUMBER)
        } else {
            n.v
        }
    }

    /// ToInt32.
    fn num_int32(&mut self, n: Num) -> ValueId {
        if n.int {
            n.v
        } else {
            self.push(
                Op::TruncateFloat64ToInt32,
                vec![n.v],
                Rep::Int32,
                Type::INT32,
            )
        }
    }

    /// Number `n` in unboxed register `r`'s representation.
    /// `n` in register `r`'s representation. `any`: the value is of no
    /// known type (the plan speculated it to be a Number of `r`'s kind,
    /// `analysis` "counters"): an `Int32` register takes it through a
    /// checked conversion whose failure leaves before the instruction (the
    /// next compilation does not speculate there).
    fn num_rep(&mut self, n: Num, r: u32, any: bool) -> Result<ValueId, Refusal> {
        match self.reg_rep(r) {
            Rep::Int32 if n.int => Ok(n.v),
            Rep::Int32 if any => {
                let pc = self.pc as u32;
                let st = self.state(Mode::Before, super::analysis::REASON_INT | pc, true);
                Ok(self.push_state(Op::CheckedFloat64ToInt32, vec![n.v], Rep::Int32, st))
            }
            Rep::Int32 => Err(format!("an f64 for i32 register r{r} at {}", self.pc)),
            _ => Ok(self.num_f64(n)),
        }
    }

    fn set_acc(&mut self, v: ValueId) {
        self.env.acc = Val::V(v);
    }

    /// The accumulator's truth if it is known to be a Boolean or a Number
    /// (else ToBoolean of `Vm::acc`).
    fn acc_truth(&mut self) -> ValueId {
        if let Val::V(v) = self.env.acc {
            match self.rep(v) {
                Rep::Bool => return v,
                Rep::Int32 => return self.push(Op::Int32Truth, vec![v], Rep::Bool, Type::BOOL),
                Rep::Float64 => {
                    return self.push(Op::Float64Truth, vec![v], Rep::Bool, Type::BOOL);
                }
                Rep::Tagged | Rep::Word => {}
            }
        }
        match self.plan.acc_in[self.pc] {
            Ty::Bool => {
                let w = self.tagged_acc();
                self.push(Op::BoolWordTruth, vec![w], Rep::Bool, Type::BOOL)
            }
            Ty::I32 | Ty::F64 => {
                let w = self.tagged_acc();
                let f = self.push(Op::UnboxNumber, vec![w], Rep::Float64, Type::NUMBER);
                self.push(Op::Float64Truth, vec![f], Rep::Bool, Type::BOOL)
            }
            _ => self.push(Op::TruthyAcc, Vec::new(), Rep::Bool, Type::BOOL),
        }
    }

    // ------------------------------------------------------ instructions

    fn insn(&mut self, pc: usize) -> Result<(), Refusal> {
        let insn = self.src.insns[pc];
        match insn {
            Insn::LdaInt(i) => {
                let v = self.c_i32(i);
                self.set_acc(v);
            }
            Insn::LdaConst(c) => match self.src.consts.get(c as usize) {
                Some(&ConstKind::Number(x)) => {
                    let v = if number_ty(x) == Ty::I32 {
                        self.c_i32(x as i32)
                    } else {
                        self.c_f64(x)
                    };
                    self.set_acc(v);
                }
                _ => self.bridge(pc)?,
            },
            Insn::LdaUndefined | Insn::LdaNull | Insn::LdaHole | Insn::LdaTrue | Insn::LdaFalse => {
                let w = match insn {
                    Insn::LdaUndefined => L::UNDEFINED,
                    Insn::LdaNull => L::NULL,
                    Insn::LdaHole => L::EMPTY,
                    Insn::LdaTrue => RawValue::Bool(true).bits(),
                    _ => RawValue::Bool(false).bits(),
                };
                let v = self.word(w);
                self.set_acc_word(v);
            }
            Insn::Ldar(r) => {
                if self.unboxed(r) {
                    let v = self.reg_value(r);
                    self.set_acc(v);
                } else {
                    let v = self.tagged_reg(r);
                    self.set_acc_word(v);
                }
            }
            Insn::Star(r) => {
                if self.unboxed(r) {
                    let any = !self.plan.acc_in[self.pc].is_num();
                    let n = self.acc_num();
                    let v = self.num_rep(n, r, any)?;
                    self.env.regs[r as usize] = Val::V(v);
                } else {
                    let v = match self.env.acc {
                        Val::V(v) if self.rep(v) != Rep::Tagged => self.boxed(v),
                        _ => self.tagged_acc(),
                    };
                    self.set_tagged_reg(r, v);
                }
            }
            Insn::Mov { src, dst } => {
                if self.unboxed(dst) {
                    let any = !self.unboxed(src) && !self.plan.reg_ty(src).is_num();
                    let n = self.reg_num(src);
                    let v = self.num_rep(n, dst, any)?;
                    self.env.regs[dst as usize] = Val::V(v);
                } else {
                    let v = if self.unboxed(src) {
                        let v = self.reg_value(src);
                        self.boxed(v)
                    } else {
                        self.tagged_reg(src)
                    };
                    self.set_tagged_reg(dst, v);
                }
            }
            Insn::Binary { op, lhs } => self.binary(pc, op, lhs, Rhs::Acc)?,
            Insn::BinaryReg { op, lhs, rhs } => self.binary(pc, op, lhs, Rhs::Reg(rhs))?,
            Insn::BinaryInt { op, lhs, imm } => self.binary(pc, op, lhs, Rhs::Imm(imm))?,
            Insn::Unary(op) => self.unary(pc, op)?,
            Insn::Jump(t) => {
                let e = self.edge(t as usize)?;
                self.terminate(Term::Jump(e));
            }
            Insn::JumpIfTrue(t) | Insn::JumpIfFalse(t) => {
                let c = self.acc_truth();
                if matches!(insn, Insn::JumpIfTrue(_)) {
                    self.branch(c, t as usize, pc + 1)?;
                } else {
                    self.branch(c, pc + 1, t as usize)?;
                }
            }
            Insn::JumpIfIntEq { reg, value, target } if self.unboxed(reg) => {
                let n = self.reg_num(reg);
                let c = if n.int {
                    let k = self.c_i32(value);
                    self.push(
                        Op::Int32Compare(Cmp::Eq),
                        vec![n.v, k],
                        Rep::Bool,
                        Type::BOOL,
                    )
                } else {
                    let k = self.c_f64(f64::from(value));
                    self.push(
                        Op::Float64Compare(Cmp::Eq),
                        vec![n.v, k],
                        Rep::Bool,
                        Type::BOOL,
                    )
                };
                self.branch(c, target as usize, pc + 1)?;
            }
            Insn::Return => {
                self.materialize_acc();
                self.terminate(Term::Return { pc: pc as u32 });
            }
            Insn::Call {
                callee,
                this,
                args,
                argc,
            } if self.objects
                && self.inlining
                && !self.unboxed(callee)
                && self.plan.inline.get(pc).is_some_and(Option::is_some) =>
            {
                let c = self.plan.inline[pc].clone().expect("checked above");
                self.inline_call(pc, &c, callee, Some(this), args, argc)?;
            }
            // `ConstructKnown` (design-jsir.md §14.24): a `new` of the
            // constructor its feedback recorded, run inline.
            Insn::New { callee, args, argc }
                if self.objects
                    && self.inlining
                    && !self.unboxed(callee)
                    && self.plan.inline.get(pc).is_some_and(Option::is_some) =>
            {
                let c = self.plan.inline[pc].clone().expect("checked above");
                self.inline_call(pc, &c, callee, None, args, argc)?;
            }
            Insn::Call {
                callee, args, argc, ..
            } if self.math_ok(pc, callee, args, argc) => {
                let Some((op, f, off)) = self.plan.math[pc] else {
                    unreachable!("checked by math_ok")
                };
                // The built-in's identity is read from the frame.
                self.flush(callee);
                let st = self.deopt_state();
                let mut xs = Vec::new();
                for a in args..args + argc {
                    let n = self.reg_num(a);
                    xs.push(self.num_f64(n));
                }
                let op = Op::MathCall { op, callee, f, off };
                let v = self.push_state(op, xs, Rep::Float64, st);
                self.set_acc(v);
            }
            Insn::Call {
                callee, this, args, ..
            } if self.strcall_ok(pc, callee, this, args) => {
                let Some((op, f, off)) = self.plan.strcall[pc] else {
                    unreachable!("checked by strcall_ok")
                };
                // The callee, `this` and a pushed value are read from the
                // frame.
                self.flush(callee);
                self.flush(this);
                self.flush(args);
                let st = self.deopt_state();
                match op {
                    opt::StrOp::ArrayPush => {
                        // The value is stored boxed: from the frame.
                        if let Val::V(v) = self.env.regs[args as usize]
                            && self.unboxed(args)
                        {
                            let b = self.boxed(v);
                            self.store(Slot::Reg(args), b);
                        }
                        let op = Op::ArrayPush {
                            callee,
                            this,
                            arg: args,
                            f,
                            off,
                        };
                        let v = self.push_state(op, Vec::new(), Rep::Int32, st);
                        self.set_acc(v);
                    }
                    opt::StrOp::CharCodeAt => {
                        let n = self.reg_num(args);
                        let x = self.num_f64(n);
                        let op = Op::CharCodeAt {
                            callee,
                            this,
                            f,
                            off,
                        };
                        let v = self.push_state(op, vec![x], Rep::Int32, st);
                        self.set_acc(v);
                    }
                    opt::StrOp::FromCharCode => {
                        let n = self.reg_num(args);
                        let x = self.num_f64(n);
                        let op = Op::FromCharCode { callee, f, off };
                        self.push_state(op, vec![x], Rep::Tagged, st);
                        // The accumulator is overwritten in `Vm::acc`.
                        self.env.acc = Val::Mem;
                    }
                }
            }
            Insn::GetKeyed { obj, .. }
                if self.plan.typed[pc]
                    && !self.plan.failed[pc]
                    && self.plan.acc_in[pc].is_num()
                    && !self.unboxed(obj) =>
            {
                let st = self.deopt_state();
                let key = self.acc_num();
                let int = self.plan.typed_int[pc];
                let rep = if int { Rep::Int32 } else { Rep::Float64 };
                let v = if super::ranges() {
                    // Stage (e): the view and the access as operations of
                    // their own (the passes share, hoist and drop checks).
                    let o = self.tagged_reg(obj);
                    let (base, kind, len) = self.typed_view(o, st);
                    let op = Op::TypedLoadAt { int, bounds: true };
                    self.push_state(op, vec![base, kind, len, key.v, o], rep, st)
                } else {
                    self.flush(obj);
                    let op = Op::TypedLoad { reg: obj, int };
                    self.push_state(op, vec![key.v], rep, st)
                };
                self.set_acc(v);
            }
            Insn::SetKeyed { obj, key }
                if self.plan.typed[pc]
                    && !self.plan.failed[pc]
                    && self.plan.acc_in[pc].is_num()
                    && self.plan.reg_ty(key).is_num()
                    && !self.unboxed(obj) =>
            {
                let st = self.deopt_state();
                let k = self.reg_num(key);
                let x = self.acc_num();
                let f = self.num_f64(x);
                if super::ranges() {
                    let o = self.tagged_reg(obj);
                    let (base, kind, len) = self.typed_view(o, st);
                    let op = Op::TypedStoreAt { bounds: true };
                    self.push_state(op, vec![base, kind, len, k.v, o, f], Rep::Tagged, st);
                } else {
                    self.flush(obj);
                    let op = Op::TypedStore { reg: obj };
                    self.push_state(op, vec![k.v, f], Rep::Tagged, st);
                }
            }
            // Stage (e) (design-jsir.md §14.30): a dense element load whose
            // site never missed, as a view and an access that deopt on a
            // miss (so the loop around it runs no JavaScript). The site saw
            // only index keys (any other key misses), so a key of unknown
            // type is checked to be a Number.
            Insn::GetKeyed { obj, .. }
                if self.objects && self.plan.dense[pc] && !self.unboxed(obj) =>
            {
                let st = self.state(Mode::Before, REASON_DENSE | pc as u32, true);
                let key = self.acc_num();
                let o = self.tagged_reg(obj);
                let (view, len) = self.dense_view(o, false, st);
                let w = self.push_state(
                    Op::DenseLoadAt { bounds: true },
                    vec![view, len, key.v, o],
                    Rep::Tagged,
                    st,
                );
                self.set_acc_word(w);
            }
            Insn::SetKeyed { obj, key }
                if self.objects && self.plan.dense[pc] && !self.unboxed(obj) =>
            {
                let st = self.state(Mode::Before, REASON_DENSE | pc as u32, true);
                let k = self.reg_num(key);
                let x = if self.acc_unboxed_num() {
                    self.acc_num().v
                } else {
                    self.tagged_acc()
                };
                let o = self.tagged_reg(obj);
                let (view, len) = self.dense_view(o, true, st);
                let op = Op::DenseStoreAt { bounds: true };
                self.push_state(op, vec![view, len, k.v, o, x], Rep::Tagged, st);
            }
            // opt1's dense element load: a present element inline, the
            // bridge on a miss.
            Insn::GetKeyed { obj, .. }
                if self.objects
                    && !self.plan.failed[pc]
                    && self.plan.acc_in[pc].is_num()
                    && !self.unboxed(obj) =>
            {
                self.flush(obj);
                let key = self.acc_num();
                let w = self.push(
                    Op::LoadDenseElement { reg: obj },
                    vec![key.v],
                    Rep::Tagged,
                    Type::ANY,
                );
                let ok = self.push(Op::IsNotHole, vec![w], Rep::Bool, Type::BOOL);
                let s = self.split(ok, pc);
                self.set_acc_word(w);
                self.join(s, true);
            }
            // opt1's dense element store: an existing element of an
            // extensible Array inline, the bridge on a miss.
            Insn::SetKeyed { obj, key }
                if self.objects
                    && !self.plan.failed[pc]
                    && self.plan.reg_ty(key).is_num()
                    && !self.unboxed(obj) =>
            {
                self.flush(obj);
                let k = self.reg_num(key);
                let v = if self.acc_unboxed_num() {
                    self.acc_num().v
                } else {
                    self.tagged_acc()
                };
                let ok = self.push(
                    Op::StoreDenseElement { reg: obj },
                    vec![k.v, v],
                    Rep::Bool,
                    Type::BOOL,
                );
                let s = self.split(ok, pc);
                self.join(s, false);
            }
            // A numeric `SetNamed` into the own data property the site saw
            // (one shape): checked shape, then the store; a deopt on a miss.
            Insn::SetNamed { obj, ic, .. }
                if self.objects
                    && !self.unboxed(obj)
                    && self.acc_unboxed_num()
                    && !self.plan.failed[pc]
                    && self.src.ic_addr(ic).is_some()
                    && self.src.own_data_cases(ic).len() == 1 =>
            {
                let st = self.deopt_state();
                let x = self.acc_num();
                let o = self.tagged_reg(obj);
                let cases = self.src.own_data_cases(ic);
                let slot = cases[0].1 as u32;
                let set = self.g.add_shape_set(cases);
                let lay = self.g.set_layouts(set).is_some();
                self.push_state(
                    Op::CheckShape {
                        set,
                        kinds: self.recv_kinds(ic),
                        lay,
                    },
                    vec![o],
                    Rep::Tagged,
                    st,
                );
                self.push_state(Op::StoreFieldNum { slot }, vec![o, x.v], Rep::Tagged, st);
            }
            // `SetNamed` of a tagged value into the own data property the site
            // saw (one shape): checked shape, then the store with the write
            // barrier; a deopt on a miss (after one, the bridge).
            Insn::SetNamed { obj, ic, .. }
                if self.objects
                    && !self.unboxed(obj)
                    && !self.acc_unboxed_num()
                    && !self.plan.failed[pc]
                    && self.src.ic_addr(ic).is_some()
                    && self.src.own_data_cases(ic).len() == 1 =>
            {
                let st = self.deopt_state();
                let x = self.tagged_acc();
                let o = self.tagged_reg(obj);
                let cases = self.src.own_data_cases(ic);
                let slot = cases[0].1 as u32;
                let set = self.g.add_shape_set(cases);
                let lay = self.g.set_layouts(set).is_some();
                self.push_state(
                    Op::CheckShape {
                        set,
                        kinds: self.recv_kinds(ic),
                        lay,
                    },
                    vec![o],
                    Rep::Tagged,
                    st,
                );
                self.push_state(Op::StoreField { slot }, vec![o, x], Rep::Tagged, st);
            }
            // opt1's numeric `SetNamed`: an own data property through the
            // site, the bridge on a miss; the accumulator stays unboxed.
            Insn::SetNamed { obj, ic, .. }
                if self.objects
                    && !self.unboxed(obj)
                    && self.acc_unboxed_num()
                    && self.src.ic_addr(ic).is_some()
                    && self.src.ic_kind(ic) == oxide_js_vm::ic::kind::OWN_DATA =>
            {
                self.flush(obj);
                let x = self.acc_num();
                let ok = self.push(
                    Op::StoreNamedOwnNum { reg: obj, ic },
                    vec![x.v],
                    Rep::Bool,
                    Type::BOOL,
                );
                let s = self.split(ok, pc);
                self.join(s, false);
            }
            Insn::GetNamed { obj, .. } if self.plan.str_length[pc] && !self.unboxed(obj) => {
                self.flush(obj);
                let st = self.deopt_state();
                let v = self.push_state(Op::StrLength(obj), Vec::new(), Rep::Int32, st);
                self.set_acc(v);
            }
            // Stage (e): on the value, so the passes can hoist it.
            Insn::GetNamed { obj, .. }
                if self.plan.array_length[pc] && !self.unboxed(obj) && super::ranges() =>
            {
                let st = self.deopt_state();
                let o = self.tagged_reg(obj);
                let v = self.push_state(Op::LoadArrayLength, vec![o], Rep::Int32, st);
                self.set_acc(v);
            }
            Insn::GetNamed { obj, .. } if self.plan.array_length[pc] && !self.unboxed(obj) => {
                self.flush(obj);
                let st = self.deopt_state();
                let v = self.push_state(Op::ArrayLength(obj), Vec::new(), Rep::Int32, st);
                self.set_acc(v);
            }
            // A named load of generic code (design-jsir.md §14.22): the
            // field operations on a hit; on a miss the site read at run time
            // and the bridge if that misses too. Never a deopt.
            Insn::GetNamed { obj, ic, .. }
                if self.objects
                    && self.plan.soft_named[pc]
                    && !self.plan.failed[pc]
                    && !self.unboxed(obj)
                    && self.src.ic_addr(ic).is_some()
                    && ((1..=4).contains(&self.src.own_data_cases(ic).len())
                        || self.src.proto_chain(ic).is_some()) =>
            {
                let sl = self.soft_load(ic).expect("checked");
                let site = self.src.ic_addr(ic).expect("checked");
                let depth = self.site_depth(ic).unwrap_or(u8::MAX);
                let load = match self.g.soft_loads.iter().position(|x| *x == sl) {
                    Some(i) => i as u32,
                    None => {
                        self.g.soft_loads.push(sl);
                        (self.g.soft_loads.len() - 1) as u32
                    }
                };
                let o = self.tagged_reg(obj);
                let w = self.push(
                    Op::LoadNamedSoft { load, site, depth },
                    vec![o],
                    Rep::Tagged,
                    Type::ANY,
                );
                let ok = self.push(Op::IsNotHole, vec![w], Rep::Bool, Type::BOOL);
                let s = self.split(ok, pc);
                self.set_acc_word(w);
                self.join(s, true);
            }
            Insn::GetNamed { obj, ic, .. }
                if self.objects
                    && (self.plan.named_num[pc] || self.plan.named_obj[pc])
                    && !self.unboxed(obj)
                    && self.src.ic_addr(ic).is_some()
                    && !self.src.own_data_cases(ic).is_empty() =>
            {
                let st = self.deopt_state();
                let o = self.tagged_reg(obj);
                let w = self.load_field(o, ic, st);
                if self.plan.named_num[pc] {
                    let f = self.push_state(Op::CheckedUnboxNumber, vec![w], Rep::Float64, st);
                    self.set_acc(f);
                } else {
                    self.set_acc_word(w);
                }
            }
            // A prototype data property or a missing one (design-jsir.md
            // §15: the receiver's shape implies its prototype): the
            // receiver's shape, each chain level's shape (the level's object
            // is the site's), the holder's field or `undefined`.
            Insn::GetNamed { obj, ic, .. }
                if self.objects
                    && !self.unboxed(obj)
                    && !self.plan.failed[pc]
                    && self.src.ic_addr(ic).is_some()
                    && self.src.proto_chain(ic).is_some() =>
            {
                let st = self.deopt_state();
                let o = self.tagged_reg(obj);
                let w = self.load_proto(o, ic, st);
                self.set_acc_word(w);
            }
            // A data property site the field operations do not take (one
            // of them deopted here or nearby: the site's shapes change, as
            // when constructors are created again and again): the site read
            // at run time, the bridge on a miss (it updates the site, so the
            // next run hits again; no deopt, no recompilation).
            Insn::GetNamed { obj, ic, .. }
                if self.objects
                    && !self.unboxed(obj)
                    && self.src.ic_addr(ic).is_some()
                    && self.site_depth(ic).is_some() =>
            {
                let site = self.src.ic_addr(ic).expect("checked");
                let depth = self.site_depth(ic).expect("checked");
                let o = self.tagged_reg(obj);
                let w = self.push(
                    Op::LoadNamedSiteOrHole { site, depth },
                    vec![o],
                    Rep::Tagged,
                    Type::ANY,
                );
                let ok = self.push(Op::IsNotHole, vec![w], Rep::Bool, Type::BOOL);
                let s = self.split(ok, pc);
                self.set_acc_word(w);
                self.join(s, true);
            }
            // A global binding read through its site (as inlined code does),
            // with a deopt on a miss, rather than a bridge: with escape
            // analysis (design-jsir.md §14.31), so that the temporaries of
            // `new G(...)` sequences do not live across a bridge.
            Insn::LdaGlobal { ic, .. }
                if self.objects
                    && !self.plan.failed[pc]
                    && super::passes::escape::enabled()
                    && self.src.ic_addr(ic).is_some()
                    && matches!(
                        self.src.ic_kind(ic),
                        oxide_js_vm::ic::kind::GLOBAL_LEX
                            | oxide_js_vm::ic::kind::GLOBAL_SHAPED
                            | oxide_js_vm::ic::kind::GLOBAL_DICT
                    ) =>
            {
                let site = self.src.ic_addr(ic).expect("checked");
                let st = self.deopt_state();
                let kind = self.src.ic_kind(ic);
                let v = self.push_state(
                    Op::LoadGlobalSite { site, kind },
                    Vec::new(),
                    Rep::Tagged,
                    st,
                );
                self.set_acc_word(v);
            }
            // Allocations and frame reads (`h_light_v`): no bridge, so no
            // registers written back; the bridge only if the helper could
            // not run the instruction.
            Insn::CreateObject { .. }
            | Insn::CreateArray
            | Insn::CreateClosure(_)
            | Insn::LdaFunc
            | Insn::LdaArgc
            | Insn::LdaNewTarget
                if light_values() =>
            {
                let (op, x, y) = oxide_js_vm::jit::light_op::of(&insn).expect("a light operation");
                let w = self.push(
                    Op::LightV { op, x, y: y as u32 },
                    Vec::new(),
                    Rep::Tagged,
                    Type::ANY,
                );
                let ok = self.push(Op::IsNotHole, vec![w], Rep::Bool, Type::BOOL);
                let s = self.split(ok, pc);
                self.set_acc_word(w);
                self.join(s, true);
            }
            // A check that deopts on `undefined` or `null` (the VM then
            // throws), nothing for a Number or a Boolean; the bridge once
            // the check failed in this code.
            Insn::RequireObjectCoercible if !self.plan.failed[pc] => {
                let unboxed = matches!(self.env.acc, Val::V(v)
                    if matches!(self.rep(v), Rep::Int32 | Rep::Float64 | Rep::Bool));
                let ty = self.plan.acc_in[pc];
                if !unboxed && !ty.is_num() && ty != Ty::Bool {
                    let w = self.tagged_acc();
                    let st = self.deopt_state();
                    self.push_state(Op::CheckNotNullish, vec![w], Rep::Tagged, st);
                }
            }
            _ => self.bridge(pc)?,
        }
        Ok(())
    }

    /// The prototype depth of named-load site `ic` if compiled code can read
    /// it in place: 0 for an own data property, 1-4 for a prototype data
    /// property (the site is checked again at run time).
    /// The view of typed array word `o` (deopt state `st`): its data
    /// address, element kind and length ([`Op::TypedView`]).
    fn typed_view(&mut self, o: ValueId, st: super::graph::StateId) -> (ValueId, ValueId, ValueId) {
        let base = self.push_state(Op::TypedView, vec![o], Rep::Word, st);
        let kind = self.push(Op::TypedKind, vec![o, base], Rep::Int32, Type::INT32);
        let len = self.push(Op::TypedLength, vec![o, base], Rep::Int32, Type::INT32);
        (base, kind, len)
    }

    /// The dense view of object word `o` (deopt state `st`; `store`: for
    /// a store): the address of element 0 and the elements' length
    /// ([`Op::DenseView`]).
    fn dense_view(
        &mut self,
        o: ValueId,
        store: bool,
        st: super::graph::StateId,
    ) -> (ValueId, ValueId) {
        let op = Op::DenseView { store };
        let view = self.push_state(op, vec![o], Rep::Word, st);
        let len = self.push(Op::DenseLength, vec![o, view], Rep::Int32, Type::INT32);
        (view, len)
    }

    fn site_depth(&self, ic: u32) -> Option<u8> {
        use oxide_js_vm::ic::{head_depth, kind};
        let head = self.src.ic_head(ic);
        match self.src.ic_kind(ic) {
            kind::OWN_DATA => Some(0),
            kind::PROTO_DATA => {
                let d = head_depth(head);
                (1..=4).contains(&d).then_some(d as u8)
            }
            _ => None,
        }
    }

    /// Branches on `ok` (an inline fast path hit): the builder continues in
    /// the hit block; the miss block, built here, runs instruction `pc`'s
    /// bridge (the accumulator and the operands go to the frame first).
    /// [`Builder::join`] ends the hit block; both continue in one block
    /// with the environment from before the split.
    fn split(&mut self, ok: ValueId, pc: usize) -> Split {
        let pcu = pc as u32;
        let hit = self.g.add_block(BlockKind::Normal, pcu);
        let miss = self.g.add_block(BlockKind::Normal, pcu);
        let cont = self.g.add_block(BlockKind::Normal, pcu);
        let edge = |to| Edge {
            to,
            args: Vec::new(),
        };
        self.terminate(Term::Branch {
            cond: ok,
            then: edge(hit),
            else_: edge(miss),
        });
        let env = self.env.clone();
        self.cur = miss;
        self.done = false;
        self.bridge_insn(pc);
        self.terminate(Term::Jump(edge(cont)));
        self.env = env.clone();
        self.cur = hit;
        self.done = false;
        Split { cont, env }
    }

    /// Ends the hit block of `s`: both paths continue in its continuation,
    /// with the environment from before the split (`acc_mem`: the
    /// accumulator is in `Vm::acc` instead, written by both paths).
    fn join(&mut self, s: Split, acc_mem: bool) {
        self.terminate(Term::Jump(Edge {
            to: s.cont,
            args: Vec::new(),
        }));
        self.cur = s.cont;
        self.done = false;
        self.env = s.env;
        if acc_mem {
            self.env.acc = Val::Mem;
        }
    }

    /// The `Insn` bridge of the non-branching instruction `pc` in the
    /// current block (see [`Builder::bridge`]); the environment is updated
    /// for its results.
    fn bridge_insn(&mut self, pc: usize) -> super::graph::StateId {
        let insn = self.src.insns[pc];
        self.flush_all();
        self.materialize_acc();
        let regs = if self.plan.covered[pc] {
            self.plan.exit_regs(pc)
        } else {
            self.plan.reads[pc].clone()
        };
        for r in regs {
            if let Val::V(v) = self.env.regs[r as usize] {
                let b = self.boxed(v);
                self.store(Slot::Reg(r), b);
            }
        }
        let st = self.state(Mode::After, pc as u32, false);
        self.env.acc = Val::Mem;
        let mut wr = Vec::new();
        opt::writes(&insn, &mut wr);
        for w in wr {
            if let Some(v) = self.env.regs.get_mut(w as usize) {
                *v = Val::Mem;
            }
        }
        self.g.push(
            self.cur,
            Op::Insn(pc as u32),
            Vec::new(),
            Rep::Tagged,
            Type::BOT,
            Some(st),
            pc as u32,
        );
        st
    }

    /// The word of register `r` in the frame (an unboxed register must have
    /// been written back; its value in the environment stays unboxed).
    fn slot_word(&mut self, r: u32) -> ValueId {
        if self.unboxed(r) {
            self.push(
                Op::FrameLoad(Slot::Reg(r)),
                Vec::new(),
                Rep::Tagged,
                Type::NUMBER,
            )
        } else {
            self.tagged_reg(r)
        }
    }

    /// The `Call` at `pc` run inline (design-jsir.md §5.3): the operands go
    /// to the frame as for a call; the inlining guards branch to the
    /// callee's body or to the call's bridge; both continue with the result
    /// in the accumulator. A check in the body that fails leaves through an
    /// inlined frame state: the callees' frames are pushed and the
    /// interpreter runs the innermost from there.
    fn inline_call(
        &mut self,
        pc: usize,
        c: &crate::inline::InlineCall,
        callee: u32,
        this: Option<u32>,
        args: u32,
        argc: u32,
    ) -> Result<(), Refusal> {
        let pcu = pc as u32;
        // The guards read the callee and `this` from the frame, the call's
        // bridge everything.
        self.flush_all();
        self.materialize_acc();
        let regs = if self.plan.covered[pc] {
            self.plan.exit_regs(pc)
        } else {
            self.plan.reads[pc].clone()
        };
        for r in regs {
            if let Val::V(v) = self.env.regs[r as usize] {
                let b = self.boxed(v);
                self.store(Slot::Reg(r), b);
            }
        }
        // One guard per callee of the site (several for a polymorphic one,
        // design-jsir.md §5.3), the call as a call when none holds.
        let arms: Vec<&crate::inline::InlineCall> = std::iter::once(c)
            .chain(c.alts.iter().map(|a| &**a))
            .collect();
        let bodies: Vec<BlockId> = arms
            .iter()
            .map(|_| self.g.add_block(BlockKind::Normal, pcu))
            .collect();
        let tests: Vec<BlockId> = arms[1..]
            .iter()
            .map(|_| self.g.add_block(BlockKind::Normal, pcu))
            .collect();
        let generic = self.g.add_block(BlockKind::Normal, pcu);
        let cont = self.g.add_block(BlockKind::Normal, pcu);
        let result = self.g.add_param(cont, Rep::Tagged, Type::ANY);
        let edge = |to, args| Edge { to, args };
        for (i, arm) in arms.iter().enumerate() {
            if i > 0 {
                self.cur = tests[i - 1];
                self.done = false;
            }
            let ok = self.push(
                Op::InlineGuard {
                    callee,
                    this: this.unwrap_or(callee),
                    code_word: arm.code_word,
                    this_object: arm.this_object,
                },
                Vec::new(),
                Rep::Bool,
                Type::BOOL,
            );
            let else_ = tests.get(i).copied().unwrap_or(generic);
            self.terminate(Term::Branch {
                cond: ok,
                then: edge(bodies[i], Vec::new()),
                else_: edge(else_, Vec::new()),
            });
        }
        let env = self.env.clone();
        // The call, as a call.
        self.cur = generic;
        self.done = false;
        let sink = self.sink_arm(generic, pcu, None);
        self.bridge_insn(pc);
        let w = self.push(Op::FrameLoad(Slot::Acc), Vec::new(), Rep::Tagged, Type::ANY);
        self.terminate(Term::Jump(edge(cont, vec![w])));
        for (i, &arm) in arms.iter().enumerate() {
            // The callee's body.
            self.env = env.clone();
            self.cur = bodies[i];
            self.done = false;
            let callee_v = self.tagged_reg(callee);
            let args_v: Vec<ValueId> = (args..args + argc).map(|r| self.slot_word(r)).collect();
            let this_v = match this {
                Some(t) => self.slot_word(t),
                // `new`: the receiver, or the `New`'s bridge.
                None => self.new_receiver(callee_v, generic, pcu, arm.recv.zip(sink)),
            };
            // The caller's part of every state in the body: its registers
            // not in their slots (the unboxed ones; tagged ones were
            // flushed).
            let caller_regs: Vec<(u32, ValueId)> = self
                .plan
                .exit_regs(pc)
                .into_iter()
                .map(|r| (r, self.reg_value(r)))
                .collect();
            let lv = Level {
                c: arm,
                call: pc,
                caller_regs,
                parents: Vec::new(),
                site: (arm.new_site != 0).then_some(arm.new_site),
                chain: vec![(callee_v, args_v.clone())],
                callee_v,
                this_v,
                args_v,
                push: None,
            };
            self.inline_body(&lv, cont)?;
        }
        // After the call.
        self.cur = cont;
        self.done = false;
        self.env = env;
        self.set_acc_word(result);
        Ok(())
    }

    /// The state of an inlined body at callee instruction `p` of level
    /// `lv` with the callee's registers `regs` and accumulator `acc`
    /// (`None`: in the VM's accumulator, after an instruction it ran).
    fn inl_state(
        &mut self,
        lv: &Level<'_>,
        p: usize,
        mode: Mode,
        regs: &[ValueId],
        acc: Option<ValueId>,
    ) -> super::graph::StateId {
        self.inl_state_with(lv, p, mode, regs, acc, 0)
    }

    /// [`Builder::inl_state`] whose deopt reason has the flags `extra` too
    /// (such a state never resumes at an earlier checkpoint, whose reason
    /// lacks them).
    fn inl_state_with(
        &mut self,
        lv: &Level<'_>,
        p: usize,
        mode: Mode,
        regs: &[ValueId],
        acc: Option<ValueId>,
        extra: u32,
    ) -> super::graph::StateId {
        let mut inlined = lv.parents.clone();
        inlined.push(InlinedFrame {
            site: lv.site,
            callee_slot: lv.c.slot,
            pc: p as u32,
            mode,
            acc,
            regs: regs.to_vec(),
            construct: lv.receiver(),
            push: lv.push.clone(),
        });
        let call = lv.call as u32;
        let s = FrameState {
            pc: call,
            mode,
            reason: opt::REASON_INLINE | extra | call,
            acc: None,
            regs: lv.caller_regs.clone(),
            inlined,
            sunk: Vec::new(),
        };
        if mode == Mode::Before
            && extra == 0
            && exit_merge()
            && let Some(id) = self.resumable(&s)
        {
            return id;
        }
        let id = match self.states.get(&s) {
            Some(&id) => id,
            None => {
                let id = self.g.add_state(s.clone());
                self.states.insert(s, id);
                id
            }
        };
        if mode == Mode::Before {
            self.checkpoint = Some((id, self.cur, self.g.block(self.cur).insts.len()));
        }
        id
    }

    /// The checkpoint state ([`Builder::checkpoint`]) if state `s` (a
    /// `Before` state of inlined code) may resume there instead: the same
    /// frames, registers and caller values, the innermost frame at an
    /// earlier pc, the same block, and no operation since then that has an
    /// effect the interpreter could see twice (stores, calls, allocation,
    /// anything that may throw or run JavaScript).
    fn resumable(&self, s: &FrameState) -> Option<super::graph::StateId> {
        let (id, blk, n0) = self.checkpoint?;
        if blk != self.cur {
            return None;
        }
        let c = self.g.state(id);
        let (ci, si) = (c.inlined.last()?, s.inlined.last()?);
        let same = c.pc == s.pc
            && c.mode == Mode::Before
            && c.regs == s.regs
            && c.acc == s.acc
            && c.inlined.len() == s.inlined.len()
            && c.inlined[..c.inlined.len() - 1] == s.inlined[..s.inlined.len() - 1]
            && ci.mode == Mode::Before
            && ci.pc <= si.pc
            && ci.site == si.site
            && ci.callee_slot == si.callee_slot
            && ci.regs == si.regs
            && ci.construct == si.construct
            && ci.push == si.push;
        if !same {
            return None;
        }
        let pure = self.g.block(blk).insts[n0..].iter().all(|&v| {
            let op = self.g.inst(v).op;
            if matches!(
                op,
                Op::Insn(_) | Op::ExecInlined { .. } | Op::CallLazy { .. } | Op::CallWasm { .. }
            ) {
                return false;
            }
            let e = super::effects::of(op, None);
            e.writes & super::effects::loc::HEAP == 0
                && e.flags
                    & (super::effects::flag::THROW
                        | super::effects::flag::ALLOC
                        | super::effects::flag::SAFEPOINT
                        | super::effects::flag::RUNS_JS)
                    == 0
        });
        pure.then_some(id)
    }

    /// Callee instruction `p` of level `lv` run by the VM in the
    /// materialized inlined frames (`Op::ExecInlined`): its result.
    fn inl_exec(&mut self, lv: &Level<'_>, p: usize, regs: &[ValueId], acc: ValueId) -> ValueId {
        let st = self.inl_state(lv, p, Mode::After, regs, None);
        self.g.push(
            self.cur,
            Op::ExecInlined { pc: p as u32 },
            vec![acc],
            Rep::Tagged,
            Type::BOT,
            Some(st),
            lv.call as u32,
        );
        self.push(Op::FrameLoad(Slot::Acc), Vec::new(), Rep::Tagged, Type::ANY)
    }

    /// The `Call` at callee instruction `p` of level `lv` with lazy inlined
    /// frames (`Op::CallLazy`, design-jsir.md §14.25): its result.
    fn inl_lazy(
        &mut self,
        lv: &Level<'_>,
        p: usize,
        regs: &[ValueId],
        acc: ValueId,
        lz: &crate::inline::LazyCall,
    ) -> Result<ValueId, Refusal> {
        let Insn::Call {
            callee,
            this,
            args,
            argc,
        } = lv.c.src.insns[p]
        else {
            return Ok(self.inl_exec(lv, p, regs, acc));
        };
        if let (Some((f, off)), true) = (lz.call_fn, argc > 0) {
            // `f.call(x, ...)` (design-jsir.md §14.26): when the callee is
            // `Function.prototype.call`, a call of `f` with `this` = `x`.
            let call = lv.call as u32;
            let ok = self.push(
                Op::IsBuiltin { f, off },
                vec![regs[callee as usize]],
                Rep::Bool,
                Type::BOOL,
            );
            let fast = self.g.add_block(BlockKind::Normal, call);
            let slow = self.g.add_block(BlockKind::Normal, call);
            let join = self.g.add_block(BlockKind::Normal, call);
            let r = self.g.add_param(join, Rep::Tagged, Type::ANY);
            self.terminate(Term::Branch {
                cond: ok,
                then: Edge {
                    to: fast,
                    args: Vec::new(),
                },
                else_: Edge {
                    to: slow,
                    args: Vec::new(),
                },
            });
            self.cur = slow;
            self.done = false;
            self.sink_arm(slow, call, Some((lv, p, regs, acc)));
            let mut ops = vec![acc, regs[callee as usize], regs[this as usize]];
            ops.extend((args..args + argc).map(|r| regs[r as usize]));
            let x = self.push_lazy(lv, p, regs, ops, argc, lz);
            self.terminate(Term::Jump(Edge {
                to: join,
                args: vec![x],
            }));
            self.cur = fast;
            self.done = false;
            let mut ops = vec![acc, regs[this as usize]];
            ops.extend((args..args + argc).map(|r| regs[r as usize]));
            let fwd: Vec<ValueId> = (args + 1..args + argc).map(|r| regs[r as usize]).collect();
            let y = self.forward(
                lv,
                p,
                regs,
                ops,
                argc - 1,
                lz,
                regs[this as usize],
                regs[args as usize],
                fwd,
            )?;
            self.terminate(Term::Jump(Edge {
                to: join,
                args: vec![y],
            }));
            self.cur = join;
            self.done = false;
            return Ok(r);
        }
        let mut ops = vec![acc, regs[callee as usize], regs[this as usize]];
        ops.extend((args..args + argc).map(|r| regs[r as usize]));
        Ok(self.push_lazy(lv, p, regs, ops, argc, lz))
    }

    /// The call of `f` with `this` and arguments `args_v` that the `apply` or
    /// `call` at callee instruction `p` of level `lv` forwards to: the
    /// functions the snapshot inlined for it (design-jsir.md §14.26) behind
    /// guards on `f`, their frames pushed from these values if they are
    /// left; else (or when no guard holds) the call with lazy frames
    /// (`ops`, `argc` as for [`Builder::push_lazy`]). Its result.
    #[allow(clippy::too_many_arguments)]
    fn forward(
        &mut self,
        lv: &Level<'_>,
        p: usize,
        regs: &[ValueId],
        ops: Vec<ValueId>,
        argc: u32,
        lz: &crate::inline::LazyCall,
        f: ValueId,
        this: ValueId,
        args_v: Vec<ValueId>,
    ) -> Result<ValueId, Refusal> {
        use crate::inline::Via;
        let Some(nc) =
            lv.c.nested_via(p, |v| matches!(v, Via::Apply | Via::CallFn))
        else {
            return Ok(self.push_lazy(lv, p, regs, ops, argc, lz));
        };
        let pcu = lv.call as u32;
        let arms: Vec<&crate::inline::InlineCall> = std::iter::once(nc)
            .chain(nc.alts.iter().map(|a| &**a))
            .collect();
        let bodies: Vec<BlockId> = arms
            .iter()
            .map(|_| self.g.add_block(BlockKind::Normal, pcu))
            .collect();
        let tests: Vec<BlockId> = arms[1..]
            .iter()
            .map(|_| self.g.add_block(BlockKind::Normal, pcu))
            .collect();
        let generic = self.g.add_block(BlockKind::Normal, pcu);
        let cont = self.g.add_block(BlockKind::Normal, pcu);
        let result = self.g.add_param(cont, Rep::Tagged, Type::ANY);
        for (i, arm) in arms.iter().enumerate() {
            if i > 0 {
                self.cur = tests[i - 1];
                self.done = false;
            }
            let ok = self.push(
                Op::InlineGuardV {
                    code_word: arm.code_word,
                    this_object: arm.this_object,
                },
                vec![f, this],
                Rep::Bool,
                Type::BOOL,
            );
            let else_ = tests.get(i).copied().unwrap_or(generic);
            self.terminate(Term::Branch {
                cond: ok,
                then: Edge {
                    to: bodies[i],
                    args: Vec::new(),
                },
                else_: Edge {
                    to: else_,
                    args: Vec::new(),
                },
            });
        }
        self.cur = generic;
        self.done = false;
        let acc = ops[0];
        self.sink_arm(generic, pcu, Some((lv, p, regs, acc)));
        let r = self.push_lazy(lv, p, regs, ops, argc, lz);
        self.terminate(Term::Jump(Edge {
            to: cont,
            args: vec![r],
        }));
        let mut parents = lv.parents.clone();
        parents.push(InlinedFrame {
            site: lv.site,
            callee_slot: lv.c.slot,
            pc: p as u32,
            mode: Mode::Before,
            acc: None,
            regs: regs.to_vec(),
            construct: lv.receiver(),
            push: lv.push.clone(),
        });
        for (i, &arm) in arms.iter().enumerate() {
            self.cur = bodies[i];
            self.done = false;
            let child = Level {
                c: arm,
                call: lv.call,
                caller_regs: lv.caller_regs.clone(),
                parents: parents.clone(),
                site: None,
                callee_v: f,
                this_v: this,
                args_v: args_v.clone(),
                chain: {
                    let mut ch = lv.chain.clone();
                    ch.push((f, args_v.clone()));
                    ch
                },
                push: Some(PushValues {
                    func: f,
                    this,
                    args: args_v.clone(),
                    setter: false,
                }),
            };
            self.inline_body(&child, cont)?;
        }
        self.cur = cont;
        self.done = false;
        Ok(result)
    }

    /// An `Op::CallLazy` call at callee instruction `p` of level `lv` with
    /// operands `ops` (the accumulator, callee, `this` and `argc`
    /// arguments; the inlined frames' values are added): its result.
    fn push_lazy(
        &mut self,
        lv: &Level<'_>,
        p: usize,
        regs: &[ValueId],
        mut ops: Vec<ValueId>,
        argc: u32,
        lz: &crate::inline::LazyCall,
    ) -> ValueId {
        if let Some(w) = lz.wasm
            && let Some(r) = self.push_wasm(lv, p, regs, &ops, argc, lz, w)
        {
            return r;
        }
        let st = self.inl_state(lv, p, Mode::After, regs, None);
        for (f, a) in &lv.chain {
            ops.push(*f);
            ops.extend(a.iter().copied());
        }
        let desc = lz.desc.load(std::sync::atomic::Ordering::Relaxed);
        self.g.push(
            self.cur,
            Op::CallLazy {
                pc: p as u32,
                site: lz.site,
                desc,
                argc,
                kind: super::graph::LAZY_CALL,
                name: 0,
                ways: lz.ways,
            },
            ops,
            Rep::Tagged,
            Type::BOT,
            Some(st),
            lv.call as u32,
        );
        self.push(Op::FrameLoad(Slot::Acc), Vec::new(), Rep::Tagged, Type::ANY)
    }

    /// The call [`Builder::push_lazy`] would make (operands `ops`: the
    /// accumulator, callee, `this` and `argc` arguments) as a direct call of
    /// the WebAssembly function `w` its site called (`Op::CallWasm`): a
    /// guard on the callee's word, each argument a Number (`undefined`
    /// known statically: NaN) converted for its parameter, both
    /// deoptimizing before the call otherwise (`REASON_WASM`: the next
    /// compilation calls through the generic path); the result boxed.
    /// `None` (nothing pushed) when an argument is never a Number.
    #[allow(clippy::too_many_arguments)]
    fn push_wasm(
        &mut self,
        lv: &Level<'_>,
        p: usize,
        regs: &[ValueId],
        ops: &[ValueId],
        argc: u32,
        lz: &crate::inline::LazyCall,
        w: crate::inline::WasmTarget,
    ) -> Option<ValueId> {
        use super::graph::{SIG_I32, sig_param, sig_params, sig_result};
        let np = sig_params(w.sig);
        let arg = |i: usize| (i < argc as usize).then(|| ops[3 + i]);
        let num = Type::NUMBER.join(Type::UNDEFINED);
        for i in 0..np {
            if let Some(a) = arg(i)
                && self.g.inst(a).ty.meet(num) == Type::BOT
            {
                return None;
            }
        }
        let st = self.inl_state_with(lv, p, Mode::Before, regs, Some(ops[0]), opt::REASON_WASM);
        self.push_state(Op::CheckWord(w.word), vec![ops[1]], Rep::Tagged, st);
        let mut xs: Vec<ValueId> = Vec::new();
        for (f, a) in &lv.chain {
            xs.push(*f);
            xs.extend(a.iter().copied());
        }
        for i in 0..np {
            let int = sig_param(w.sig, i) == SIG_I32;
            let a = arg(i);
            let x = match a.map(|a| (a, self.rep(a), self.g.inst(a).ty)) {
                // ToInt32(NaN) is 0.
                None if int => self.c_i32(0),
                None => self.c_f64(f64::NAN),
                Some((_, _, t)) if t.is_subset(Type::UNDEFINED) && int => self.c_i32(0),
                Some((_, _, t)) if t.is_subset(Type::UNDEFINED) => self.c_f64(f64::NAN),
                Some((a, Rep::Int32, _)) if int => a,
                Some((a, Rep::Int32, _)) => {
                    self.push(Op::Int32ToFloat64, vec![a], Rep::Float64, Type::NUMBER)
                }
                Some((a, Rep::Float64, _)) => a,
                Some((a, _, _)) => {
                    let b = self.boxed(a);
                    self.push_state(Op::CheckedUnboxNumber, vec![b], Rep::Float64, st)
                }
            };
            let x = if int && self.rep(x) == Rep::Float64 {
                self.push(Op::TruncateFloat64ToInt32, vec![x], Rep::Int32, Type::INT32)
            } else {
                x
            };
            xs.push(x);
        }
        let after = self.inl_state(lv, p, Mode::After, regs, None);
        let desc = lz.desc.load(std::sync::atomic::Ordering::Relaxed);
        let (rep, ty) = match sig_result(w.sig) {
            SIG_I32 => (Rep::Int32, Type::INT32),
            0 => (Rep::Int32, Type::BOT),
            _ => (Rep::Float64, Type::NUMBER),
        };
        let v = self.g.push(
            self.cur,
            Op::CallWasm {
                pc: p as u32,
                site: w.site,
                desc,
                sig: w.sig,
            },
            xs,
            rep,
            ty,
            Some(after),
            lv.call as u32,
        );
        Some(if sig_result(w.sig) == 0 {
            self.word(L::UNDEFINED)
        } else {
            self.boxed(v)
        })
    }

    /// The `CallApplyArgs` (`f.apply(x, arguments)`) at callee instruction
    /// `p` of level `lv`: when the `apply` it loaded is
    /// `Function.prototype.apply`, a call of `f` with `this` = `x` and the
    /// inlined frame's arguments with lazy inlined frames (`Op::CallLazy`,
    /// design-jsir.md §14.25), through the call site `lz` made for it;
    /// otherwise the VM runs it in the materialized frames. Its result.
    fn inl_apply(
        &mut self,
        lv: &Level<'_>,
        p: usize,
        regs: &[ValueId],
        acc: ValueId,
        lz: &crate::inline::LazyCall,
    ) -> Result<ValueId, Refusal> {
        let (
            Insn::CallApplyArgs {
                callee, this, args, ..
            },
            Some((f, off)),
        ) = (lv.c.src.insns[p], lv.c.apply_fn)
        else {
            return Ok(self.inl_exec(lv, p, regs, acc));
        };
        let call = lv.call as u32;
        let ok = self.push(
            Op::IsBuiltin { f, off },
            vec![regs[callee as usize]],
            Rep::Bool,
            Type::BOOL,
        );
        let fast = self.g.add_block(BlockKind::Normal, call);
        let slow = self.g.add_block(BlockKind::Normal, call);
        let join = self.g.add_block(BlockKind::Normal, call);
        let r = self.g.add_param(join, Rep::Tagged, Type::ANY);
        self.terminate(Term::Branch {
            cond: ok,
            then: Edge {
                to: fast,
                args: Vec::new(),
            },
            else_: Edge {
                to: slow,
                args: Vec::new(),
            },
        });
        self.cur = slow;
        self.done = false;
        self.sink_arm(slow, call, Some((lv, p, regs, acc)));
        let x = self.inl_exec(lv, p, regs, acc);
        self.terminate(Term::Jump(Edge {
            to: join,
            args: vec![x],
        }));
        self.cur = fast;
        self.done = false;
        // `apply`'s `this` is the function called, its first argument the
        // call's `this`.
        let mut ops = vec![acc, regs[this as usize], regs[args as usize]];
        ops.extend(lv.args_v.iter().copied());
        let argc = lv.args_v.len() as u32;
        let y = self.forward(
            lv,
            p,
            regs,
            ops,
            argc,
            lz,
            regs[this as usize],
            regs[args as usize],
            lv.args_v.clone(),
        )?;
        self.terminate(Term::Jump(Edge {
            to: join,
            args: vec![y],
        }));
        self.cur = join;
        self.done = false;
        Ok(r)
    }

    /// The `GetNamed` / `SetNamed` at callee instruction `p` of level `lv`
    /// whose site holds an accessor, run with lazy inlined frames
    /// (`Op::CallLazy` of kind `LAZY_GET` / `LAZY_SET`, design-jsir.md
    /// §14.25): the accumulator after it.
    fn inl_accessor(
        &mut self,
        lv: &Level<'_>,
        p: usize,
        regs: &[ValueId],
        acc: ValueId,
        lz: &crate::inline::LazyCall,
    ) -> ValueId {
        let (obj, kind, name) = match lv.c.src.insns[p] {
            Insn::GetNamed { obj, name, .. } => (
                obj,
                super::graph::LAZY_GET,
                lv.c.pool + i64::from(name) * L::SIZE as i64,
            ),
            Insn::SetNamed { obj, name, .. } => (
                obj,
                if lv.c.src.strict {
                    super::graph::LAZY_SET_STRICT
                } else {
                    super::graph::LAZY_SET
                },
                lv.c.pool + i64::from(name) * L::SIZE as i64,
            ),
            _ => return self.inl_exec(lv, p, regs, acc),
        };
        let st = self.inl_state(lv, p, Mode::After, regs, None);
        let o = regs[obj as usize];
        let mut ops = vec![acc, o, o];
        for (f, a) in &lv.chain {
            ops.push(*f);
            ops.extend(a.iter().copied());
        }
        let desc = lz.desc.load(std::sync::atomic::Ordering::Relaxed);
        self.g.push(
            self.cur,
            Op::CallLazy {
                pc: p as u32,
                site: lz.site,
                desc,
                argc: 0,
                kind,
                name,
                ways: 0,
            },
            ops,
            Rep::Tagged,
            Type::BOT,
            Some(st),
            lv.call as u32,
        );
        if kind != super::graph::LAZY_GET {
            // A store leaves the accumulator as it was (on the VM's path
            // too: the materialized frame's accumulator is `acc`).
            acc
        } else {
            self.push(Op::FrameLoad(Slot::Acc), Vec::new(), Rep::Tagged, Type::ANY)
        }
    }

    /// The `GetNamed` / `SetNamed` at callee instruction `p` of level `lv`
    /// whose site resolves to a prototype accessor, with the accessor's
    /// body inline (design-jsir.md §14.26): the function the holder has is
    /// read at run time (`Op::AccessorFn`) and guarded by its code; the
    /// body runs with `this` = the receiver (and the stored value as its
    /// argument), its frame pushed from these values if it is left. When
    /// the guard fails, the accessor runs with lazy frames (or the VM runs
    /// the instruction). The accumulator after it: the getter's result, or
    /// the stored value.
    fn inl_accessor_body(
        &mut self,
        lv: &Level<'_>,
        p: usize,
        regs: &[ValueId],
        acc: ValueId,
        nc: &crate::inline::InlineCall,
    ) -> Result<ValueId, Refusal> {
        let (obj, setter) = match lv.c.src.insns[p] {
            Insn::GetNamed { obj, .. } => (obj, false),
            Insn::SetNamed { obj, .. } => (obj, true),
            _ => return Err("not an accessor site".into()),
        };
        let (site, depth) = match nc.via {
            crate::inline::Via::Getter { site, depth }
            | crate::inline::Via::Setter { site, depth } => (site, depth),
            _ => return Err("not an accessor".into()),
        };
        let pcu = lv.call as u32;
        let recv = regs[obj as usize];
        let f = self.push(
            Op::AccessorFn {
                site,
                depth,
                setter,
            },
            vec![recv],
            Rep::Tagged,
            Type::ANY,
        );
        let body = self.g.add_block(BlockKind::Normal, pcu);
        let generic = self.g.add_block(BlockKind::Normal, pcu);
        let cont = self.g.add_block(BlockKind::Normal, pcu);
        let result = self.g.add_param(cont, Rep::Tagged, Type::ANY);
        let ok = self.push(
            Op::InlineGuardV {
                code_word: nc.code_word,
                this_object: nc.this_object,
            },
            vec![f, recv],
            Rep::Bool,
            Type::BOOL,
        );
        self.terminate(Term::Branch {
            cond: ok,
            then: Edge {
                to: body,
                args: Vec::new(),
            },
            else_: Edge {
                to: generic,
                args: Vec::new(),
            },
        });
        self.cur = generic;
        self.done = false;
        let r = match lv.c.lazy_at(p) {
            Some(lz) => self.inl_accessor(lv, p, regs, acc, lz),
            None => self.inl_exec(lv, p, regs, acc),
        };
        self.terminate(Term::Jump(Edge {
            to: cont,
            args: vec![r],
        }));
        let mut parents = lv.parents.clone();
        parents.push(InlinedFrame {
            site: lv.site,
            callee_slot: lv.c.slot,
            pc: p as u32,
            mode: Mode::Before,
            acc: None,
            regs: regs.to_vec(),
            construct: lv.receiver(),
            push: lv.push.clone(),
        });
        let args_v = if setter { vec![acc] } else { Vec::new() };
        self.cur = body;
        self.done = false;
        let child = Level {
            c: nc,
            call: lv.call,
            caller_regs: lv.caller_regs.clone(),
            parents,
            site: None,
            callee_v: f,
            this_v: recv,
            args_v: args_v.clone(),
            chain: {
                let mut ch = lv.chain.clone();
                ch.push((f, args_v.clone()));
                ch
            },
            push: Some(PushValues {
                func: f,
                this: recv,
                args: args_v,
                setter,
            }),
        };
        self.inline_body(&child, cont)?;
        self.cur = cont;
        self.done = false;
        Ok(if setter { acc } else { result })
    }

    /// Records block `arm` (the current block, still empty: the slow path
    /// of an inline guard or fast path of the call at `pcu`) as one escape
    /// analysis may replace by a deopt (design-jsir.md §5.4,
    /// [`super::graph::SlowArm`]), with the state that re-runs the
    /// instruction: the compiled function's call (`inl`: `None`) or callee
    /// instruction `p` of level `lv` with registers `regs` and accumulator
    /// `acc`. The state, or `None` when the call's slow paths deopted that
    /// way before (`REASON_SINK`) or escape analysis is off.
    fn sink_arm(
        &mut self,
        arm: BlockId,
        pcu: u32,
        inl: Option<(&Level<'_>, usize, &[ValueId], ValueId)>,
    ) -> Option<super::graph::StateId> {
        if !super::passes::escape::enabled()
            || self.plan.no_sink.get(pcu as usize).copied().unwrap_or(true)
        {
            return None;
        }
        let reason = opt::REASON_SINK | pcu;
        let st = match inl {
            None => self.state(Mode::Before, reason, true),
            Some((lv, p, regs, acc)) => {
                let mut inlined = lv.parents.clone();
                inlined.push(InlinedFrame {
                    site: lv.site,
                    callee_slot: lv.c.slot,
                    pc: p as u32,
                    mode: Mode::Before,
                    acc: Some(acc),
                    regs: regs.to_vec(),
                    construct: lv.receiver(),
                    push: lv.push.clone(),
                });
                self.g.add_state(FrameState {
                    pc: lv.call as u32,
                    mode: Mode::Before,
                    reason,
                    acc: None,
                    regs: lv.caller_regs.clone(),
                    inlined,
                    sunk: Vec::new(),
                })
            }
        };
        self.g
            .slow_arms
            .push(super::graph::SlowArm { arm, state: st });
        Some(st)
    }

    /// The receiver of a `new` run inline of constructor `f` (proven by
    /// the inlining guard), created in the current block (`Op::NewThis`);
    /// if that fails, the `new` runs as `generic` does. Continues in a new
    /// block.
    /// `recv`: the receiver's prototype and shape as the snapshot saw them,
    /// and the state `generic` deopts with if escape analysis replaces it
    /// ([`Builder::sink_arm`]).
    fn new_receiver(
        &mut self,
        f: ValueId,
        generic: BlockId,
        pcu: u32,
        recv: Option<((u64, u32), super::graph::StateId)>,
    ) -> ValueId {
        let t = self.push(Op::NewThis, vec![f], Rep::Tagged, Type::ANY);
        if let Some(((proto, shape), st)) = recv {
            self.g.receivers.insert(t, (proto, shape, st));
        }
        let ok = self.push(Op::IsNotHole, vec![t], Rep::Bool, Type::BOOL);
        let go = self.g.add_block(BlockKind::Normal, pcu);
        self.terminate(Term::Branch {
            cond: ok,
            then: Edge {
                to: go,
                args: Vec::new(),
            },
            else_: Edge {
                to: generic,
                args: Vec::new(),
            },
        });
        self.cur = go;
        self.done = false;
        t
    }

    /// The result of a value operation of callee instruction `p` of level
    /// `lv` that gives word `w` or the hole for a miss: `w`, or on a miss
    /// the instruction run by the VM ([`Builder::inl_exec`]).
    fn inl_fast(
        &mut self,
        lv: &Level<'_>,
        p: usize,
        regs: &[ValueId],
        acc: ValueId,
        w: ValueId,
    ) -> ValueId {
        let call = lv.call as u32;
        let ok = self.push(Op::IsNotHole, vec![w], Rep::Bool, Type::BOOL);
        let hit = self.g.add_block(BlockKind::Normal, call);
        let miss = self.g.add_block(BlockKind::Normal, call);
        let join = self.g.add_block(BlockKind::Normal, call);
        let r = self.g.add_param(join, Rep::Tagged, Type::ANY);
        let edge = |to, args| Edge { to, args };
        self.terminate(Term::Branch {
            cond: ok,
            then: edge(hit, Vec::new()),
            else_: edge(miss, Vec::new()),
        });
        self.cur = miss;
        self.done = false;
        let x = self.inl_miss(lv, p, regs, acc);
        self.terminate(Term::Jump(edge(join, vec![x])));
        self.cur = hit;
        self.done = false;
        self.terminate(Term::Jump(edge(join, vec![w])));
        self.cur = join;
        self.done = false;
        r
    }

    /// The miss path of a value operation of callee instruction `p`: a
    /// `GetNamed` with lazy frames (`[[Get]]` with the frames described,
    /// [`Builder::inl_accessor`]) when the snapshot gave it a descriptor,
    /// else the instruction run by the VM ([`Builder::inl_exec`]).
    fn inl_miss(&mut self, lv: &Level<'_>, p: usize, regs: &[ValueId], acc: ValueId) -> ValueId {
        match lv.c.lazy_at(p) {
            Some(lz) if matches!(lv.c.src.insns[p], Insn::GetNamed { .. }) => {
                self.inl_accessor(lv, p, regs, acc, lz)
            }
            _ => self.inl_exec(lv, p, regs, acc),
        }
    }

    /// Callee instruction `p` of level `lv` run by the VM unless `ok` (a
    /// value operation that did the instruction's work; the instruction
    /// leaves the accumulator as it is).
    fn inl_unless(
        &mut self,
        lv: &Level<'_>,
        p: usize,
        regs: &[ValueId],
        acc: ValueId,
        ok: ValueId,
    ) -> BlockId {
        let call = lv.call as u32;
        let miss = self.g.add_block(BlockKind::Normal, call);
        let join = self.g.add_block(BlockKind::Normal, call);
        let edge = |to| Edge {
            to,
            args: Vec::new(),
        };
        self.terminate(Term::Branch {
            cond: ok,
            then: edge(join),
            else_: edge(miss),
        });
        self.cur = miss;
        self.done = false;
        self.inl_exec(lv, p, regs, acc);
        self.terminate(Term::Jump(edge(join)));
        self.cur = join;
        self.done = false;
        miss
    }

    /// The truth of word `w` without a deopt (`ToBoolean` of the VM's
    /// accumulator, which an inlined body may use: the call it runs in
    /// overwrites it).
    fn inl_truth(&mut self, w: ValueId) -> ValueId {
        self.store(Slot::Acc, w);
        self.push(Op::TruthyAcc, Vec::new(), Rep::Bool, Type::BOOL)
    }

    /// The `Call` at callee instruction `p` of level `lv`: the call's
    /// callee inlined in turn behind its guard (`CheckFunction`, with the
    /// call run by the VM when it fails), or run by the VM. Its result.
    fn inl_call(
        &mut self,
        lv: &Level<'_>,
        p: usize,
        regs: &[ValueId],
        acc: ValueId,
    ) -> Result<ValueId, Refusal> {
        let (callee, this, args, argc) = match lv.c.src.insns[p] {
            Insn::Call {
                callee,
                this,
                args,
                argc,
            } => (callee, Some(this), args, argc),
            // `new` (`ConstructKnown`, design-jsir.md §14.24).
            Insn::New { callee, args, argc } => (callee, None, args, argc),
            _ => return Err("not a call".into()),
        };
        if let Some((op, f, off)) = lv.c.math_at(p) {
            // A `Math` built-in proven by identity, on Numbers (deopts
            // otherwise, as the compiled function's own `Math` calls).
            let st = self.inl_state(lv, p, Mode::Before, regs, Some(acc));
            let mut xs = vec![regs[callee as usize]];
            for r in args..args + argc {
                let x = self.push_state(
                    Op::CheckedUnboxNumber,
                    vec![regs[r as usize]],
                    Rep::Float64,
                    st,
                );
                xs.push(x);
            }
            let v = self.push_state(Op::MathCallV { op, f, off }, xs, Rep::Float64, st);
            return Ok(self.boxed(v));
        }
        let Some((site, nc)) =
            lv.c.nested_at(p)
                .filter(|n| n.1.via == crate::inline::Via::Call)
        else {
            if let Some(lz) = lv.c.lazy_at(p) {
                return self.inl_lazy(lv, p, regs, acc, lz);
            }
            return Ok(self.inl_exec(lv, p, regs, acc));
        };
        let pcu = lv.call as u32;
        let callee_w = regs[callee as usize];
        let this_w = this.map_or(callee_w, |t| regs[t as usize]);
        // One guard per callee (several for a polymorphic site), the call
        // with lazy frames (or by the VM) when none holds.
        let arms: Vec<&crate::inline::InlineCall> = std::iter::once(nc)
            .chain(nc.alts.iter().map(|a| &**a))
            .collect();
        let bodies: Vec<BlockId> = arms
            .iter()
            .map(|_| self.g.add_block(BlockKind::Normal, pcu))
            .collect();
        let tests: Vec<BlockId> = arms[1..]
            .iter()
            .map(|_| self.g.add_block(BlockKind::Normal, pcu))
            .collect();
        let generic = self.g.add_block(BlockKind::Normal, pcu);
        let cont = self.g.add_block(BlockKind::Normal, pcu);
        let result = self.g.add_param(cont, Rep::Tagged, Type::ANY);
        let edge = |to, args| Edge { to, args };
        for (i, arm) in arms.iter().enumerate() {
            if i > 0 {
                self.cur = tests[i - 1];
                self.done = false;
            }
            let ok = self.push(
                Op::InlineGuardV {
                    code_word: arm.code_word,
                    this_object: arm.this_object,
                },
                vec![callee_w, this_w],
                Rep::Bool,
                Type::BOOL,
            );
            let else_ = tests.get(i).copied().unwrap_or(generic);
            self.terminate(Term::Branch {
                cond: ok,
                then: edge(bodies[i], Vec::new()),
                else_: edge(else_, Vec::new()),
            });
        }
        self.cur = generic;
        self.done = false;
        let sink = self.sink_arm(generic, pcu, Some((lv, p, regs, acc)));
        let r = match lv.c.lazy_at(p) {
            Some(lz) if this.is_some() => self.inl_lazy(lv, p, regs, acc, lz)?,
            _ => self.inl_exec(lv, p, regs, acc),
        };
        self.terminate(Term::Jump(edge(cont, vec![r])));
        let mut parents = lv.parents.clone();
        parents.push(InlinedFrame {
            site: lv.site,
            callee_slot: lv.c.slot,
            pc: p as u32,
            mode: Mode::Before,
            acc: None,
            regs: regs.to_vec(),
            construct: lv.receiver(),
            push: lv.push.clone(),
        });
        let args_v: Vec<ValueId> = (args..args + argc).map(|r| regs[r as usize]).collect();
        for (i, &arm) in arms.iter().enumerate() {
            self.cur = bodies[i];
            self.done = false;
            let this_v = match this {
                Some(t) => regs[t as usize],
                None => self.new_receiver(callee_w, generic, pcu, arm.recv.zip(sink)),
            };
            let child = Level {
                c: arm,
                call: lv.call,
                caller_regs: lv.caller_regs.clone(),
                parents: parents.clone(),
                site: Some(site),
                callee_v: callee_w,
                this_v,
                args_v: args_v.clone(),
                chain: {
                    let mut ch = lv.chain.clone();
                    ch.push((callee_w, args_v.clone()));
                    ch
                },
                push: None,
            };
            self.inline_body(&child, cont)?;
        }
        self.cur = cont;
        self.done = false;
        Ok(result)
    }

    /// Builds the body of inlined callee `lv.c` ending in jumps to `cont`
    /// with the result. Callee registers and the callee's accumulator are
    /// tagged SSA values; joins (forward jump targets) take them all as
    /// parameters. Each instruction follows `crate::inline::rule`, which
    /// the snapshot's [`crate::inline::classify`] checked.
    fn inline_body(&mut self, lv: &Level<'_>, cont: BlockId) -> Result<(), Refusal> {
        use crate::inline::Rule;
        let c = lv.c;
        let s = &c.src;
        let n = s.insns.len();
        let nr = s.num_regs as usize;
        let call = lv.call as u32;
        let mut target = vec![false; n + 1];
        for (p, insn) in s.insns.iter().enumerate() {
            if let Some(t) = crate::codegen::target(insn) {
                target[t as usize] = true;
                target[p + 1] = true;
            }
        }
        // Join blocks: every callee register and the accumulator.
        let mut joins: Vec<Option<BlockId>> = vec![None; n + 1];
        for (p, &t) in target.iter().enumerate() {
            if t {
                let b = self.g.add_block(BlockKind::Normal, call);
                for _ in 0..=nr {
                    self.g.add_param(b, Rep::Tagged, Type::ANY);
                }
                joins[p] = Some(b);
            }
        }
        let undef = self.word(L::UNDEFINED);
        let mut regs = vec![undef; nr];
        let mut acc = undef;
        let jump_args = |regs: &[ValueId], acc: ValueId| {
            let mut a = regs.to_vec();
            a.push(acc);
            a
        };
        for p in 0..=n {
            if let Some(j) = joins[p] {
                if !self.done {
                    let a = jump_args(&regs, acc);
                    self.terminate(Term::Jump(Edge { to: j, args: a }));
                }
                self.cur = j;
                self.done = false;
                let ps = self.g.block(j).params.clone();
                regs.copy_from_slice(&ps[..nr]);
                acc = ps[nr];
            } else if self.done {
                continue;
            }
            if p == n {
                let r = if c.new_site != 0 { lv.this_v } else { undef };
                self.terminate(Term::Jump(Edge {
                    to: cont,
                    args: vec![r],
                }));
                break;
            }
            match crate::inline::rule(s, p, c.soft, c.leaf) {
                Rule::Refuse(why) => return Err(format!("not inlinable: {why}")),
                Rule::Generic => {
                    if let Some((_, nc)) = c.nested_at(p)
                        && matches!(
                            nc.via,
                            crate::inline::Via::Getter { .. } | crate::inline::Via::Setter { .. }
                        )
                    {
                        acc = self.inl_accessor_body(lv, p, &regs, acc, nc)?;
                        continue;
                    }
                    acc = match c.lazy_at(p) {
                        // An accessor site: the accessor runs with lazy frames.
                        Some(lz) if matches!(s.insns[p], Insn::CallApplyArgs { .. }) => {
                            self.inl_apply(lv, p, &regs, acc, lz)?
                        }
                        Some(lz) => self.inl_accessor(lv, p, &regs, acc, lz),
                        None => self.inl_exec(lv, p, &regs, acc),
                    };
                    continue;
                }
                Rule::Throw => {
                    let st = self.inl_state(lv, p, Mode::Before, &regs, Some(acc));
                    self.terminate(Term::Leave(st));
                    continue;
                }
                Rule::Call => {
                    acc = self.inl_call(lv, p, &regs, acc)?;
                    continue;
                }
                Rule::Native => {}
            }
            let num = |b: &mut Self, w: ValueId, st: super::graph::StateId| {
                b.push_state(Op::CheckedUnboxNumber, vec![w], Rep::Float64, st)
            };
            let insn = s.insns[p];
            match insn {
                Insn::LdaNewTarget if c.new_site != 0 => acc = lv.callee_v,
                Insn::LdaUndefined | Insn::LdaNewTarget => acc = self.word(L::UNDEFINED),
                Insn::LdaNull => acc = self.word(L::NULL),
                Insn::LdaHole => acc = self.word(L::EMPTY),
                Insn::LdaTrue => acc = self.word(RawValue::Bool(true).bits()),
                Insn::LdaFalse => acc = self.word(RawValue::Bool(false).bits()),
                Insn::LdaInt(i) => {
                    let v = self.c_i32(i);
                    acc = self.boxed(v);
                }
                Insn::LdaArgc => {
                    let v = self.c_i32(lv.args_v.len() as i32);
                    acc = self.boxed(v);
                }
                Insn::LdaConst(k) => match s.consts.get(k as usize) {
                    Some(&ConstKind::Number(x)) => {
                        let v = self.c_f64(x);
                        acc = self.boxed(v);
                    }
                    _ => {
                        let at = c.pool + i64::from(k) * L::SIZE as i64;
                        acc = self.push(Op::PoolWord(at), Vec::new(), Rep::Tagged, Type::ANY);
                    }
                },
                Insn::LdaThisArg => acc = lv.this_v,
                Insn::LdaFunc => acc = lv.callee_v,
                Insn::LdaArg(i) => acc = lv.args_v.get(i as usize).copied().unwrap_or(undef),
                Insn::Ldar(r) => acc = regs[r as usize],
                Insn::Star(r) => regs[r as usize] = acc,
                Insn::Mov { src, dst } => regs[dst as usize] = regs[src as usize],
                Insn::Nop => {}
                Insn::GetNamed { obj, ic, .. } => {
                    let o = regs[obj as usize];
                    let own = s.own_data_cases(ic);
                    if !c.soft && (1..=4).contains(&own.len()) {
                        let st = self.inl_state(lv, p, Mode::Before, &regs, Some(acc));
                        acc = self.load_field_in(s, o, ic, st);
                    } else if !c.soft && s.proto_chain(ic).is_some() {
                        let st = self.inl_state(lv, p, Mode::Before, &regs, Some(acc));
                        acc = self.load_proto_in(s, o, ic, st);
                    } else if let (Some(site), Some(depth)) = (s.ic_addr(ic), site_depth_in(s, ic))
                    {
                        // The site read at run time; the VM on a miss.
                        let w = self.push(
                            Op::LoadNamedSiteOrHole { site, depth },
                            vec![o],
                            Rep::Tagged,
                            Type::ANY,
                        );
                        let ok = self.push(Op::IsNotHole, vec![w], Rep::Bool, Type::BOOL);
                        let hit = self.g.add_block(BlockKind::Normal, call);
                        let miss = self.g.add_block(BlockKind::Normal, call);
                        let join = self.g.add_block(BlockKind::Normal, call);
                        let r = self.g.add_param(join, Rep::Tagged, Type::ANY);
                        self.terminate(Term::Branch {
                            cond: ok,
                            then: Edge {
                                to: hit,
                                args: Vec::new(),
                            },
                            else_: Edge {
                                to: miss,
                                args: Vec::new(),
                            },
                        });
                        self.cur = miss;
                        self.done = false;
                        let x = self.inl_miss(lv, p, &regs, acc);
                        self.terminate(Term::Jump(Edge {
                            to: join,
                            args: vec![x],
                        }));
                        self.cur = hit;
                        self.done = false;
                        self.terminate(Term::Jump(Edge {
                            to: join,
                            args: vec![w],
                        }));
                        self.cur = join;
                        self.done = false;
                        acc = r;
                    } else if let (Some(site), false, true) =
                        (s.ic_addr(ic), c.leaf, crate::inline::value_ops())
                    {
                        // Any other site: its fast path through the VM's
                        // helpers, then the megamorphic cache, then the VM.
                        let Insn::GetNamed { name, .. } = insn else {
                            unreachable!("a GetNamed")
                        };
                        let na = c.pool + i64::from(name) * L::SIZE as i64;
                        let w = self.push(
                            Op::NamedGetV { site, name: na },
                            vec![o],
                            Rep::Tagged,
                            Type::ANY,
                        );
                        acc = self.inl_fast(lv, p, &regs, acc, w);
                    } else {
                        acc = self.inl_exec(lv, p, &regs, acc);
                    }
                }
                Insn::SetNamed { obj, ic, .. } if c.soft || s.own_data_cases(ic).len() != 1 => {
                    // A site the field store does not take (the rule
                    // admits it with value operations): the site's fast
                    // path (an own data property or a cached transition),
                    // the VM on a miss.
                    let site = s.ic_addr(ic).ok_or("inlined site out of range")?;
                    let ok = self.push(
                        Op::NamedSetV { site },
                        vec![regs[obj as usize], acc],
                        Rep::Bool,
                        Type::BOOL,
                    );
                    if let Some(ss) = s.store_site(ic) {
                        self.g.store_sites.insert(ok, ss);
                    }
                    let miss = match c.lazy_at(p) {
                        // A miss stores by name with lazy frames (design-
                        // jsir.md §14.26) rather than materializing them.
                        Some(lz) => {
                            let miss = self.g.add_block(BlockKind::Normal, call);
                            let join = self.g.add_block(BlockKind::Normal, call);
                            self.terminate(Term::Branch {
                                cond: ok,
                                then: Edge {
                                    to: join,
                                    args: Vec::new(),
                                },
                                else_: Edge {
                                    to: miss,
                                    args: Vec::new(),
                                },
                            });
                            self.cur = miss;
                            self.done = false;
                            self.inl_accessor(lv, p, &regs, acc, lz);
                            self.terminate(Term::Jump(Edge {
                                to: join,
                                args: Vec::new(),
                            }));
                            self.cur = join;
                            self.done = false;
                            miss
                        }
                        None => self.inl_unless(lv, p, &regs, acc, ok),
                    };
                    let cur = self.cur;
                    self.cur = miss;
                    self.sink_arm(miss, call, Some((lv, p, &regs, acc)));
                    self.cur = cur;
                }
                Insn::SetNamed { obj, ic, .. } => {
                    // One own data shape (the rule): checked shape, then the
                    // store with the write barrier.
                    let o = regs[obj as usize];
                    let st = self.inl_state(lv, p, Mode::Before, &regs, Some(acc));
                    let cases = s.own_data_cases(ic);
                    let slot = cases[0].1 as u32;
                    let set = self.g.add_shape_set(cases);
                    let lay = self.g.set_layouts(set).is_some();
                    let kinds = recv_kinds_in(s, ic);
                    self.push_state(Op::CheckShape { set, kinds, lay }, vec![o], Rep::Tagged, st);
                    self.push_state(Op::StoreField { slot }, vec![o, acc], Rep::Tagged, st);
                }
                Insn::LdaGlobal { ic, .. } => {
                    let site_addr = s.ic_addr(ic).ok_or("inlined site out of range")?;
                    let stv = self.inl_state(lv, p, Mode::Before, &regs, Some(acc));
                    let k = s.ic_kind(ic);
                    acc = self.push_state(
                        Op::LoadGlobalSite {
                            site: site_addr,
                            kind: k,
                        },
                        Vec::new(),
                        Rep::Tagged,
                        stv,
                    );
                }
                Insn::Binary { op, lhs } | Insn::BinaryReg { op, lhs, .. }
                    if !crate::inline::binary_native(s, p, op, c.leaf) =>
                {
                    // Equality of words (the rule admits nothing else here).
                    let r = match insn {
                        Insn::BinaryReg { rhs, .. } => regs[rhs as usize],
                        _ => acc,
                    };
                    let w = self.push(
                        Op::EqWords { op },
                        vec![regs[lhs as usize], r],
                        Rep::Tagged,
                        Type::ANY,
                    );
                    acc = self.inl_fast(lv, p, &regs, acc, w);
                }
                Insn::GetKeyed { obj, ic } => {
                    let site = s.keyed_addr(ic).unwrap_or(0);
                    let typed = super::inline_typed_loads()
                        && s.may_see(p, oxide_js_bytecode::code::JitInfo::SEEN_TYPED_ARRAY);
                    let w = self.push(
                        Op::LoadElementV { site, typed },
                        vec![regs[obj as usize], acc],
                        Rep::Tagged,
                        Type::ANY,
                    );
                    acc = self.inl_fast(lv, p, &regs, acc, w);
                }
                Insn::SetKeyed { obj, key } => {
                    let ok = self.push(
                        Op::StoreElementV,
                        vec![regs[obj as usize], regs[key as usize], acc],
                        Rep::Bool,
                        Type::BOOL,
                    );
                    self.inl_unless(lv, p, &regs, acc, ok);
                }
                Insn::LdaEnv { depth, slot } => {
                    acc = self.push(
                        Op::EnvLoad { depth, slot },
                        vec![lv.callee_v],
                        Rep::Tagged,
                        Type::ANY,
                    );
                }
                Insn::StaEnv { depth, slot } => {
                    self.push(
                        Op::EnvStore { depth, slot },
                        vec![lv.callee_v, acc],
                        Rep::Tagged,
                        Type::BOT,
                    );
                }
                Insn::CreateClosure(k) => {
                    let w = self.push(
                        Op::ClosureV { c: k },
                        vec![lv.callee_v],
                        Rep::Tagged,
                        Type::ANY,
                    );
                    acc = self.inl_fast(lv, p, &regs, acc, w);
                }
                Insn::InitFields { func } => {
                    // A class without instance elements: nothing to do;
                    // else the VM runs the initializers.
                    let ok = self.push(
                        Op::NoFields,
                        vec![regs[func as usize]],
                        Rep::Bool,
                        Type::BOOL,
                    );
                    let miss = self.inl_unless(lv, p, &regs, acc, ok);
                    let cur = self.cur;
                    self.cur = miss;
                    self.sink_arm(miss, call, Some((lv, p, &regs, acc)));
                    self.cur = cur;
                }
                Insn::ThrowIfHole(_) => {
                    // The VM throws the `ReferenceError` (a hole is never
                    // the instruction's result).
                    let ok = self.push(Op::IsNotHole, vec![acc], Rep::Bool, Type::BOOL);
                    self.inl_unless(lv, p, &regs, acc, ok);
                }
                Insn::RequireObjectCoercible => {
                    // The VM throws the TypeError on `undefined` or `null`.
                    let bad = self.push(Op::IsNullish, vec![acc], Rep::Bool, Type::BOOL);
                    let ok = self.push(Op::BoolNot, vec![bad], Rep::Bool, Type::BOOL);
                    self.inl_unless(lv, p, &regs, acc, ok);
                }
                Insn::Binary { op, .. }
                | Insn::BinaryReg { op, .. }
                | Insn::BinaryInt { op, .. } => {
                    let stv = self.inl_state(lv, p, Mode::Before, &regs, Some(acc));
                    let (l, r) = match insn {
                        Insn::Binary { lhs, .. } => (regs[lhs as usize], Ok(acc)),
                        Insn::BinaryReg { lhs, rhs, .. } => {
                            (regs[lhs as usize], Ok(regs[rhs as usize]))
                        }
                        Insn::BinaryInt { lhs, imm, .. } => (regs[lhs as usize], Err(imm)),
                        _ => unreachable!("a binary instruction"),
                    };
                    let x = num(self, l, stv);
                    let y = match r {
                        Ok(w) => num(self, w, stv),
                        Err(i) => self.c_f64(f64::from(i)),
                    };
                    acc = self.inline_binary(op, x, y)?;
                }
                Insn::Unary(UnOp::Not) => {
                    let t = self.inl_truth(acc);
                    let n = self.push(Op::BoolNot, vec![t], Rep::Bool, Type::BOOL);
                    acc = self.boxed(n);
                }
                Insn::Unary(op @ (UnOp::Inc | UnOp::Dec | UnOp::Neg)) => {
                    let stv = self.inl_state(lv, p, Mode::Before, &regs, Some(acc));
                    let x = num(self, acc, stv);
                    let r = if op == UnOp::Neg {
                        self.push(Op::Float64Neg, vec![x], Rep::Float64, Type::NUMBER)
                    } else {
                        let one = self.c_f64(if op == UnOp::Inc { 1.0 } else { -1.0 });
                        self.push(
                            Op::Float64Arith(Arith::Add),
                            vec![x, one],
                            Rep::Float64,
                            Type::NUMBER,
                        )
                    };
                    acc = self.boxed(r);
                }
                Insn::Jump(t) => {
                    let j = joins[t as usize].ok_or("inlined jump without a block")?;
                    let a = jump_args(&regs, acc);
                    self.terminate(Term::Jump(Edge { to: j, args: a }));
                }
                Insn::JumpIfTrue(t)
                | Insn::JumpIfFalse(t)
                | Insn::JumpIfNullish(t)
                | Insn::JumpIfNotNullish(t)
                | Insn::JumpIfUndefined(t)
                | Insn::JumpIfNotUndefined(t) => {
                    let cnd = match insn {
                        Insn::JumpIfTrue(_) | Insn::JumpIfFalse(_) => self.inl_truth(acc),
                        Insn::JumpIfNullish(_) | Insn::JumpIfNotNullish(_) => {
                            self.push(Op::IsNullish, vec![acc], Rep::Bool, Type::BOOL)
                        }
                        _ => self.push(Op::IsUndefined, vec![acc], Rep::Bool, Type::BOOL),
                    };
                    let taken = matches!(
                        insn,
                        Insn::JumpIfTrue(_) | Insn::JumpIfNullish(_) | Insn::JumpIfUndefined(_)
                    );
                    let j = joins[t as usize].ok_or("inlined jump without a block")?;
                    let next = joins[p + 1].ok_or("inlined branch without a next block")?;
                    let a = jump_args(&regs, acc);
                    let (yes, no) = if taken { (j, next) } else { (next, j) };
                    self.terminate(Term::Branch {
                        cond: cnd,
                        then: Edge {
                            to: yes,
                            args: a.clone(),
                        },
                        else_: Edge { to: no, args: a },
                    });
                }
                Insn::Return if c.new_site != 0 => {
                    // `new`: the returned object, else the receiver.
                    let obj = self.push(Op::IsObject, vec![acc], Rep::Bool, Type::BOOL);
                    let (yes, no) = (
                        self.g.add_block(BlockKind::Normal, call),
                        self.g.add_block(BlockKind::Normal, call),
                    );
                    self.terminate(Term::Branch {
                        cond: obj,
                        then: Edge {
                            to: yes,
                            args: Vec::new(),
                        },
                        else_: Edge {
                            to: no,
                            args: Vec::new(),
                        },
                    });
                    for (b, r) in [(yes, acc), (no, lv.this_v)] {
                        self.cur = b;
                        self.done = false;
                        self.terminate(Term::Jump(Edge {
                            to: cont,
                            args: vec![r],
                        }));
                    }
                }
                Insn::Return => {
                    self.terminate(Term::Jump(Edge {
                        to: cont,
                        args: vec![acc],
                    }));
                }
                _ => return Err(format!("not inlinable: {insn:?}")),
            }
        }
        Ok(())
    }

    /// Binary operator `op` of an inlined body on `f64` operands: a boxed
    /// Number or Boolean.
    fn inline_binary(&mut self, op: BinOp, x: ValueId, y: ValueId) -> Result<ValueId, Refusal> {
        if let Some(c) = Cmp::of(op) {
            let b = self.push(Op::Float64Compare(c), vec![x, y], Rep::Bool, Type::BOOL);
            return Ok(self.boxed(b));
        }
        let arith = match op {
            BinOp::Add => Some(Arith::Add),
            BinOp::Sub => Some(Arith::Sub),
            BinOp::Mul => Some(Arith::Mul),
            BinOp::Div => Some(Arith::Div),
            _ => None,
        };
        if let Some(k) = arith {
            let r = self.push(Op::Float64Arith(k), vec![x, y], Rep::Float64, Type::NUMBER);
            return Ok(self.boxed(r));
        }
        let bits = match op {
            BinOp::BitAnd => Bits::And,
            BinOp::BitOr => Bits::Or,
            BinOp::BitXor => Bits::Xor,
            BinOp::Shl => Bits::Shl,
            BinOp::Shr => Bits::Sar,
            _ => return Err(format!("not an inlinable operator: {op:?}")),
        };
        let a = self.num_int32(Num { v: x, int: false });
        let b = self.num_int32(Num { v: y, int: false });
        let r = self.push(Op::Int32Bits(bits), vec![a, b], Rep::Int32, Type::INT32);
        Ok(self.boxed(r))
    }

    /// Whether the accumulator is an unboxed Number.
    fn acc_unboxed_num(&self) -> bool {
        matches!(self.env.acc, Val::V(v) if matches!(self.rep(v), Rep::Int32 | Rep::Float64))
    }

    /// Whether the `Call` at `pc` runs a `Math` built-in inline (opt1's
    /// rule: the plan found the built-in, the arguments are Numbers or may
    /// be speculated to be).
    fn math_ok(&self, pc: usize, callee: u32, args: u32, argc: u32) -> bool {
        let p = self.plan;
        p.math[pc].is_some()
            && !self.unboxed(callee)
            && (args..args + argc)
                .all(|r| p.reg_ty(r).is_num() || (p.spec[pc] && p.reg_ty(r) == Ty::Any))
    }

    /// Whether the `Call` at `pc` runs a string built-in (or `push`)
    /// through its direct helper (opt1's rule).
    fn strcall_ok(&self, pc: usize, callee: u32, this: u32, arg: u32) -> bool {
        let p = self.plan;
        let Some((op, ..)) = p.strcall[pc] else {
            return false;
        };
        let t = p.reg_ty(arg);
        !self.unboxed(callee)
            && !self.unboxed(this)
            && (op == opt::StrOp::ArrayPush || t.is_num() || (p.spec[pc] && t == Ty::Any))
    }

    /// The bridge for instruction `pc` (opt1's generic instruction): the
    /// accumulator and the unboxed registers it reads go to the frame
    /// (every unboxed register in a handler's range), the baseline's
    /// emitter runs, its results are read back from the frame.
    fn bridge(&mut self, pc: usize) -> Result<(), Refusal> {
        let insn = self.src.insns[pc];
        self.flush_all();
        self.materialize_acc();
        let regs = if self.plan.covered[pc] {
            self.plan.exit_regs(pc)
        } else {
            self.plan.reads[pc].clone()
        };
        for r in regs {
            if let Val::V(v) = self.env.regs[r as usize] {
                let b = self.boxed(v);
                self.store(Slot::Reg(r), b);
            }
        }
        let st = self.state(Mode::After, pc as u32, false);
        // The instruction's results are in the frame.
        self.env.acc = Val::Mem;
        let mut wr = Vec::new();
        opt::writes(&insn, &mut wr);
        for w in wr {
            if let Some(v) = self.env.regs.get_mut(w as usize) {
                *v = Val::Mem;
            }
        }
        let target = crate::codegen::target(&insn);
        if target.is_none() && opt::falls_through(&insn) {
            self.g.push(
                self.cur,
                Op::Insn(pc as u32),
                Vec::new(),
                Rep::Tagged,
                Type::BOT,
                Some(st),
                pc as u32,
            );
            if let Some(ty) = self.native_result(pc) {
                // The plan's type of the result holds only where opt1's
                // own lowering guards it: check it (a failure leaves after
                // the instruction, and the next compilation does not
                // speculate there).
                let st = self.state(Mode::After, pc as u32, false);
                let w = self.push(Op::FrameLoad(Slot::Acc), Vec::new(), Rep::Tagged, Type::ANY);
                let f = self.push_state(Op::CheckedUnboxNumber, vec![w], Rep::Float64, st);
                let v = if ty == Ty::I32 {
                    self.push_state(Op::CheckedFloat64ToInt32, vec![f], Rep::Int32, st)
                } else {
                    f
                };
                self.set_acc(v);
            }
            return Ok(());
        }
        // The edges leave through landing blocks: values they pass (loaded
        // from the frame) must be read after the instruction ran.
        let from = self.cur;
        let env = self.env.clone();
        let land = |b: &mut Self, t: usize| -> Result<Edge, Refusal> {
            let l = b.g.add_block(BlockKind::Normal, pc as u32);
            b.cur = l;
            b.done = false;
            b.env = env.clone();
            let e = b.edge(t)?;
            b.terminate(Term::Jump(e));
            Ok(Edge {
                to: l,
                args: Vec::new(),
            })
        };
        let next = if opt::falls_through(&insn) {
            Some(land(self, pc + 1)?)
        } else {
            None
        };
        let target = match target {
            Some(t) => Some(land(self, t as usize)?),
            None => None,
        };
        self.cur = from;
        self.done = false;
        self.terminate(Term::Bridge {
            pc: pc as u32,
            next,
            target,
            state: st,
        });
        Ok(())
    }

    /// The result type opt1's plan gives instruction `pc` because opt1
    /// lowers it natively with guards (typed-array loads, `Array.length`,
    /// `Math` calls, string built-ins, string `length`, field loads
    /// speculated to be Numbers); the same cases as the plan's accumulator
    /// transfer (`opt::analyze`, `acc_out`). A bridge of the instruction
    /// must establish the type.
    fn native_result(&self, pc: usize) -> Option<Ty> {
        let p = self.plan;
        let ok = |r: u32| p.reg_ty(r).is_num() || (p.spec[pc] && p.reg_ty(r) == Ty::Any);
        match self.src.insns[pc] {
            Insn::GetNamed { .. } if p.named_num[pc] => Some(Ty::F64),
            Insn::GetNamed { .. } if p.str_length[pc] || p.array_length[pc] => Some(Ty::I32),
            Insn::GetKeyed { .. } if p.typed[pc] && p.acc_in[pc].is_num() => {
                Some(if p.typed_int[pc] { Ty::I32 } else { Ty::F64 })
            }
            Insn::Call { args, argc, .. }
                if p.math[pc].is_some() && (args..args + argc).all(ok) =>
            {
                Some(Ty::F64)
            }
            Insn::Call { args, .. } => match p.strcall[pc] {
                Some((opt::StrOp::ArrayPush, ..)) => Some(Ty::I32),
                Some((opt::StrOp::CharCodeAt, ..)) if ok(args) => Some(Ty::I32),
                _ => None,
            },
            _ => None,
        }
    }

    fn binary(&mut self, pc: usize, op: BinOp, lhs: u32, rhs: Rhs) -> Result<(), Refusal> {
        let plan = self.plan;
        let tl = plan.reg_ty(lhs);
        let tr = match rhs {
            Rhs::Acc => plan.acc_in[pc],
            Rhs::Reg(r) => plan.reg_ty(r),
            Rhs::Imm(_) => Ty::I32,
        };
        let OpKind::Native(res) = binary_kind(op, tl, tr, plan.spec[pc], plan.failed[pc]) else {
            return self.bridge(pc);
        };
        // Operands first: their checks deoptimize before the instruction.
        let x = self.reg_num(lhs);
        let y = match rhs {
            Rhs::Acc => self.acc_num(),
            Rhs::Reg(r) => self.reg_num(r),
            Rhs::Imm(i) => Num {
                v: self.c_i32(i),
                int: true,
            },
        };
        if let Some(cmp) = Cmp::of(op) {
            let c = if x.int && y.int {
                self.push(Op::Int32Compare(cmp), vec![x.v, y.v], Rep::Bool, Type::BOOL)
            } else {
                let a = self.num_f64(x);
                let b = self.num_f64(y);
                self.push(Op::Float64Compare(cmp), vec![a, b], Rep::Bool, Type::BOOL)
            };
            self.set_acc(c);
            return Ok(());
        }
        let r = match (op, res) {
            (BinOp::Add | BinOp::Sub | BinOp::Mul, Ty::I32) => {
                if !(x.int && y.int) {
                    return Err(format!("int32 {op:?} on a double at {pc}"));
                }
                let a = match op {
                    BinOp::Add => Arith::Add,
                    BinOp::Sub => Arith::Sub,
                    _ => Arith::Mul,
                };
                let st = self.deopt_state();
                self.push_state(Op::CheckedInt32Arith(a), vec![x.v, y.v], Rep::Int32, st)
            }
            (BinOp::Rem, Ty::I32) => {
                if !(x.int && y.int) {
                    return Err(format!("int32 % on a double at {pc}"));
                }
                let st = self.deopt_state();
                self.push_state(Op::CheckedInt32Rem, vec![x.v, y.v], Rep::Int32, st)
            }
            (BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem, _) => {
                let a = self.num_f64(x);
                let b = self.num_f64(y);
                let k = match op {
                    BinOp::Add => Arith::Add,
                    BinOp::Sub => Arith::Sub,
                    BinOp::Mul => Arith::Mul,
                    BinOp::Div => Arith::Div,
                    _ => Arith::Rem,
                };
                self.push(Op::Float64Arith(k), vec![a, b], Rep::Float64, Type::NUMBER)
            }
            _ => {
                let a = self.num_int32(x);
                let b = self.num_int32(y);
                let k = match op {
                    BinOp::BitAnd => Bits::And,
                    BinOp::BitOr => Bits::Or,
                    BinOp::BitXor => Bits::Xor,
                    BinOp::Shl => Bits::Shl,
                    BinOp::Shr => Bits::Sar,
                    BinOp::UShr => Bits::Shr,
                    _ => return Err(format!("not a native operator {op:?} at {pc}")),
                };
                let i = self.push(Op::Int32Bits(k), vec![a, b], Rep::Int32, Type::INT32);
                if k == Bits::Shr {
                    self.push(Op::Uint32ToFloat64, vec![i], Rep::Float64, Type::NUMBER)
                } else {
                    i
                }
            }
        };
        if (self.rep(r) == Rep::Int32) != (res == Ty::I32) {
            return Err(format!(
                "{op:?} at {pc}: representation differs from the plan"
            ));
        }
        self.set_acc(r);
        Ok(())
    }

    fn unary(&mut self, pc: usize, op: UnOp) -> Result<(), Refusal> {
        let plan = self.plan;
        let a = plan.acc_in[pc];
        if op == UnOp::Not {
            let unboxed = matches!(self.env.acc, Val::V(v) if self.rep(v) != Rep::Tagged);
            if unboxed || a == Ty::Bool || a.is_num() {
                let c = self.acc_truth();
                let r = self.push(Op::BoolNot, vec![c], Rep::Bool, Type::BOOL);
                self.set_acc(r);
                return Ok(());
            }
            return self.bridge(pc);
        }
        let OpKind::Native(res) = unary_kind(op, a, plan.spec[pc], plan.failed[pc]) else {
            return self.bridge(pc);
        };
        if !matches!(
            op,
            UnOp::Inc
                | UnOp::Dec
                | UnOp::Neg
                | UnOp::Plus
                | UnOp::ToNumeric
                | UnOp::ToPropertyKey
                | UnOp::BitNot
        ) {
            return self.bridge(pc);
        }
        let x = self.acc_num();
        let r = match op {
            UnOp::Inc | UnOp::Dec if res == Ty::I32 => {
                if !x.int {
                    return Err(format!("int32 {op:?} on a double at {pc}"));
                }
                let st = self.deopt_state();
                let d = if op == UnOp::Inc { 1 } else { -1 };
                self.push_state(Op::CheckedInt32Step(d), vec![x.v], Rep::Int32, st)
            }
            UnOp::Inc | UnOp::Dec => {
                let f = self.num_f64(x);
                let one = self.c_f64(if op == UnOp::Inc { 1.0 } else { -1.0 });
                self.push(
                    Op::Float64Arith(Arith::Add),
                    vec![f, one],
                    Rep::Float64,
                    Type::NUMBER,
                )
            }
            UnOp::Neg if res == Ty::I32 => {
                if !x.int {
                    return Err(format!("int32 negation of a double at {pc}"));
                }
                let st = self.deopt_state();
                self.push_state(Op::CheckedInt32Neg, vec![x.v], Rep::Int32, st)
            }
            UnOp::Neg => {
                let f = self.num_f64(x);
                self.push(Op::Float64Neg, vec![f], Rep::Float64, Type::NUMBER)
            }
            UnOp::Plus | UnOp::ToNumeric => {
                if res == Ty::I32 {
                    if !x.int {
                        return Err(format!("int32 {op:?} of a double at {pc}"));
                    }
                    x.v
                } else {
                    self.num_f64(x)
                }
            }
            UnOp::ToPropertyKey => x.v,
            _ => {
                let i = self.num_int32(x);
                self.push(Op::Int32Not, vec![i], Rep::Int32, Type::INT32)
            }
        };
        self.set_acc(r);
        Ok(())
    }
}

impl Builder<'_> {
    /// The receiver kinds of a field operation of site `ic`
    /// ([`recv_kinds`]: Arrays too unless the key is `length`).
    fn recv_kinds(&self, ic: u32) -> u32 {
        recv_kinds(self.src.ic_head(ic) & oxide_js_vm::ic::FLAG_LENGTH != 0)
    }

    /// The fast path of a soft named load of site `ic` (design-jsir.md
    /// §14.22): an own data property of 1-4 shapes (as [`Self::load_field`])
    /// or a prototype data or missing property (as [`Self::load_proto`]).
    /// Adds the shape set it uses.
    fn soft_load(&mut self, ic: u32) -> Option<SoftLoad> {
        use oxide_js_vm::ic::{head_kind, head_shape, kind};
        let cases = self.src.own_data_cases(ic);
        if (1..=4).contains(&cases.len()) {
            let slot = cases[0].1;
            let same = cases.iter().all(|c| c.1 == slot);
            let set = self.g.add_shape_set(cases);
            return Some(SoftLoad {
                set,
                kinds: self.recv_kinds(ic),
                lay: same && self.g.set_layouts(set).is_some(),
                own: true,
                chain: Vec::new(),
                slot,
                missing: false,
            });
        }
        let chain = self.src.proto_chain(ic)?;
        let head = self.src.ic_head(ic);
        let slot = head >> 48;
        let set = self.g.add_shape_set(vec![(head_shape(head), slot)]);
        Some(SoftLoad {
            set,
            kinds: self.recv_kinds(ic),
            lay: false,
            own: false,
            chain: chain
                .into_iter()
                .map(|(obj, shape)| (obj, (!self.src.stable.contains(&shape)).then_some(shape)))
                .collect(),
            slot,
            missing: head_kind(head) == kind::MISSING,
        })
    }

    /// The own data property inline-cache site `ic` saw on object word `o`
    /// (1-4 shapes): `CheckShape` with the site's shapes, then the field
    /// load (one slot, or selected by the shape); both deopt with `st`.
    fn load_field(&mut self, o: ValueId, ic: u32, st: super::graph::StateId) -> ValueId {
        let src = self.src;
        self.load_field_in(src, o, ic, st)
    }

    /// [`Self::load_field`] for site `ic` of code `s` (the compiled
    /// function's or an inlined callee's).
    fn load_field_in(
        &mut self,
        s: &Source,
        o: ValueId,
        ic: u32,
        st: super::graph::StateId,
    ) -> ValueId {
        let cases = s.own_data_cases(ic);
        let slot = cases[0].1;
        let same = cases.iter().all(|c| c.1 == slot);
        let set = self.g.add_shape_set(cases);
        // One slot: any shape of the sites' layouts has the property there
        // (design-jsir.md §14.17); several slots are selected by shape.
        let lay = same && self.g.set_layouts(set).is_some();
        let kinds = recv_kinds_in(s, ic);
        self.push_state(Op::CheckShape { set, kinds, lay }, vec![o], Rep::Tagged, st);
        let op = if same {
            Op::LoadField { slot: slot as u32 }
        } else {
            Op::LoadFieldPoly { set }
        };
        self.g.push(
            self.cur,
            op,
            vec![o],
            Rep::Tagged,
            Type::ANY,
            Some(st),
            self.pc as u32,
        )
    }
}

impl Builder<'_> {
    /// The prototype data property (or missing property) site `ic` saw on
    /// object word `o`: `CheckShape` of the receiver with the site's shape,
    /// a shape-only `CheckShape` of each chain level's object (a constant:
    /// the receiver's shape implies its prototype, design-jsir.md §15),
    /// then `LoadField` of the holder's slot or `undefined`. All deopt with
    /// `st`.
    fn load_proto(&mut self, o: ValueId, ic: u32, st: super::graph::StateId) -> ValueId {
        let src = self.src;
        self.load_proto_in(src, o, ic, st)
    }

    /// [`Self::load_proto`] for site `ic` of code `s` (the compiled
    /// function's or an inlined callee's; its stable shapes are among the
    /// compiled code's dependencies).
    fn load_proto_in(
        &mut self,
        s: &Source,
        o: ValueId,
        ic: u32,
        st: super::graph::StateId,
    ) -> ValueId {
        use oxide_js_vm::ic::{head_kind, head_shape, kind};
        let head = s.ic_head(ic);
        let slot = head >> 48;
        let chain = s.proto_chain(ic).unwrap_or_default();
        let set = self.g.add_shape_set(vec![(head_shape(head), slot)]);
        let kinds = recv_kinds_in(s, ic);
        self.push_state(
            Op::CheckShape {
                set,
                kinds,
                lay: false,
            },
            vec![o],
            Rep::Tagged,
            st,
        );
        let mut holder = o;
        for (obj, shape) in chain {
            let c = self.push(Op::ConstWord(obj), Vec::new(), Rep::Tagged, Type::ANY);
            holder = c;
            if s.stable.contains(&shape) {
                // A stable shape (design-jsir.md §7.4): the object keeps it
                // while the code is valid (the code depends on it).
                continue;
            }
            let set = self.g.add_shape_set(vec![(shape, slot)]);
            self.push_state(
                Op::CheckShape {
                    set,
                    kinds: KINDS_ANY,
                    lay: false,
                },
                vec![c],
                Rep::Tagged,
                st,
            );
        }
        if head_kind(head) == kind::MISSING {
            return self.word(L::UNDEFINED);
        }
        self.g.push(
            self.cur,
            Op::LoadField { slot: slot as u32 },
            vec![holder],
            Rep::Tagged,
            Type::ANY,
            Some(st),
            self.pc as u32,
        )
    }
}

/// `OXJS_OPT_LIGHT=0`: allocations and frame reads of the compiled
/// function's own frame are bridges, as before `Op::LightV`.
fn light_values() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_OPT_LIGHT").map_or(true, |v| v.trim() != "0"))
}
