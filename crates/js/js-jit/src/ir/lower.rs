//! Lowering JSIR to Cranelift IR (design-jsir.md §6), stage (a).
//!
//! The function keeps the baseline's contract (§2.2): the entry signature,
//! the dispatch on the entry pc (pc 0, loop headers and handler targets;
//! any other pc returns to the interpreter), the exit codes, the frame
//! layout. JSIR values map one to one to Cranelift values and block
//! parameters. Memory layout, inline caches and calls are the baseline's
//! emitters ([`Tx`]): a bridge runs [`Tx::emit`] with an explicit
//! continuation ([`Driver::Ext`]).
//!
//! Deopt exits are cold blocks, one per frame state: they write the
//! state's values to the frame, record the reason (`rt::h_deopt`) and
//! return the pc to the interpreter (§7.1).

use std::collections::HashMap;

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{
    Block, BlockArg, Function, InstBuilder, JumpTableData, MemFlagsData, SourceLoc, Value as V,
    types,
};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use cranelift_frontend::FunctionBuilderContext;
use oxide_js_bytecode::code::BinOp;
use oxide_js_vm::object::kind_tags;
use oxide_js_vm::value::raw_layout as L;

use super::analysis::MathOp;
use super::graph::{
    Arith, Bits, BlockId, Cmp, Edge, Graph, KINDS_ANY, Op, Slot, StateId, Term, ValueId,
};
use super::state::Mode;
use super::types::Rep;
use crate::codegen::compact::ORef;
use crate::codegen::elements::{KINDS, UINT8_CLAMPED, raw};
use crate::codegen::{Boxing, Cont, Data, Driver, ExitStore, Source, Tx, mem};
use crate::rt::{self, Helpers};

struct Lower<'g, 'a, 'b> {
    g: &'g Graph,
    tx: Tx<'a, 'b>,
    vals: Vec<Option<V>>,
    blocks: Vec<Block>,
    /// The deopt exit of each state used by a check, filled at the end.
    exits: HashMap<StateId, Block>,
    /// The frame count at the entry (for exits after helpers pushed
    /// frames, see [`Tx::frame_depth`]).
    depth: V,
    /// The forced exit of each state (`OXJS_IR_DEOPT`): no reason recorded.
    forced: HashMap<StateId, Block>,
    /// The deopt-everywhere mode, if on.
    deopt: Option<(super::DeoptMode, i64)>,
    /// For the root check (`OXJS_IR_ROOT_CHECK`): the tagged values live
    /// after each safepoint and bridge.
    roots: Option<HashMap<ValueId, Vec<ValueId>>>,
    /// The address of the code's stable-shape dependency record (0: none).
    deps: i64,
    /// Words of the materialization buffer (design-jsir.md §14.26): the
    /// most any inlined frame state needs.
    mat_words: u32,
}

/// Lowers `g` (built from `code`) into `func` (whose signature is set).
#[allow(clippy::too_many_arguments)]
pub(crate) fn lower(
    g: &Graph,
    func: &mut Function,
    fctx: &mut FunctionBuilderContext,
    code: &Source,
    data: Data,
    helpers: &Helpers,
    cc: CallConv,
    config: TargetFrontendConfig,
) {
    let (mut tx, entry_pc) = Tx::new(func, fctx, code, data, helpers, cc);
    // Descriptors of an earlier lowering on this thread that was not kept.
    drop(crate::rt::take_mat_descs());
    // Above the root slots: the slots of calls out of inlined code with
    // lazy inlined frames (design-jsir.md §14.25).
    let lazy = lazy_slots(g);
    if g.roots.slots + lazy > 0 {
        tx.reserve_roots(g.roots.slots + lazy);
    }
    if data.deps != 0 {
        // A stable shape the code assumes may have broken since it was
        // entered last: the interpreter runs from the entry pc instead.
        let out = tx.check_deps(data.deps as i64);
        let cont = tx.b.current_block().expect("in a block");
        tx.b.switch_to_block(out);
        let pc64 = tx.b.ins().uextend(types::I64, entry_pc);
        tx.b.ins().return_(&[pc64]);
        tx.b.switch_to_block(cont);
    }
    let depth = tx.frame_depth();
    let dispatch = tx.dispatch;
    tx.b.ins().jump(dispatch, &[BlockArg::Value(entry_pc)]);
    let blocks = g
        .blocks
        .iter()
        .map(|bd| {
            let blk = tx.b.create_block();
            for &p in &bd.params {
                tx.b.append_block_param(blk, g.inst(p).rep.clif());
            }
            blk
        })
        .collect();
    let mut lo = Lower {
        g,
        tx,
        vals: vec![None; g.insts.len()],
        blocks,
        exits: HashMap::new(),
        forced: HashMap::new(),
        deopt: super::deopt_mode(),
        roots: super::root_check().then(|| live_after_safepoints(g)),
        depth,
        deps: data.deps as i64,
        mat_words: g
            .states
            .iter()
            .map(|st| {
                st.inlined
                    .iter()
                    .map(|f| {
                        f.regs.len()
                            + usize::from(f.construct.is_some())
                            + f.push.as_ref().map_or(0, |p| 2 + p.args.len())
                    })
                    .sum::<usize>()
                    .max(
                        st.sunk
                            .iter()
                            .map(|o| o.inputs.len() + o.slot_words())
                            .max()
                            .unwrap_or(0),
                    )
                    + 1
            })
            .max()
            .unwrap_or(1) as u32,
    };
    lo.dispatch();
    let exit = lo.tx.exit;
    lo.tx.b.switch_to_block(exit);
    let r = lo.tx.b.block_params(exit)[0];
    lo.tx.b.ins().return_(&[r]);
    // Reverse post-order from the entries: definitions before uses.
    for b in g.rpo() {
        lo.block(b);
    }
    lo.fill_exits();
    lo.tx.b.seal_all_blocks();
    lo.tx.b.finalize(config);
}

/// `OXJS_IR_SRCLOC=op` (measurement): the Cranelift source location of
/// each instruction is its JSIR operation's class ([`op_class`]) in the top
/// byte and its value id below, instead of its bytecode pc, so a CLIF dump
/// (`OXJS_IR_DUMP`) says which JSIR operation each Cranelift instruction
/// comes from; block starts and terminators get [`LOC_CONTROL`], deopt exits
/// [`LOC_EXIT`]. `OXJS_IR_COUNT=1` implies it ([`super::count`]).
fn srcloc_by_op() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("OXJS_IR_SRCLOC").is_ok_and(|v| v.trim() == "op") || super::count::enabled()
    })
}

/// See [`srcloc_by_op`].
const LOC_CONTROL: u32 = 30;
const LOC_EXIT: u32 = 31;

/// The source location of a block start or exit at `pc`.
fn loc(pc: u32, class: u32) -> SourceLoc {
    if srcloc_by_op() {
        SourceLoc::new(class << 24)
    } else {
        SourceLoc::new(pc)
    }
}

/// The class of a JSIR operation for [`srcloc_by_op`].
pub(crate) fn op_class(op: Op) -> u32 {
    match op {
        Op::BoxInt32 | Op::BoxFloat64 | Op::BoxBool => 1,
        Op::CheckedUnboxNumber | Op::CheckedFloat64ToInt32 => 2,
        Op::UnboxInt32 | Op::UnboxNumber => 3,
        Op::Int32ToFloat64 | Op::Uint32ToFloat64 | Op::TruncateFloat64ToInt32 => 4,
        Op::CheckedInt32Arith(_)
        | Op::CheckedInt32Rem
        | Op::CheckedInt32Step(_)
        | Op::CheckedInt32Neg => 5,
        Op::Int32Arith(_)
        | Op::Int32Step(_)
        | Op::Int32Bits(_)
        | Op::Int32Not
        | Op::Float64Arith(_)
        | Op::Float64Neg
        | Op::Int32Compare(_)
        | Op::Float64Compare(_)
        | Op::BoolNot
        | Op::Int32Truth
        | Op::Float64Truth
        | Op::BoolWordTruth
        | Op::TruthyAcc
        | Op::IsNotHole
        | Op::IsObject
        | Op::IsNullish
        | Op::IsUndefined
        | Op::EqWords { .. } => 6,
        Op::ConstInt32(_)
        | Op::ConstFloat64(_)
        | Op::ConstBool(_)
        | Op::ConstWord(_)
        | Op::PoolWord(_) => 7,
        Op::LoadField { .. }
        | Op::LoadFieldPoly { .. }
        | Op::TypedLoad { .. }
        | Op::TypedLoadAt { .. }
        | Op::DenseLoadAt { .. }
        | Op::LoadDenseElement { .. }
        | Op::LoadElementV { .. }
        | Op::LoadNamedSiteOrHole { .. }
        | Op::LoadNamedSoft { .. }
        | Op::LoadGlobalSite { .. }
        | Op::NamedGetV { .. }
        | Op::EnvLoad { .. } => 8,
        Op::StoreField { .. }
        | Op::StoreFieldNum { .. }
        | Op::TypedStore { .. }
        | Op::TypedStoreAt { .. }
        | Op::DenseStoreAt { .. }
        | Op::StoreDenseElement { .. }
        | Op::StoreElementV
        | Op::StoreNamedOwnNum { .. }
        | Op::NamedSetV { .. }
        | Op::EnvStore { .. } => 9,
        Op::CheckShape { .. }
        | Op::TypedView
        | Op::TypedLength
        | Op::TypedKind
        | Op::DenseView { .. }
        | Op::DenseLength
        | Op::CheckPacked
        | Op::CheckBounds
        | Op::CheckIvBounds { .. }
        | Op::LoadArrayLength
        | Op::ArrayLength(_)
        | Op::StrLength(_)
        | Op::CheckWord(_)
        | Op::CheckNotNullish => 10,
        Op::FrameStore(_) => 11,
        Op::FrameLoad(_) => 12,
        Op::Charge(_) => 13,
        Op::Safepoint(_) => 14,
        Op::Insn(_)
        | Op::ExecInlined { .. }
        | Op::CallLazy { .. }
        | Op::CallWasm { .. }
        | Op::MathCall { .. }
        | Op::MathCallV { .. }
        | Op::CharCodeAt { .. }
        | Op::FromCharCode { .. }
        | Op::ArrayPush { .. } => 15,
        _ => 16,
    }
}

/// The inlined callee a deopt of state `st` is recorded against: none for
/// a slow path escape analysis replaced (`REASON_SINK`: the next
/// compilation keeps the slow path rather than stop inlining).
fn sink_inner_slot(st: &super::state::FrameState) -> i64 {
    if st.reason & super::analysis::REASON_SINK != 0 && st.reason != crate::rt::FORCED_EXIT {
        return 0;
    }
    st.inlined.last().map_or(0, |f| f.callee_slot)
}

fn boxing(rep: Rep) -> Option<Boxing> {
    match rep {
        Rep::Int32 => Some(Boxing::Int32),
        Rep::Float64 => Some(Boxing::Float64),
        Rep::Bool => Some(Boxing::Bool),
        Rep::Tagged | Rep::Word => None,
    }
}

/// The load of a typed-array element of type `ty` (`signed`) at `addr`:
/// an `i32` (`int`) or an `f64` (NaNs canonicalized).
fn element_load(
    tx: &mut Tx<'_, '_>,
    ty: cranelift_codegen::ir::Type,
    signed: bool,
    int: bool,
    addr: V,
) -> V {
    if ty == types::F64 {
        // A NaN's payload could look like a tagged word.
        let x = tx.b.ins().load(types::F64, raw(), addr, 0);
        tx.canonical_nan(x)
    } else if ty == types::F32 {
        let x = tx.b.ins().load(types::F32, raw(), addr, 0);
        let x = tx.b.ins().fpromote(types::F64, x);
        tx.canonical_nan(x)
    } else {
        let x = match (ty.bits(), signed) {
            (8, true) => tx.b.ins().sload8(types::I32, raw(), addr, 0),
            (8, false) => tx.b.ins().uload8(types::I32, raw(), addr, 0),
            (16, true) => tx.b.ins().sload16(types::I32, raw(), addr, 0),
            (16, false) => tx.b.ins().uload16(types::I32, raw(), addr, 0),
            _ => tx.b.ins().load(types::I32, raw(), addr, 0),
        };
        match (int, signed) {
            (true, _) => x,
            (false, true) => tx.b.ins().fcvt_from_sint(types::F64, x),
            (false, false) => tx.b.ins().fcvt_from_uint(types::F64, x),
        }
    }
}

/// The store of Number `f` (an `f64`) into a typed-array element of kind
/// `n` (of type `ty`) at `addr`, converted as the kind says.
fn element_store(tx: &mut Tx<'_, '_>, n: usize, ty: cranelift_codegen::ir::Type, f: V, addr: V) {
    if ty == types::F64 {
        tx.b.ins().store(raw(), f, addr, 0);
    } else if ty == types::F32 {
        let y = tx.b.ins().fdemote(types::F32, f);
        tx.b.ins().store(raw(), y, addr, 0);
    } else if n == UINT8_CLAMPED {
        let i = tx.b.ins();
        let zero = i.f64const(0.0);
        let pos = tx.b.ins().fcmp(FloatCC::GreaterThan, f, zero);
        let max = tx.b.ins().f64const(255.0);
        let c = tx.b.ins().fmin(f, max);
        let c = tx.b.ins().nearest(c);
        let c = tx.b.ins().select(pos, c, zero);
        let y = tx.b.ins().fcvt_to_uint_sat(types::I32, c);
        let y = tx.b.ins().ireduce(types::I8, y);
        tx.b.ins().store(raw(), y, addr, 0);
    } else {
        // ToInt32 modulo 2^n.
        let y = tx.float_to_int32(f);
        let y = if ty == types::I32 {
            y
        } else {
            tx.b.ins().ireduce(ty, y)
        };
        tx.b.ins().store(raw(), y, addr, 0);
    }
}

fn int_cc(c: Cmp) -> IntCC {
    match c {
        Cmp::Lt => IntCC::SignedLessThan,
        Cmp::Gt => IntCC::SignedGreaterThan,
        Cmp::Le => IntCC::SignedLessThanOrEqual,
        Cmp::Ge => IntCC::SignedGreaterThanOrEqual,
        Cmp::Eq => IntCC::Equal,
        Cmp::Ne => IntCC::NotEqual,
    }
}

fn float_cc(c: Cmp) -> FloatCC {
    match c {
        Cmp::Lt => FloatCC::LessThan,
        Cmp::Gt => FloatCC::GreaterThan,
        Cmp::Le => FloatCC::LessThanOrEqual,
        Cmp::Ge => FloatCC::GreaterThanOrEqual,
        Cmp::Eq => FloatCC::Equal,
        Cmp::Ne => FloatCC::NotEqual,
    }
}

impl Lower<'_, '_, '_> {
    fn val(&self, v: ValueId) -> V {
        self.vals[v.index()].unwrap_or_else(|| panic!("{v:?} used before it is lowered"))
    }

    /// Whether object word `v` is known to be a compact object when the
    /// code is compiled (a constant: a prototype-chain level), or not.
    fn known_compact(&self, v: ValueId) -> Option<bool> {
        match self.g.inst(v).op {
            Op::ConstWord(w) => Some(w as u32 & oxide_js_vm::COMPACT_BIT != 0),
            _ => None,
        }
    }

    /// The entry dispatch: the entry blocks by pc, any other pc returns.
    fn dispatch(&mut self) {
        let tx = &mut self.tx;
        tx.b.switch_to_block(tx.dispatch);
        let pc = tx.b.block_params(tx.dispatch)[0];
        let pc64 = tx.b.ins().uextend(types::I64, pc);
        let default = tx.b.func.dfg.block_call(tx.exit, &[BlockArg::Value(pc64)]);
        let n = self.g.num_insns as usize;
        let mut table = vec![default; n + 1];
        for &(epc, blk) in &self.g.entries {
            table[epc as usize] = tx.b.func.dfg.block_call(self.blocks[blk.index()], &[]);
        }
        let jt = tx.b.create_jump_table(JumpTableData::new(default, &table));
        tx.b.ins().br_table(pc, jt);
    }

    fn block(&mut self, b: BlockId) {
        let bd = self.g.block(b);
        let blk = self.blocks[b.index()];
        self.tx.b.switch_to_block(blk);
        self.tx.b.set_srcloc(loc(bd.pc, LOC_CONTROL));
        for (i, &p) in bd.params.iter().enumerate() {
            self.vals[p.index()] = Some(self.tx.b.block_params(blk)[i]);
        }
        for &v in &bd.insts {
            self.inst(v);
        }
        self.term(b);
    }

    fn args(&self, e: &Edge) -> Vec<BlockArg> {
        e.args
            .iter()
            .map(|&a| BlockArg::Value(self.val(a)))
            .collect()
    }

    fn jump(&mut self, e: &Edge) {
        let args = self.args(e);
        let to = self.blocks[e.to.index()];
        self.tx.b.ins().jump(to, &args);
    }

    /// The deopt exit of state `s`.
    fn exit(&mut self, s: StateId) -> Block {
        if let Some(&b) = self.exits.get(&s) {
            return b;
        }
        let b = self.tx.cold_block();
        self.exits.insert(s, b);
        b
    }

    /// The frame slot address of `slot`.
    fn slot_addr(&mut self, slot: Slot) -> V {
        match slot {
            Slot::Reg(r) => self.tx.reg_addr(r),
            Slot::Acc => self.tx.acc_addr(),
        }
    }

    /// Stores `v` (any representation) at frame slot `slot`.
    fn store_slot(&mut self, slot: Slot, v: ValueId) {
        // Boxes are stored unboxed (as opt1 does: no move of a double to an
        // integer register).
        let d = self.g.inst(v);
        let (x, boxing) = match d.op {
            Op::BoxInt32 => (d.args[0], Some(Boxing::Int32)),
            Op::BoxFloat64 => (d.args[0], Some(Boxing::Float64)),
            Op::BoxBool => (d.args[0], Some(Boxing::Bool)),
            _ => (v, boxing(d.rep)),
        };
        let xv = self.val(x);
        match (slot, boxing) {
            (Slot::Reg(r), None) => self.tx.store_reg_word(r, xv),
            (_, None) => {
                let a = self.slot_addr(slot);
                self.tx.store_word(a, xv);
            }
            (_, Some(bx)) => {
                let a = self.slot_addr(slot);
                self.tx.store_boxed(a, xv, bx);
            }
        }
    }

    /// The exit stores of state `s` (values not in their frame slots).
    fn exit_stores(&self, s: StateId) -> Vec<ExitStore> {
        let st = self.g.state(s);
        st.regs
            .iter()
            .filter_map(|&(reg, v)| {
                // The bridge flushed every tagged register (`Builder::flush_all`):
                // only unboxed values are written after it.
                debug_assert!(
                    self.g.inst(v).rep != Rep::Tagged,
                    "a tagged register not in its slot at a bridge"
                );
                let boxing = boxing(self.g.inst(v).rep)?;
                Some(ExitStore {
                    reg,
                    value: self.val(v),
                    boxing,
                })
            })
            .collect()
    }

    /// Writes state `s`'s values to the frame (no frames were pushed).
    fn write_state(&mut self, s: StateId) {
        let st = self.g.state(s).clone();
        if let Some(a) = st.acc {
            self.store_slot(Slot::Acc, a);
        }
        for (r, v) in st.regs {
            self.store_slot(Slot::Reg(r), v);
        }
    }

    /// The word-typed operand `w`'s frame slot, if it was loaded from one
    /// in the same block (the number paths then read the slot as opt1
    /// does).
    fn loaded_from(&self, w: ValueId, user: ValueId) -> Option<Slot> {
        let d = self.g.inst(w);
        match d.op {
            Op::FrameLoad(s) if d.block == self.g.inst(user).block => {
                // No store to the slot in between.
                let insts = &self.g.block(d.block).insts;
                let from = insts.iter().position(|&i| i == w)?;
                let to = insts.iter().position(|&i| i == user)?;
                let stored = insts[from..to].iter().any(|&i| {
                    let o = self.g.inst(i).op;
                    o == Op::FrameStore(s) || o.is_safepoint()
                });
                (!stored).then_some(s)
            }
            _ => None,
        }
    }

    fn inst(&mut self, v: ValueId) {
        let g = self.g;
        let d = g.inst(v);
        self.tx.b.set_srcloc(if srcloc_by_op() {
            SourceLoc::new(op_class(d.op) << 24 | (v.0 & 0xff_ffff))
        } else {
            SourceLoc::new(d.pc)
        });
        if let (Some((super::DeoptMode::All, _)), true, Some(s)) =
            (self.deopt, d.op.deopts(), d.state)
        {
            self.tick(s);
        }
        let a = |lo: &Self, i: usize| lo.val(d.args[i]);
        let r: Option<V> = match d.op {
            Op::Param(_) => return,
            Op::ConstInt32(i) => Some(self.tx.b.ins().iconst(types::I32, i64::from(i))),
            Op::ConstFloat64(bits) => Some(self.tx.b.ins().f64const(f64::from_bits(bits))),
            Op::ConstBool(c) => Some(self.tx.b.ins().iconst(types::I8, i64::from(c))),
            Op::ConstWord(w) => Some(self.tx.b.ins().iconst(types::I64, w as i64)),
            Op::FrameLoad(Slot::Reg(r)) => Some(self.tx.reg_word(r)),
            Op::FrameLoad(Slot::Acc) => {
                let acc = self.tx.acc_addr();
                Some(self.tx.load_word(acc))
            }
            Op::FrameStore(slot) => {
                self.store_slot(slot, d.args[0]);
                None
            }
            Op::BoxInt32 => {
                let x = a(self, 0);
                Some(self.tx.box_int32(x))
            }
            Op::BoxFloat64 => {
                let x = a(self, 0);
                Some(self.tx.b.ins().bitcast(types::I64, MemFlagsData::new(), x))
            }
            Op::BoxBool => {
                let x = a(self, 0);
                let w = self.tx.b.ins().uextend(types::I64, x);
                Some(self.tx.b.ins().bor_imm_s(w, L::FALSE as i64))
            }
            Op::UnboxInt32 => {
                let x = a(self, 0);
                Some(self.tx.word_int32(x))
            }
            Op::UnboxNumber | Op::CheckedUnboxNumber => {
                let fail = d.state.filter(|_| d.op.deopts()).map(|s| self.exit(s));
                Some(match self.loaded_from(d.args[0], v) {
                    Some(slot) => {
                        let addr = self.slot_addr(slot);
                        self.tx.number_at(addr, fail)
                    }
                    None => {
                        let x = a(self, 0);
                        self.tx.word_to_number(x, fail)
                    }
                })
            }
            Op::CheckedFloat64ToInt32 => {
                let x = a(self, 0);
                let fail = self.exit(d.state.expect("checks have a state"));
                let (ok, i) = self.tx.f64_to_i32_exact(x);
                self.tx.guard(ok, fail);
                Some(i)
            }
            Op::Int32ToFloat64 => {
                let x = a(self, 0);
                Some(self.tx.b.ins().fcvt_from_sint(types::F64, x))
            }
            Op::Uint32ToFloat64 => {
                let x = a(self, 0);
                Some(self.tx.b.ins().fcvt_from_uint(types::F64, x))
            }
            Op::TruncateFloat64ToInt32 => {
                let x = a(self, 0);
                Some(self.tx.float_to_int32(x))
            }
            Op::CheckedInt32Arith(k) => {
                let (x, y) = (a(self, 0), a(self, 1));
                let op = match k {
                    Arith::Add => BinOp::Add,
                    Arith::Sub => BinOp::Sub,
                    _ => BinOp::Mul,
                };
                let fail = self.exit(d.state.expect("checks have a state"));
                let (n, ok) = self.tx.int_arith(op, x, y);
                self.tx.guard(ok, fail);
                Some(n)
            }
            Op::Int32Arith(k) => {
                let (x, y) = (a(self, 0), a(self, 1));
                let i = self.tx.b.ins();
                Some(match k {
                    Arith::Add => i.iadd(x, y),
                    Arith::Sub => i.isub(x, y),
                    _ => i.imul(x, y),
                })
            }
            Op::Int32Step(delta) => {
                let x = a(self, 0);
                Some(self.tx.b.ins().iadd_imm_s(x, i64::from(delta)))
            }
            Op::TypedView => {
                let fail = self.exit(d.state.expect("checks have a state"));
                let w = a(self, 0);
                Some(self.typed_view(w, fail))
            }
            Op::TypedLength | Op::TypedKind => {
                let o = self.tx.obj_layout().expect("typed arrays need the layout");
                let icl = o.ic.expect("typed arrays need the inline-cache layout");
                let w = a(self, 0);
                let ob = self.tx.word_known_object(&o, w);
                Some(self.tx.typed_meta(&o, &icl, ob, d.op == Op::TypedKind))
            }
            Op::TypedLoadAt { int, bounds } => {
                let fail = self.exit(d.state.expect("checks have a state"));
                let (base, tk, len) = (a(self, 0), a(self, 1), a(self, 2));
                let i = self.view_index(d.args[3], len, bounds, fail);
                Some(self.typed_load_at(int, base, tk, i, fail))
            }
            Op::TypedStoreAt { bounds } => {
                let fail = self.exit(d.state.expect("checks have a state"));
                let (base, tk, len) = (a(self, 0), a(self, 1), a(self, 2));
                let i = self.view_index(d.args[3], len, bounds, fail);
                let f = a(self, 5);
                self.typed_store_at(base, tk, i, f, fail);
                None
            }
            Op::DenseView { store } => {
                let fail = self.exit(d.state.expect("checks have a state"));
                let o = self.tx.obj_layout().expect("elements need the layout");
                let w = a(self, 0);
                let ob = self.word_object(w, fail);
                Some(self.tx.dense_view(&o, ob, store, fail))
            }
            Op::CheckPacked => {
                let fail = self.exit(d.state.expect("checks have a state"));
                let o = self.tx.obj_layout().expect("elements need the layout");
                let w = a(self, 0);
                let ob = self.tx.word_known_object(&o, w);
                self.tx.check_packed(&o, ob, fail);
                None
            }
            Op::DenseLength => {
                let o = self.tx.obj_layout().expect("elements need the layout");
                let w = a(self, 0);
                let ob = self.tx.word_known_object(&o, w);
                Some(self.tx.dense_len(&o, ob))
            }
            Op::DenseLoadAt { bounds } => {
                let fail = self.exit(d.state.expect("checks have a state"));
                let (base, len) = (a(self, 0), a(self, 1));
                let i = self.view_index(d.args[2], len, bounds, fail);
                let e = self.dense_addr(base, i);
                let w = self.tx.load_word(e);
                let present = self
                    .tx
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::NotEqual, w, L::EMPTY as i64);
                self.tx.guard(present, fail);
                Some(w)
            }
            Op::DenseStoreAt { bounds } => {
                let fail = self.exit(d.state.expect("checks have a state"));
                let (base, len) = (a(self, 0), a(self, 1));
                let i = self.view_index(d.args[2], len, bounds, fail);
                let e = self.dense_addr(base, i);
                let cur = self.tx.load_word(e);
                let present = self
                    .tx
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::NotEqual, cur, L::EMPTY as i64);
                self.tx.guard(present, fail);
                let x = a(self, 4);
                match boxing(g.inst(d.args[4]).rep) {
                    Some(bx) => self.tx.store_boxed(e, x, bx),
                    None => {
                        let o = self.tx.obj_layout().expect("elements need the layout");
                        let w = a(self, 3);
                        self.tx.dense_store_tagged(&o, w, x, e);
                    }
                }
                None
            }
            Op::LoadArrayLength => {
                let fail = self.exit(d.state.expect("checks have a state"));
                let o = self.tx.obj_layout().expect("Array length needs the layout");
                let w = a(self, 0);
                let ob = self.word_object(w, fail);
                let k = self
                    .tx
                    .b
                    .ins()
                    .uload8(types::I32, mem(), ob, o.l.kind as i32);
                let arr = self
                    .tx
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::ARRAY));
                self.tx.guard(arr, fail);
                let len = self.tx.b.ins().load(
                    types::I32,
                    mem(),
                    ob,
                    (o.l.kind + o.l.array_length) as i32,
                );
                let small = self
                    .tx
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, len, 0);
                self.tx.guard(small, fail);
                Some(len)
            }
            Op::CheckBounds => {
                let fail = self.exit(d.state.expect("checks have a state"));
                let len = a(self, 1);
                self.view_index(d.args[0], len, true, fail);
                None
            }
            Op::CheckIvBounds { cmp, dec, step, k } => {
                let fail = self.exit(d.state.expect("checks have a state"));
                self.check_iv_bounds(&d.args, cmp, dec, step, k, fail);
                None
            }
            Op::CheckedInt32Rem => {
                let (x, y) = (a(self, 0), a(self, 1));
                let fail = self.exit(d.state.expect("checks have a state"));
                let b = &mut self.tx;
                let pos = b.b.ins().icmp_imm_s(IntCC::SignedGreaterThan, y, 0);
                b.guard(pos, fail);
                let n = b.b.ins().srem(x, y);
                // A negative dividend with a zero result gives -0.
                let zero = b.b.ins().icmp_imm_s(IntCC::Equal, n, 0);
                let neg = b.b.ins().icmp_imm_s(IntCC::SignedLessThan, x, 0);
                let bad = b.b.ins().band(zero, neg);
                let good = b.b.ins().bxor_imm_s(bad, 1);
                b.guard(good, fail);
                Some(n)
            }
            Op::Int32Bits(k) => {
                let (x, y) = (a(self, 0), a(self, 1));
                // Cranelift masks shift amounts by the type width, as JS does.
                let i = self.tx.b.ins();
                Some(match k {
                    Bits::And => i.band(x, y),
                    Bits::Or => i.bor(x, y),
                    Bits::Xor => i.bxor(x, y),
                    Bits::Shl => i.ishl(x, y),
                    Bits::Sar => i.sshr(x, y),
                    Bits::Shr => i.ushr(x, y),
                })
            }
            Op::Int32Not => {
                let x = a(self, 0);
                Some(self.tx.b.ins().bnot(x))
            }
            Op::CheckedInt32Step(delta) => {
                let x = a(self, 0);
                let fail = self.exit(d.state.expect("checks have a state"));
                let lim = if delta > 0 { i32::MAX } else { i32::MIN };
                let ok = self
                    .tx
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::NotEqual, x, i64::from(lim));
                self.tx.guard(ok, fail);
                Some(self.tx.b.ins().iadd_imm_s(x, i64::from(delta)))
            }
            Op::CheckedInt32Neg => {
                let x = a(self, 0);
                let fail = self.exit(d.state.expect("checks have a state"));
                // -0 and -MIN are not int32s.
                let i = self.tx.b.ins();
                let nz = i.icmp_imm_s(IntCC::NotEqual, x, 0);
                let nm = self
                    .tx
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::NotEqual, x, i64::from(i32::MIN));
                let ok = self.tx.b.ins().band(nz, nm);
                self.tx.guard(ok, fail);
                Some(self.tx.b.ins().ineg(x))
            }
            Op::Float64Arith(k) => {
                let (x, y) = (a(self, 0), a(self, 1));
                Some(match k {
                    Arith::Add => self.tx.b.ins().fadd(x, y),
                    Arith::Sub => self.tx.b.ins().fsub(x, y),
                    Arith::Mul => self.tx.b.ins().fmul(x, y),
                    Arith::Div => self.tx.b.ins().fdiv(x, y),
                    Arith::Rem => self.tx.fmod(x, y),
                })
            }
            Op::Float64Neg => {
                let x = a(self, 0);
                Some(self.tx.b.ins().fneg(x))
            }
            Op::Int32Compare(c) => {
                let (x, y) = (a(self, 0), a(self, 1));
                Some(self.tx.b.ins().icmp(int_cc(c), x, y))
            }
            Op::Float64Compare(c) => {
                let (x, y) = (a(self, 0), a(self, 1));
                Some(self.tx.b.ins().fcmp(float_cc(c), x, y))
            }
            Op::BoolNot => {
                let x = a(self, 0);
                Some(self.tx.b.ins().bxor_imm_s(x, 1))
            }
            Op::TruthyAcc => {
                let t = self.tx.truthy_acc();
                Some(self.tx.b.ins().icmp_imm_s(IntCC::NotEqual, t, 0))
            }
            Op::BoolWordTruth => {
                // A Boolean's value is bit 0 of its word.
                let x = a(self, 0);
                let bit = self.tx.b.ins().band_imm_s(x, 1);
                Some(self.tx.b.ins().icmp_imm_s(IntCC::NotEqual, bit, 0))
            }
            Op::Int32Truth => {
                let x = a(self, 0);
                Some(self.tx.b.ins().icmp_imm_s(IntCC::NotEqual, x, 0))
            }
            Op::Float64Truth => {
                let x = a(self, 0);
                let z = self.tx.b.ins().f64const(0.0);
                Some(self.tx.b.ins().fcmp(FloatCC::OrderedNotEqual, x, z))
            }
            Op::MathCall { op, .. } | Op::MathCallV { op, .. } => {
                let fail = self.exit(d.state.expect("checks have a state"));
                let o = self
                    .tx
                    .obj_layout()
                    .expect("Math calls need the object layout");
                // `MathCallV`: the callee is the first operand.
                let k = match d.op {
                    Op::MathCall { callee, f, off, .. } => {
                        self.tx.guard_builtin(&o, callee, f, off, fail);
                        0
                    }
                    Op::MathCallV { f, off, .. } => {
                        let c = a(self, 0);
                        let ca = self.tx.spill(c, 0);
                        self.tx.guard_builtin_at(&o, ca, f, off, fail);
                        1
                    }
                    _ => unreachable!("a Math call"),
                };
                let x = a(self, k);
                let y = if d.args.len() > k + 1 {
                    a(self, k + 1)
                } else {
                    x
                };
                let i = self.tx.b.ins();
                Some(match op {
                    MathOp::Sqrt => i.sqrt(x),
                    MathOp::Abs => i.fabs(x),
                    MathOp::Floor => i.floor(x),
                    MathOp::Ceil => i.ceil(x),
                    MathOp::Trunc => i.trunc(x),
                    // A NaN from `fmin` / `fmax` may combine the operands' bits.
                    MathOp::Min => {
                        let r = i.fmin(x, y);
                        self.tx.canonical_nan(r)
                    }
                    MathOp::Max => {
                        let r = i.fmax(x, y);
                        self.tx.canonical_nan(r)
                    }
                    _ => self.tx.call_math(op, x, y),
                })
            }
            Op::CharCodeAt {
                callee,
                this,
                f,
                off,
            } => {
                let fail = self.exit(d.state.expect("checks have a state"));
                let o = self
                    .tx
                    .obj_layout()
                    .expect("built-in calls need the layout");
                self.tx.guard_builtin(&o, callee, f, off, fail);
                let x = a(self, 0);
                let sa = self.tx.reg_addr(this);
                let u = self.tx.call_char_code_at(sa, x);
                let ok = self
                    .tx
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, u, 0);
                self.tx.guard(ok, fail);
                Some(u)
            }
            Op::FromCharCode { callee, f, off } => {
                let fail = self.exit(d.state.expect("checks have a state"));
                let o = self
                    .tx
                    .obj_layout()
                    .expect("built-in calls need the layout");
                self.tx.guard_builtin(&o, callee, f, off, fail);
                let x = a(self, 0);
                self.tx.call_from_char_code(x);
                None
            }
            Op::ArrayPush {
                callee,
                this,
                arg,
                f,
                off,
            } => {
                let fail = self.exit(d.state.expect("checks have a state"));
                let o = self
                    .tx
                    .obj_layout()
                    .expect("built-in calls need the layout");
                self.tx.guard_builtin(&o, callee, f, off, fail);
                let ta = self.tx.reg_addr(this);
                let va = self.tx.reg_addr(arg);
                let n = self.tx.call_array_push(ta, va);
                let ok = self
                    .tx
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, n, 0);
                self.tx.guard(ok, fail);
                Some(n)
            }
            Op::ArrayLength(reg) => {
                let fail = self.exit(d.state.expect("checks have a state"));
                let o = self.tx.obj_layout().expect("Array length needs the layout");
                let ra = self.tx.reg_addr(reg);
                let ob = self.tx.value_object(&o, ra, fail, None);
                let i = self.tx.b.ins();
                let k = i.uload8(types::I32, mem(), ob, o.l.kind as i32);
                let arr = self
                    .tx
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::ARRAY));
                self.tx.guard(arr, fail);
                let len = self.tx.b.ins().load(
                    types::I32,
                    mem(),
                    ob,
                    (o.l.kind + o.l.array_length) as i32,
                );
                let small = self
                    .tx
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, len, 0);
                self.tx.guard(small, fail);
                Some(len)
            }
            Op::StrLength(reg) => {
                let fail = self.exit(d.state.expect("checks have a state"));
                let ra = self.tx.reg_addr(reg);
                let n = self.tx.call_str_length(ra);
                let ok = self
                    .tx
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, n, 0);
                self.tx.guard(ok, fail);
                Some(n)
            }
            Op::CheckShape { set, kinds, lay } => {
                let fail = self.exit(d.state.expect("checks have a state"));
                let o = self.tx.obj_layout().expect("shape checks need the layout");
                let w = a(self, 0);
                let known = self.known_compact(d.args[0]);
                let ob = self.tx.word_oref(&o, w, fail, known, None);
                let shapes: Vec<u32> = g.shape_sets[set as usize].iter().map(|c| c.0).collect();
                match g.set_layouts(set).filter(|_| lay) {
                    None => self.tx.guard_shapes_ref(&o, ob, &shapes, kinds, fail),
                    Some(layouts) => {
                        // The shapes first; on a miss, the shape's layout
                        // (design-jsir.md §14.17), then the exit.
                        let by_layout = self.tx.b.create_block();
                        let cont = self.tx.b.create_block();
                        self.tx.guard_shapes_ref(&o, ob, &shapes, kinds, by_layout);
                        self.tx.b.ins().jump(cont, &[]);
                        self.tx.b.switch_to_block(by_layout);
                        self.guard_layouts(&o, ob, &layouts, kinds, fail);
                        self.tx.b.ins().jump(cont, &[]);
                        self.tx.b.switch_to_block(cont);
                    }
                }
                None
            }
            Op::LoadField { slot } => {
                let fail = self.exit(d.state.expect("field loads have a state"));
                let o = self.tx.obj_layout().expect("field loads need the layout");
                let w = a(self, 0);
                let known = self.known_compact(d.args[0]);
                let va = self
                    .tx
                    .known_slot_const(&o, w, known, u64::from(slot), fail);
                Some(self.tx.load_word(va))
            }
            Op::LoadFieldPoly { set } => {
                let fail = self.exit(d.state.expect("field loads have a state"));
                let o = self.tx.obj_layout().expect("field loads need the layout");
                let w = a(self, 0);
                let known = self.known_compact(d.args[0]);
                let ob = self.tx.word_known_oref(&o, w, known);
                let slot = self.tx.select_slot_ref(&o, ob, &g.shape_sets[set as usize]);
                let va = self.tx.oref_slot(&o, ob, slot, fail);
                Some(self.tx.load_word(va))
            }
            Op::StoreField { slot } => {
                let fail = self.exit(d.state.expect("field stores have a state"));
                let o = self.tx.obj_layout().expect("field stores need the layout");
                let (w, x) = (a(self, 0), a(self, 1));
                let known = self.known_compact(d.args[0]);
                self.tx
                    .store_field_tagged(&o, w, known, x, u64::from(slot), fail);
                None
            }
            Op::StoreFieldNum { slot } => {
                let fail = self.exit(d.state.expect("field stores have a state"));
                let o = self.tx.obj_layout().expect("field stores need the layout");
                let w = a(self, 0);
                let x = a(self, 1);
                let bx = boxing(g.inst(d.args[1]).rep).expect("a Number");
                let known = self.known_compact(d.args[0]);
                let va = self
                    .tx
                    .known_slot_const(&o, w, known, u64::from(slot), fail);
                self.tx.store_boxed(va, x, bx);
                None
            }
            Op::TypedLoad { reg, int } => {
                let fail = self.exit(d.state.expect("checks have a state"));
                let idx = d.args[0];
                Some(self.typed_load(reg, int, idx, fail))
            }
            Op::TypedStore { reg } => {
                let fail = self.exit(d.state.expect("checks have a state"));
                let (idx, x) = (d.args[0], d.args[1]);
                self.typed_store(reg, idx, x, fail);
                None
            }
            Op::InlineGuard {
                callee,
                this,
                code_word,
                this_object,
            } => {
                let o = self.tx.obj_layout().expect("inlining needs the layout");
                Some(
                    self.tx
                        .inline_guard(&o, callee, this, code_word, this_object),
                )
            }
            Op::InlineGuardV {
                code_word,
                this_object,
            } => {
                let o = self.tx.obj_layout().expect("inlining needs the layout");
                let (c, t) = (a(self, 0), a(self, 1));
                let ca = self.tx.spill(c, 0);
                let ta = self.tx.spill(t, 1);
                Some(self.tx.inline_guard_at(&o, ca, ta, code_word, this_object))
            }
            Op::IsBuiltin { f, off } => {
                let o = self.tx.obj_layout().expect("inlining needs the layout");
                let w = a(self, 0);
                let wa = self.tx.spill(w, 0);
                Some(self.tx.is_builtin_at(&o, wa, f, off))
            }
            Op::ExecInlined { pc } => {
                let st = d.state.expect("inlined instructions have a state");
                if let Some(r) = g.roots.at.get(&v) {
                    self.store_roots(r);
                }
                self.exec_inlined(st, pc, d.args[0]);
                self.after_js_inlined(st);
                self.check_roots(v, d.pc);
                if let Some((super::DeoptMode::AfterCalls, _)) = self.deopt {
                    self.tick(st);
                }
                None
            }
            Op::CallWasm {
                site, desc, sig, ..
            } => {
                let st = d.state.expect("inlined instructions have a state");
                if let Some(r) = g.roots.at.get(&v) {
                    self.store_roots(r);
                }
                let r = self.call_wasm(st, site, desc, sig, &d.args);
                self.vals[v.index()] = Some(r);
                // Code that leaves through the state after the call finds
                // the result in the VM's accumulator, as after a `CallLazy`.
                let after_calls = matches!(self.deopt, Some((super::DeoptMode::AfterCalls, _)));
                if after_calls {
                    self.wasm_result_to_acc(v, sig);
                }
                if self.deps != 0 {
                    let out = self.tx.check_deps(self.deps);
                    let cont = self.tx.b.current_block().expect("in a block");
                    self.tx.b.switch_to_block(out);
                    if !after_calls {
                        self.wasm_result_to_acc(v, sig);
                    }
                    self.inlined_exit(st, crate::rt::FORCED_EXIT);
                    self.tx.b.switch_to_block(cont);
                }
                self.check_roots(v, d.pc);
                if after_calls {
                    self.tick(st);
                }
                Some(r)
            }
            Op::CallLazy {
                pc,
                site,
                desc,
                argc,
                kind,
                name,
                ways,
            } => {
                let st = d.state.expect("inlined instructions have a state");
                if let Some(r) = g.roots.at.get(&v) {
                    self.store_roots(r);
                }
                if kind == super::graph::LAZY_CALL {
                    self.call_lazy(st, site, ways as usize, desc, argc, &d.args);
                } else {
                    let set =
                        matches!(kind, super::graph::LAZY_SET | super::graph::LAZY_SET_STRICT);
                    let strict = kind == super::graph::LAZY_SET_STRICT;
                    self.accessor_lazy(st, pc, site, desc, set, strict, name, &d.args);
                }
                self.after_js_inlined(st);
                self.check_roots(v, d.pc);
                if let Some((super::DeoptMode::AfterCalls, _)) = self.deopt {
                    self.tick(st);
                }
                None
            }
            Op::PoolWord(at) => {
                let a = self.tx.b.ins().iconst(types::I64, at);
                Some(self.tx.load_word(a))
            }
            Op::EqWords { op } => {
                let (x, y) = (a(self, 0), a(self, 1));
                Some(self.eq_words(op, x, y))
            }
            Op::LoadElementV { site, typed } => {
                let (o, k) = (a(self, 0), a(self, 1));
                Some(self.load_element_v(o, k, site, typed))
            }
            Op::StoreElementV => {
                let (o, k, x) = (a(self, 0), a(self, 1), a(self, 2));
                Some(self.store_element_v(o, k, x))
            }
            Op::EnvLoad { depth, slot } | Op::EnvStore { depth, slot } => {
                let f = a(self, 0);
                let fa = self.tx.spill(f, 0);
                let (op, xa) = if let Op::EnvStore { .. } = d.op {
                    let x = a(self, 1);
                    (rt::value_op::ENV_SET, self.tx.spill(x, 1))
                } else {
                    (rt::value_op::ENV_GET, fa)
                };
                let imm = (u64::from(depth) << 32) | u64::from(slot);
                let w = self.tx.call_value_op(op, imm, fa, xa);
                matches!(d.op, Op::EnvLoad { .. }).then_some(w)
            }
            Op::NamedGetV { site, name } => {
                let o = a(self, 0);
                let oa = self.tx.spill(o, 0);
                let na = self.tx.b.ins().iconst(types::I64, name);
                Some(self.tx.call_named_v(false, oa, site, na))
            }
            Op::NamedSetV { site } => {
                let (o, x) = (a(self, 0), a(self, 1));
                let oa = self.tx.spill(o, 0);
                let xa = self.tx.spill(x, 1);
                let r = self.tx.call_named_v(true, oa, site, xa);
                Some(self.tx.b.ins().icmp_imm_s(IntCC::NotEqual, r, 0))
            }
            Op::NewThis => {
                let f = a(self, 0);
                let fa = self.tx.spill(f, 0);
                Some(self.tx.call_value_op(rt::value_op::NEW_THIS, 0, fa, fa))
            }
            Op::CtorProto => {
                let f = a(self, 0);
                let fa = self.tx.spill(f, 0);
                Some(self.tx.call_value_op(rt::value_op::CTOR_PROTO, 0, fa, fa))
            }
            Op::CheckWord(w) => {
                let fail = self.exit(d.state.expect("checks have a state"));
                let x = a(self, 0);
                let ok = self.tx.b.ins().icmp_imm_s(IntCC::Equal, x, w as i64);
                let cont = self.tx.b.create_block();
                self.tx.b.ins().brif(ok, cont, &[], fail, &[]);
                self.tx.b.switch_to_block(cont);
                None
            }
            Op::CheckNotNullish => {
                let fail = self.exit(d.state.expect("checks have a state"));
                let w = a(self, 0);
                let bad = self.tx.word_is_nullish(w);
                let cont = self.tx.b.create_block();
                self.tx.b.ins().brif(bad, fail, &[], cont, &[]);
                self.tx.b.switch_to_block(cont);
                None
            }
            Op::Virtual(_) => panic!("a sunk allocation's placeholder lowered as a value"),
            Op::NoFields => {
                let f = a(self, 0);
                let fa = self.tx.spill(f, 0);
                let w = self.tx.call_value_op(rt::value_op::NO_FIELDS, 0, fa, fa);
                Some(self.tx.b.ins().icmp_imm_s(IntCC::Equal, w, L::TRUE as i64))
            }
            Op::IsObject => {
                let w = a(self, 0);
                Some(self.tx.word_is_object(w))
            }
            // The argument count is in the context block.
            Op::LightV { op, .. } if op == oxide_js_vm::jit::light_op::LDA_ARGC => {
                let argc = self.tx.ctx_load(types::I64, rt::OFF_ARGC);
                let n = self.tx.b.ins().ireduce(types::I32, argc);
                Some(self.tx.box_int32(n))
            }
            Op::LightV { op, x, y } => Some(self.tx.call_light_v(op, x, y, d.pc)),
            Op::ClosureV { c } => {
                let f = a(self, 0);
                let fa = self.tx.spill(f, 0);
                Some(
                    self.tx
                        .call_value_op(rt::value_op::CLOSURE, u64::from(c), fa, fa),
                )
            }
            Op::LoadNamedSiteOrHole { site, depth } => {
                let w = a(self, 0);
                let done = self.tx.b.create_block();
                let r = self.tx.b.append_block_param(done, types::I64);
                self.site_or_hole(w, site, depth, done);
                self.tx.b.switch_to_block(done);
                Some(r)
            }
            Op::AccessorFn {
                site,
                depth,
                setter,
            } => {
                let o = self
                    .tx
                    .obj_layout()
                    .expect("accessor loads need the layout");
                let w = a(self, 0);
                let (done, miss, r) = self.hit_miss(types::I64);
                let ra = self.tx.spill(w, 0);
                let sv = self.tx.b.ins().iconst(types::I64, site);
                let (k, delta) = if setter {
                    (oxide_js_vm::ic::kind::SETTER, 1)
                } else {
                    (oxide_js_vm::ic::kind::PROTO_ACCESSOR, 0)
                };
                let va = self
                    .tx
                    .proto_slot_of(&o, ra, sv, depth as usize, k, delta, miss);
                let x = self.tx.load_word(va);
                self.tx.b.ins().jump(done, &[BlockArg::Value(x)]);
                self.tx.b.switch_to_block(miss);
                let hole = self.tx.b.ins().iconst(types::I64, L::EMPTY as i64);
                self.tx.b.ins().jump(done, &[BlockArg::Value(hole)]);
                self.tx.b.switch_to_block(done);
                Some(r)
            }
            Op::LoadNamedSoft { load, site, depth } => {
                let o = self.tx.obj_layout().expect("field loads need the layout");
                let sl = g.soft_loads[load as usize].clone();
                let w = a(self, 0);
                let (done, miss, r) = self.hit_miss(types::I64);
                let ob = self.tx.word_oref(&o, w, miss, None, None);
                let cases = &g.shape_sets[sl.set as usize];
                let shapes: Vec<u32> = cases.iter().map(|c| c.0).collect();
                let x = if sl.own {
                    match g.set_layouts(sl.set).filter(|_| sl.lay) {
                        None => self.tx.guard_shapes_ref(&o, ob, &shapes, sl.kinds, miss),
                        Some(layouts) => {
                            let by_layout = self.tx.b.create_block();
                            let cont = self.tx.b.create_block();
                            self.tx
                                .guard_shapes_ref(&o, ob, &shapes, sl.kinds, by_layout);
                            self.tx.b.ins().jump(cont, &[]);
                            self.tx.b.switch_to_block(by_layout);
                            self.guard_layouts(&o, ob, &layouts, sl.kinds, miss);
                            self.tx.b.ins().jump(cont, &[]);
                            self.tx.b.switch_to_block(cont);
                        }
                    }
                    let va = if cases.iter().all(|c| c.1 == sl.slot) {
                        self.tx.oref_slot_const(&o, ob, sl.slot, miss)
                    } else {
                        let slot = self.tx.select_slot_ref(&o, ob, cases);
                        self.tx.oref_slot(&o, ob, slot, miss)
                    };
                    self.tx.load_word(va)
                } else {
                    self.tx.guard_shapes_ref(&o, ob, &shapes, sl.kinds, miss);
                    let mut holder = ob;
                    for &(obj, shape) in &sl.chain {
                        let c = self.tx.b.ins().iconst(types::I64, obj as i64);
                        let known = Some(obj as u32 & oxide_js_vm::COMPACT_BIT != 0);
                        holder = self.tx.word_oref(&o, c, miss, known, None);
                        if let Some(s) = shape {
                            self.tx.guard_shapes_ref(&o, holder, &[s], KINDS_ANY, miss);
                        }
                    }
                    if sl.missing {
                        self.tx.b.ins().iconst(types::I64, L::UNDEFINED as i64)
                    } else {
                        let va = self.tx.oref_slot_const(&o, holder, sl.slot, miss);
                        self.tx.load_word(va)
                    }
                };
                self.tx.b.ins().jump(done, &[BlockArg::Value(x)]);
                self.tx.b.switch_to_block(miss);
                if depth == u8::MAX {
                    let hole = self.tx.b.ins().iconst(types::I64, L::EMPTY as i64);
                    self.tx.b.ins().jump(done, &[BlockArg::Value(hole)]);
                } else {
                    self.site_or_hole(w, site, depth, done);
                }
                self.tx.b.switch_to_block(done);
                Some(r)
            }
            Op::LoadGlobalSite { site, kind } => {
                let fail = self.exit(d.state.expect("checks have a state"));
                let o = self.tx.obj_layout().expect("globals need the layout");
                let icl = o.ic.expect("globals need the inline-cache layout");
                let sv = self.tx.b.ins().iconst(types::I64, site);
                let va = self.tx.global_slot(&o, &icl, sv, kind, false, fail);
                Some(self.tx.load_word(va))
            }
            Op::IsNullish => {
                let w = a(self, 0);
                Some(self.tx.word_is_nullish(w))
            }
            Op::IsUndefined => {
                let w = a(self, 0);
                Some(
                    self.tx
                        .b
                        .ins()
                        .icmp_imm_s(IntCC::Equal, w, L::UNDEFINED as i64),
                )
            }
            Op::IsNotHole => {
                let x = a(self, 0);
                Some(
                    self.tx
                        .b
                        .ins()
                        .icmp_imm_s(IntCC::NotEqual, x, L::EMPTY as i64),
                )
            }
            Op::StoreNamedOwnNum { reg, ic } => {
                let x = d.args[0];
                Some(self.store_named_own_num(reg, ic, x))
            }
            Op::LoadDenseElement { reg } => Some(self.load_dense(reg, d.args[0])),
            Op::StoreDenseElement { reg } => Some(self.store_dense(reg, d.args[0], d.args[1])),
            Op::Charge(n) => {
                self.tx.charge(n);
                None
            }
            Op::Safepoint(target) => {
                let st = d.state.expect("safepoints have a state");
                self.safepoint(target, st, v);
                self.check_roots(v, d.pc);
                None
            }
            Op::Insn(pc) => {
                let st = d.state.expect("bridges have a state");
                if let Some(r) = g.roots.at.get(&v) {
                    self.store_roots(r);
                }
                let next = self.tx.b.create_block();
                self.bridge(pc, next, None, st);
                self.tx.drv = Driver::Pc;
                self.tx.b.switch_to_block(next);
                self.after_js(pc, st, pc + 1);
                self.check_roots(v, pc);
                if let Some((super::DeoptMode::AfterCalls, _)) = self.deopt {
                    self.tick(st);
                }
                None
            }
        };
        if let Some(r) = r {
            self.vals[v.index()] = Some(r);
        }
    }

    /// Jumps to `fail` unless object `ob` is in shaped mode, its kind tag is
    /// in `kinds` (`Tx::kind_in`) and its shape's layout, read from the VM's
    /// dense table, is one of `layouts`
    /// (`CheckShape { lay: true }`, design-jsir.md §14.17).
    fn guard_layouts(
        &mut self,
        o: &rt::ObjLayout,
        ob: ORef,
        layouts: &[u32],
        kinds: u32,
        fail: Block,
    ) {
        // Not shaped (or not of the kinds, or a forwarded compact cell):
        // -1, which is not an index of the table (a slot-table object's
        // shape word may be a dictionary version then).
        let shape = self.tx.oref_shape(o, ob, kinds);
        let b = &mut self.tx.b;
        let ok = b.ins().icmp_imm_s(IntCC::NotEqual, shape, -1);
        let go = b.create_block();
        b.ins().brif(ok, go, &[], fail, &[]);
        b.switch_to_block(go);
        let vm = self.tx.vm_addr();
        let b = &mut self.tx.b;
        let off = oxide_js_vm::Vm::jit_shape_layouts_offset() as i32;
        let table = b.ins().load(types::I64, mem(), vm, off);
        let idx = b.ins().uextend(types::I64, shape);
        let byte = b.ins().ishl_imm_u(idx, 2);
        let at = b.ins().iadd(table, byte);
        let layout = b.ins().load(types::I32, mem(), at, 0);
        let mut any = None;
        for &x in layouts {
            let hit = b
                .ins()
                .icmp_imm_s(IntCC::Equal, layout, i64::from(x as i32));
            any = Some(match any {
                None => hit,
                Some(a) => b.ins().bor(a, hit),
            });
        }
        let hit = any.expect("a layout check has layouts");
        let go = b.create_block();
        b.ins().brif(hit, go, &[], fail, &[]);
        b.switch_to_block(go);
    }

    /// The array index `idx` (an `Int32` or `Float64` value) as an `i64`,
    /// or a jump to `fail` (negative, not integral).
    fn index_i64(&mut self, idx: ValueId, fail: Block) -> V {
        let v = self.val(idx);
        let b = &mut self.tx;
        if self.g.inst(idx).rep == Rep::Int32 {
            let i = b.b.ins().sextend(types::I64, v);
            let ok = b.b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, i, 0);
            b.guard(ok, fail);
            return i;
        }
        let i = b.b.ins().fcvt_to_sint_sat(types::I64, v);
        let back = b.b.ins().fcvt_from_sint(types::F64, i);
        let exact = b.b.ins().fcmp(FloatCC::Equal, back, v);
        let nonneg = b.b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, i, 0);
        let ok = b.b.ins().band(exact, nonneg);
        b.guard(ok, fail);
        i
    }

    /// The typed array in register `reg` and the address and element kind
    /// of element `idx` of it, or a jump to `fail`.
    fn typed_element(&mut self, reg: u32, idx: ValueId, fail: Block) -> (V, V) {
        let o = self.tx.obj_layout().expect("typed arrays need the layout");
        let icl = o.ic.expect("typed arrays need the inline-cache layout");
        let i = self.index_i64(idx, fail);
        let ra = self.tx.reg_addr(reg);
        let ob = self.tx.value_object(&o, ra, fail, None);
        let k = self
            .tx
            .b
            .ins()
            .uload8(types::I32, mem(), ob, o.l.kind as i32);
        let ta = self
            .tx
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::TYPED_ARRAY));
        self.tx.guard(ta, fail);
        self.tx.typed_element(&o, &icl, ob, i, fail)
    }

    /// The address of the live cell-table object word `w` refers to, or
    /// a jump to `fail` (not an object, a dead handle, a compact object).
    fn word_object(&mut self, w: V, fail: Block) -> V {
        let o = self.tx.obj_layout().expect("objects need the layout");
        let is_obj = self.tx.w_has_tag(w, L::TAG_OBJECT);
        self.tx.guard(is_obj, fail);
        let (index, generation) = self.tx.word_handle(w);
        self.tx.cell_at(
            &o,
            index,
            generation,
            oxide_js_vm::jit::CELL_OBJECT,
            o.l.object,
            fail,
            None,
        )
    }

    /// The address of dense element `i` (an `i64`) of a view at `base`.
    fn dense_addr(&mut self, base: V, i: V) -> V {
        let byte = self.tx.b.ins().imul_imm_s(i, L::SIZE as i64);
        self.tx.b.ins().iadd(base, byte)
    }

    /// `Op::TypedView` of word `w`: the address of element 0, or a jump
    /// to `fail`.
    fn typed_view(&mut self, w: V, fail: Block) -> V {
        let o = self.tx.obj_layout().expect("typed arrays need the layout");
        let icl = o.ic.expect("typed arrays need the inline-cache layout");
        let ob = self.word_object(w, fail);
        let k = self
            .tx
            .b
            .ins()
            .uload8(types::I32, mem(), ob, o.l.kind as i32);
        let ta = self
            .tx
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::TYPED_ARRAY));
        self.tx.guard(ta, fail);
        self.tx.typed_view(&o, &icl, ob, fail)
    }

    /// The element index `idx` (an `Int32` or `Float64` value) of a view
    /// of `len` (an `i32`) elements as an `i64`; with `bounds`, a jump to
    /// `fail` unless it is an integral value in `[0, len)` (without, a pass
    /// proved that).
    fn view_index(&mut self, idx: ValueId, len: V, bounds: bool, fail: Block) -> V {
        let v = self.val(idx);
        let int = self.g.inst(idx).rep == Rep::Int32;
        let b = &mut self.tx;
        let i = if int {
            // Unsigned: a negative index is above any length.
            b.b.ins().uextend(types::I64, v)
        } else {
            let i = b.b.ins().fcvt_to_sint_sat(types::I64, v);
            if bounds {
                let back = b.b.ins().fcvt_from_sint(types::F64, i);
                let exact = b.b.ins().fcmp(FloatCC::Equal, back, v);
                b.guard(exact, fail);
            }
            i
        };
        if bounds {
            let l = b.b.ins().uextend(types::I64, len);
            let inb = b.b.ins().icmp(IntCC::UnsignedLessThan, i, l);
            b.guard(inb, fail);
        }
        i
    }

    /// The load of element `i` (an `i64` in bounds) of the view at `base`
    /// with kind `tk`: an `i32` (`int`: the int32 element kinds; others
    /// jump to `fail`) or an `f64` (NaNs canonicalized).
    fn typed_load_at(&mut self, int: bool, base: V, tk: V, i: V, fail: Block) -> V {
        let tx = &mut self.tx;
        let done = tx.b.create_block();
        let r =
            tx.b.append_block_param(done, if int { types::I32 } else { types::F64 });
        let blocks: Vec<Block> = KINDS.iter().map(|_| tx.b.create_block()).collect();
        tx.kind_switch(tk, &blocks, fail);
        for (n, kind) in KINDS.iter().enumerate() {
            tx.b.switch_to_block(blocks[n]);
            let Some((ty, signed)) = *kind else {
                tx.b.ins().jump(fail, &[]);
                continue;
            };
            if int && (ty.is_float() || (ty.bits() == 32 && !signed)) {
                tx.b.ins().jump(fail, &[]);
                continue;
            }
            let at =
                tx.b.ins()
                    .ishl_imm_s(i, i64::from(ty.bytes().trailing_zeros()));
            let addr = tx.b.ins().iadd(base, at);
            let x = element_load(tx, ty, signed, int, addr);
            tx.b.ins().jump(done, &[BlockArg::Value(x)]);
        }
        tx.b.switch_to_block(done);
        r
    }

    /// The store of Number `f` (an `f64`) into element `i` (an `i64` in
    /// bounds) of the view at `base` with kind `tk`.
    fn typed_store_at(&mut self, base: V, tk: V, i: V, f: V, fail: Block) {
        let blocks: Vec<Block> = KINDS.iter().map(|_| self.tx.b.create_block()).collect();
        self.tx.kind_switch(tk, &blocks, fail);
        let cont = self.tx.b.create_block();
        for (n, kind) in KINDS.iter().enumerate() {
            self.tx.b.switch_to_block(blocks[n]);
            let Some((ty, _)) = *kind else {
                self.tx.b.ins().jump(fail, &[]);
                continue;
            };
            let at = self
                .tx
                .b
                .ins()
                .ishl_imm_s(i, i64::from(ty.bytes().trailing_zeros()));
            let addr = self.tx.b.ins().iadd(base, at);
            element_store(&mut self.tx, n, ty, f, addr);
            self.tx.b.ins().jump(cont, &[]);
        }
        self.tx.b.switch_to_block(cont);
    }

    /// `Op::CheckIvBounds` (operands `p0`, `bound`, `q0`, the length,
    /// `inv`), in `f64` arithmetic (exact for the integers that pass):
    /// jumps to `fail` unless `p0` is integral and either the loop runs no
    /// iteration or `q0` and `inv` are small integers and every index
    /// `q0 + inv + step * t + k` of the iterations `t` in `0..=tmax` it may
    /// run is in `[0, length)`.
    #[allow(clippy::too_many_arguments)]
    fn check_iv_bounds(
        &mut self,
        args: &[ValueId],
        cmp: Cmp,
        dec: bool,
        step: i32,
        k: i32,
        fail: Block,
    ) {
        let f = |lo: &mut Self, v: ValueId| -> (V, bool) {
            let x = lo.val(v);
            if lo.g.inst(v).rep == Rep::Int32 {
                (lo.tx.b.ins().fcvt_from_sint(types::F64, x), true)
            } else {
                (x, false)
            }
        };
        let (p0, p_int) = f(self, args[0]);
        let (bound, _) = f(self, args[1]);
        let (q0, q_int) = f(self, args[2]);
        let (len, _) = f(self, args[3]);
        let (inv, inv_int) = f(self, args[4]);
        macro_rules! ins {
            () => {
                self.tx.b.ins()
            };
        }
        // Integral `p0` and `q0` (false for NaN and the infinities' checks
        // below fail anyway).
        let integral = |lo: &mut Self, x: V| {
            let t = lo.tx.b.ins().trunc(x);
            lo.tx.b.ins().fcmp(FloatCC::Equal, t, x)
        };
        let mut ok = ins!().iconst(types::I8, 1);
        if !p_int {
            let c = integral(self, p0);
            ok = ins!().band(ok, c);
        }
        // Integral and small `q0` and `inv`, and a small `p0`: the loop's
        // double additions of them are exact (a double `p` of 2^53 would
        // stop counting while another induction variable goes on).
        let lim = ins!().f64const(2_147_483_648.0);
        let mut small = ins!().iconst(types::I8, 1);
        for (x, int) in [(q0, q_int), (inv, inv_int), (p0, p_int)] {
            if int {
                continue;
            }
            let c = integral(self, x);
            let a = ins!().fabs(x);
            let s = ins!().fcmp(FloatCC::LessThan, a, lim);
            let c = ins!().band(c, s);
            small = ins!().band(small, c);
        }
        // The last iteration `tmax` (for an integral `p0`).
        let one = ins!().f64const(1.0);
        let tmax = match (dec, cmp) {
            (false, Cmp::Lt) => {
                let c = ins!().ceil(bound);
                let c = ins!().fsub(c, one);
                ins!().fsub(c, p0)
            }
            (false, _) => {
                let c = ins!().floor(bound);
                ins!().fsub(c, p0)
            }
            (true, Cmp::Gt) => {
                let c = ins!().floor(bound);
                let c = ins!().fsub(p0, c);
                ins!().fsub(c, one)
            }
            (true, _) => {
                let c = ins!().ceil(bound);
                ins!().fsub(p0, c)
            }
        };
        let zero = ins!().f64const(0.0);
        // No iteration: `tmax < 0`, or NaN (a NaN bound fails every test).
        let runs = ins!().fcmp(FloatCC::GreaterThanOrEqual, tmax, zero);
        let kf = ins!().f64const(f64::from(k));
        let sf = ins!().f64const(f64::from(step));
        let qa = ins!().fadd(q0, inv);
        let qa = ins!().fadd(qa, kf);
        let span = ins!().fmul(sf, tmax);
        let qb = ins!().fadd(qa, span);
        let (lo_q, hi_q) = if step > 0 { (qa, qb) } else { (qb, qa) };
        let above = ins!().fcmp(FloatCC::GreaterThanOrEqual, lo_q, zero);
        let below = ins!().fcmp(FloatCC::LessThan, hi_q, len);
        let inb = ins!().band(above, below);
        let skip = ins!().bxor_imm_s(runs, 1);
        let inb = ins!().band(inb, small);
        let body_ok = ins!().bor(skip, inb);
        let ok = ins!().band(ok, body_ok);
        self.tx.guard(ok, fail);
    }

    /// opt1's typed-array load: an `i32` (`int`: the int32 element kinds;
    /// others jump to `fail`) or an `f64` (NaNs canonicalized).
    fn typed_load(&mut self, reg: u32, int: bool, idx: ValueId, fail: Block) -> V {
        let (tk, addr) = self.typed_element(reg, idx, fail);
        let tx = &mut self.tx;
        let done = tx.b.create_block();
        let r =
            tx.b.append_block_param(done, if int { types::I32 } else { types::F64 });
        let blocks: Vec<Block> = KINDS.iter().map(|_| tx.b.create_block()).collect();
        tx.kind_switch(tk, &blocks, fail);
        for (n, kind) in KINDS.iter().enumerate() {
            tx.b.switch_to_block(blocks[n]);
            let Some((ty, signed)) = *kind else {
                tx.b.ins().jump(fail, &[]);
                continue;
            };
            if int && (ty.is_float() || (ty.bits() == 32 && !signed)) {
                // Uint32 and floats are not int32s.
                tx.b.ins().jump(fail, &[]);
                continue;
            }
            let x = element_load(tx, ty, signed, int, addr);
            tx.b.ins().jump(done, &[BlockArg::Value(x)]);
        }
        tx.b.switch_to_block(done);
        r
    }

    /// opt1's typed-array store of the Number `x` (an `f64`).
    fn typed_store(&mut self, reg: u32, idx: ValueId, x: ValueId, fail: Block) {
        let f = self.val(x);
        let (tk, addr) = self.typed_element(reg, idx, fail);
        let blocks: Vec<Block> = KINDS.iter().map(|_| self.tx.b.create_block()).collect();
        self.tx.kind_switch(tk, &blocks, fail);
        let cont = self.tx.b.create_block();
        for (n, kind) in KINDS.iter().enumerate() {
            self.tx.b.switch_to_block(blocks[n]);
            let Some((ty, _)) = *kind else {
                self.tx.b.ins().jump(fail, &[]);
                continue;
            };
            element_store(&mut self.tx, n, ty, f, addr);
            self.tx.b.ins().jump(cont, &[]);
        }
        self.tx.b.switch_to_block(cont);
    }

    /// The named load through the inline-cache site at address `site`,
    /// read at run time (own data at `depth` 0, with the site's polymorphic
    /// entries, else prototype data `depth` levels up) of object word `w`,
    /// from the current block: jumps to `done` with the property's word,
    /// or with the hole on any miss.
    fn site_or_hole(&mut self, w: V, site: i64, depth: u8, done: Block) {
        let o = self.tx.obj_layout().expect("field loads need the layout");
        let miss = self.tx.cold_block();
        let ra = self.tx.spill(w, 0);
        let sv = self.tx.b.ins().iconst(types::I64, site);
        let va = if depth > 0 {
            self.tx.proto_data_slot(&o, ra, sv, depth as usize, miss)
        } else {
            self.tx.own_data_slot(&o, ra, sv, miss, None)
        };
        let x = self.tx.load_word(va);
        self.tx.b.ins().jump(done, &[BlockArg::Value(x)]);
        self.tx.b.switch_to_block(miss);
        if depth == 0 {
            // The site's polymorphic own-data entries (`w1..=3`, head
            // words; only while the head is an own data property: other
            // kinds use those words otherwise).
            let none = self.tx.cold_block();
            let head = self.tx.b.ins().load(types::I64, mem(), sv, 0);
            let k = self.tx.b.ins().ushr_imm_s(head, 32);
            let k = self.tx.b.ins().band_imm_s(k, 0xff);
            let own = self.tx.b.ins().icmp_imm_s(
                IntCC::Equal,
                k,
                i64::from(oxide_js_vm::ic::kind::OWN_DATA),
            );
            self.tx.guard(own, none);
            for e in 1..=oxide_js_vm::ic::PIC_ENTRIES {
                let next = self.tx.cold_block();
                let ev = self.tx.b.ins().iadd_imm_s(sv, 8 * e as i64);
                let va = self.tx.own_data_slot(&o, ra, ev, next, None);
                let x = self.tx.load_word(va);
                self.tx.b.ins().jump(done, &[BlockArg::Value(x)]);
                self.tx.b.switch_to_block(next);
            }
            self.tx.b.ins().jump(none, &[]);
            self.tx.b.switch_to_block(none);
        }
        let hole = self.tx.b.ins().iconst(types::I64, L::EMPTY as i64);
        self.tx.b.ins().jump(done, &[BlockArg::Value(hole)]);
    }

    /// A block taking the result of a hit-or-miss fast path: `(hit
    /// continuation's join block, miss block)`; the join's parameter is the
    /// result (`ty`).
    fn hit_miss(&mut self, ty: cranelift_codegen::ir::Type) -> (Block, Block, V) {
        let done = self.tx.b.create_block();
        let r = self.tx.b.append_block_param(done, ty);
        let miss = self.tx.cold_block();
        (done, miss, r)
    }

    /// opt1's numeric `SetNamed` (an own data property through the site,
    /// read at run time): 1 if it stored, 0 on a miss.
    fn store_named_own_num(&mut self, reg: u32, ic: u32, x: ValueId) -> V {
        let o = self.tx.obj_layout().expect("field stores need the layout");
        let site = self.tx.code.ic_addr(ic).expect("checked by the builder");
        let xv = self.val(x);
        let bx = boxing(self.g.inst(x).rep).expect("a Number");
        let (done, miss, r) = self.hit_miss(types::I8);
        let site = self.tx.b.ins().iconst(types::I64, site);
        let ra = self.tx.reg_addr(reg);
        let va = self.tx.own_data_slot(&o, ra, site, miss, None);
        self.tx.store_boxed(va, xv, bx);
        let one = self.tx.b.ins().iconst(types::I8, 1);
        self.tx.b.ins().jump(done, &[BlockArg::Value(one)]);
        self.tx.b.switch_to_block(miss);
        let zero = self.tx.b.ins().iconst(types::I8, 0);
        self.tx.b.ins().jump(done, &[BlockArg::Value(zero)]);
        self.tx.b.switch_to_block(done);
        r
    }

    /// opt1's dense element load: the present element at `idx` of the
    /// ordinary object or Array in register `reg`, or the hole word.
    fn load_dense(&mut self, reg: u32, idx: ValueId) -> V {
        let (done, miss, r) = self.hit_miss(types::I64);
        let i = self.index_i64(idx, miss);
        let ra = self.tx.reg_addr(reg);
        self.load_dense_at(ra, i, done, miss);
        r
    }

    /// `Op::LoadElementV`: the present dense element of object word `ob`
    /// at key word `k` (an index Number), with `typed` an in-bounds element
    /// of a typed array, or the hole word.
    fn load_element_v(&mut self, ob: V, k: V, site: i64, typed: bool) -> V {
        let (done, miss, r) = self.hit_miss(types::I64);
        let f = self.tx.word_to_number(k, Some(miss));
        let i = self.f64_index(f, miss);
        let ra = self.tx.spill(ob, 0);
        self.load_dense_at(ra, i, done, miss);
        // A miss: the frame-free helper (holes, indexes past the elements,
        // string keys).
        let hit = self
            .tx
            .b
            .ins()
            .icmp_imm_s(IntCC::NotEqual, r, L::EMPTY as i64);
        let slow = self.tx.cold_block();
        let fin = self.tx.b.create_block();
        let out = self.tx.b.append_block_param(fin, types::I64);
        self.tx
            .b
            .ins()
            .brif(hit, fin, &[BlockArg::Value(r)], slow, &[]);
        self.tx.b.switch_to_block(slow);
        if typed && let Some(icl) = self.tx.obj_layout().and_then(|o| o.ic) {
            // A typed array's element (design-jsir.md §14.32): as the
            // baseline's keyed load, without a helper call.
            let o = self.tx.obj_layout().expect("checked");
            let helper = self.tx.cold_block();
            let f = self.tx.word_to_number(k, Some(helper));
            let i = self.f64_index(f, helper);
            let obj = self.word_object(ob, helper);
            let kind = self
                .tx
                .b
                .ins()
                .uload8(types::I32, mem(), obj, o.l.kind as i32);
            let ta =
                self.tx
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::Equal, kind, i64::from(kind_tags::TYPED_ARRAY));
            self.tx.guard(ta, helper);
            let (tk, addr) = self.tx.typed_element(&o, &icl, obj, i, helper);
            let blocks: Vec<Block> = KINDS.iter().map(|_| self.tx.b.create_block()).collect();
            self.tx.kind_switch(tk, &blocks, helper);
            for (n, kind) in KINDS.iter().enumerate() {
                self.tx.b.switch_to_block(blocks[n]);
                let Some((ty, signed)) = *kind else {
                    self.tx.b.ins().jump(helper, &[]);
                    continue;
                };
                let x = element_load(&mut self.tx, ty, signed, false, addr);
                let w = self.tx.b.ins().bitcast(types::I64, MemFlagsData::new(), x);
                self.tx.b.ins().jump(fin, &[BlockArg::Value(w)]);
            }
            self.tx.b.switch_to_block(helper);
        }
        let oa = self.tx.spill(ob, 0);
        let ka = self.tx.spill(k, 1);
        let s = self.tx.b.ins().iconst(types::I64, site);
        let w = self.tx.call_keyed_v(false, oa, ka, s);
        self.tx.b.ins().jump(fin, &[BlockArg::Value(w)]);
        self.tx.b.switch_to_block(fin);
        out
    }

    /// `Op::StoreElementV`: [`Lower::store_dense`] of value word `x` into
    /// object word `ob` at key word `k`: 1 if it stored, 0 on a miss.
    fn store_element_v(&mut self, ob: V, k: V, x: V) -> V {
        let (done, miss, r) = self.hit_miss(types::I8);
        let f = self.tx.word_to_number(k, Some(miss));
        let i = self.f64_index(f, miss);
        let ra = self.tx.spill(ob, 0);
        let xa = self.tx.spill(x, 1);
        self.store_dense_at(ra, i, None, xa, done, miss);
        // A miss: the frame-free helper (appends).
        let slow = self.tx.cold_block();
        let fin = self.tx.b.create_block();
        let out = self.tx.b.append_block_param(fin, types::I8);
        self.tx
            .b
            .ins()
            .brif(r, fin, &[BlockArg::Value(r)], slow, &[]);
        self.tx.b.switch_to_block(slow);
        let oa = self.tx.spill(ob, 0);
        let xa = self.tx.spill(x, 1);
        let ka = self.tx.spill(k, 2);
        let w = self.tx.call_keyed_v(true, oa, ka, xa);
        let ok = self.tx.b.ins().icmp_imm_s(IntCC::NotEqual, w, 0);
        self.tx.b.ins().jump(fin, &[BlockArg::Value(ok)]);
        self.tx.b.switch_to_block(fin);
        out
    }

    /// Equality operator `op` of words `x` and `y` (`Op::EqWords`): the
    /// Boolean word, or the hole for the cases the VM decides.
    fn eq_words(&mut self, op: BinOp, x: V, y: V) -> V {
        let neg = matches!(op, BinOp::NotEq | BinOp::StrictNotEq);
        let xa = self.tx.spill(x, 0);
        let ya = self.tx.spill(y, 1);
        let res = self.tx.b.create_block();
        let r = self.tx.b.append_block_param(res, types::I64);
        let done = self.tx.b.create_block();
        let c = self.tx.b.append_block_param(done, types::I8);
        let generic = self.tx.b.create_block();
        let slow = self.tx.cold_block();
        // Two Numbers: a float compare (NaN is unequal to itself).
        let xf = self.tx.checked_number(xa, generic);
        let yf = self.tx.checked_number(ya, generic);
        let cc = if neg {
            FloatCC::NotEqual
        } else {
            FloatCC::Equal
        };
        let c0 = self.tx.b.ins().fcmp(cc, xf, yf);
        self.tx.b.ins().jump(done, &[BlockArg::Value(c0)]);
        self.tx.b.switch_to_block(generic);
        self.tx.eq_generic(op, xa, ya, done, slow);
        self.tx.b.switch_to_block(slow);
        let hole = self.tx.b.ins().iconst(types::I64, L::EMPTY as i64);
        self.tx.b.ins().jump(res, &[BlockArg::Value(hole)]);
        self.tx.b.switch_to_block(done);
        let w = self.tx.b.ins().uextend(types::I64, c);
        let w = self.tx.b.ins().bor_imm_s(w, L::FALSE as i64);
        self.tx.b.ins().jump(res, &[BlockArg::Value(w)]);
        self.tx.b.switch_to_block(res);
        r
    }

    /// The array index `f` (an `f64`) as an `i64`, or a jump to `fail`
    /// (negative, not integral).
    fn f64_index(&mut self, f: V, fail: Block) -> V {
        let b = &mut self.tx;
        let i = b.b.ins().fcvt_to_sint_sat(types::I64, f);
        let back = b.b.ins().fcvt_from_sint(types::F64, i);
        let exact = b.b.ins().fcmp(FloatCC::Equal, back, f);
        let nonneg = b.b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, i, 0);
        let ok = b.b.ins().band(exact, nonneg);
        b.guard(ok, fail);
        i
    }

    /// The dense element load of [`Lower::load_dense`] of the object at
    /// address `ra` at index `i`: jumps to `done` with the element, or with
    /// the hole from `miss` (filled here).
    fn load_dense_at(&mut self, ra: V, i: V, done: Block, miss: Block) {
        let o = self.tx.obj_layout().expect("elements need the layout");
        let ob = self.tx.value_object(&o, ra, miss, None);
        let k = self
            .tx
            .b
            .ins()
            .uload8(types::I32, mem(), ob, o.l.kind as i32);
        let ord = self
            .tx
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::ORDINARY));
        let arr = self
            .tx
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::ARRAY));
        let plain = self.tx.b.ins().bor(ord, arr);
        self.tx.guard(plain, miss);
        let e = self.tx.dense_element(&o, ob, i, miss);
        let w = self.tx.load_word(e);
        self.tx.b.ins().jump(done, &[BlockArg::Value(w)]);
        self.tx.b.switch_to_block(miss);
        let hole = self.tx.b.ins().iconst(types::I64, L::EMPTY as i64);
        self.tx.b.ins().jump(done, &[BlockArg::Value(hole)]);
        self.tx.b.switch_to_block(done);
    }

    /// opt1's dense element store into an existing element below an
    /// extensible Array's length: 1 if it stored, 0 on a miss. A tagged
    /// value is the accumulator in `Vm::acc` (the write barrier is checked
    /// against it).
    fn store_dense(&mut self, reg: u32, idx: ValueId, x: ValueId) -> V {
        let (done, miss, r) = self.hit_miss(types::I8);
        let i = self.index_i64(idx, miss);
        let bx = boxing(self.g.inst(x).rep).map(|b| (self.val(x), b));
        let acc = self.tx.acc_addr();
        let ra = self.tx.reg_addr(reg);
        self.store_dense_at(ra, i, bx, acc, done, miss);
        r
    }

    /// The dense element store of [`Lower::store_dense`] into the object
    /// at address `ra` at index `i` of the unboxed Number `bx`, or else the
    /// value at address `xa`: jumps to `done` with 1, or with 0 from `miss`
    /// (filled here).
    fn store_dense_at(
        &mut self,
        ra: V,
        i: V,
        bx: Option<(V, Boxing)>,
        xa: V,
        done: Block,
        miss: Block,
    ) {
        let o = self.tx.obj_layout().expect("elements need the layout");
        let stored = bx.is_none().then_some(xa);
        let ob = self.tx.value_object(&o, ra, miss, stored);
        let k = self
            .tx
            .b
            .ins()
            .uload8(types::I32, mem(), ob, o.l.kind as i32);
        let arr = self
            .tx
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, k, i64::from(kind_tags::ARRAY));
        self.tx.guard(arr, miss);
        let ext = self
            .tx
            .b
            .ins()
            .uload8(types::I32, mem(), ob, o.l.extensible as i32);
        let ext = self.tx.b.ins().icmp_imm_s(IntCC::NotEqual, ext, 0);
        let len = self
            .tx
            .b
            .ins()
            .load(types::I32, mem(), ob, (o.l.kind + o.l.array_length) as i32);
        let len = self.tx.b.ins().uextend(types::I64, len);
        let below = self.tx.b.ins().icmp(IntCC::UnsignedLessThan, i, len);
        let ok = self.tx.b.ins().band(ext, below);
        self.tx.guard(ok, miss);
        let e = self.tx.dense_element(&o, ob, i, miss);
        match bx {
            Some((v, bx)) => self.tx.store_boxed(e, v, bx),
            None => self.tx.copy_raw_out(e, xa),
        }
        let one = self.tx.b.ins().iconst(types::I8, 1);
        self.tx.b.ins().jump(done, &[BlockArg::Value(one)]);
        self.tx.b.switch_to_block(miss);
        let zero = self.tx.b.ins().iconst(types::I8, 0);
        self.tx.b.ins().jump(done, &[BlockArg::Value(zero)]);
        self.tx.b.switch_to_block(done);
    }

    /// The budget check of a back-edge to the header at `target`: the
    /// safepoint when the budget is used up; if it leaves compiled code
    /// (an interrupt, an exception), the state's values are written back.
    /// After bridge instruction `pc` (state `st`), if it may have run
    /// JavaScript and the code depends on stable shapes: the dependency
    /// check (design-jsir.md §7.4); if the code is no longer valid, the
    /// state is written and the interpreter continues at `resume`.
    fn after_js(&mut self, pc: u32, st: StateId, resume: u32) {
        if self.deps == 0 || crate::codegen::light(&self.tx.code.insns[pc as usize]) {
            return;
        }
        let out = self.tx.check_deps(self.deps);
        let cont = self.tx.b.current_block().expect("in a block");
        self.tx.b.switch_to_block(out);
        self.write_state(st);
        let p = self.tx.b.ins().iconst(types::I64, i64::from(resume));
        self.tx.b.ins().return_(&[p]);
        self.tx.b.switch_to_block(cont);
    }

    /// Stores `vals` in the extra root slots (design-jsir.md §6.2), in
    /// order, before a safepoint.
    fn store_roots(&mut self, vals: &[ValueId]) {
        let base = self.tx.code.num_regs;
        for (k, &x) in vals.iter().enumerate() {
            let w = self.val(x);
            self.tx.store_reg_word(base + k as u32, w);
        }
    }

    fn safepoint(&mut self, target: u32, st: StateId, v: ValueId) {
        let tx = &mut self.tx;
        let left = tx.ctx_load(types::I64, rt::OFF_BUDGET);
        let out = tx.b.ins().icmp_imm_s(IntCC::SignedLessThanOrEqual, left, 0);
        let sp = tx.cold_block();
        let cont = tx.b.create_block();
        tx.b.ins().brif(out, sp, &[], cont, &[]);
        tx.b.switch_to_block(sp);
        // The state's values go to the frame before the call: tagged values
        // not in their home slots must be scanned by a collection there
        // (home-slot store elision), and the frame is complete if the
        // safepoint leaves compiled code.
        self.write_state(st);
        if let Some(r) = self.g.roots.at.get(&v) {
            self.store_roots(r);
        }
        let tx = &mut self.tx;
        let r = tx.call_safepoint(target);
        let failed = tx.b.ins().icmp_imm_s(IntCC::SignedLessThan, r, 0);
        let leave = tx.cold_block();
        tx.b.ins().brif(failed, leave, &[], cont, &[]);
        tx.b.switch_to_block(leave);
        self.tx.b.ins().return_(&[r]);
        self.tx.b.switch_to_block(cont);
    }

    /// The bridge for instruction `pc`: the baseline's emitter with an
    /// explicit continuation. `next` continues with the next instruction
    /// (the caller fills it), `target` (if any) at the jump target.
    fn bridge(&mut self, pc: u32, next: Block, target: Option<Block>, st: StateId) {
        let exit_stores = self.exit_stores(st);
        self.tx.drv = Driver::Ext(Cont {
            next,
            target,
            exit_stores,
            depth: Some(self.depth),
            pending_exits: Vec::new(),
        });
        self.tx.emit(pc as usize);
        self.tx.fill_cont_exits();
    }

    fn term(&mut self, b: BlockId) {
        let g = self.g;
        self.tx.b.set_srcloc(loc(g.block(b).pc, LOC_CONTROL));
        match &g.block(b).term {
            Term::Unset => panic!("block {b:?} has no terminator"),
            Term::Jump(e) => self.jump(e),
            Term::Branch { cond, then, else_ } => {
                let c = self.val(*cond);
                let ta = self.args(then);
                let ea = self.args(else_);
                let (tb, eb) = (self.blocks[then.to.index()], self.blocks[else_.to.index()]);
                self.tx.b.ins().brif(c, tb, &ta, eb, &ea);
            }
            Term::Return { pc } => self.tx.exit_return(*pc as usize),
            Term::Leave(s) => {
                let f = self.forced_exit(*s);
                self.tx.b.ins().jump(f, &[]);
            }
            Term::Deopt(s) => {
                let f = self.exit(*s);
                self.tx.b.ins().jump(f, &[]);
            }
            Term::Bridge {
                pc,
                next,
                target,
                state,
            } => {
                if let Some(r) = g.roots.at_term.get(&b) {
                    self.store_roots(r);
                }
                let nb = self.tx.b.create_block();
                let tb = target.as_ref().map(|_| self.tx.b.create_block());
                self.bridge(*pc, nb, tb, *state);
                self.tx.b.switch_to_block(nb);
                self.after_js(*pc, *state, *pc + 1);
                match next {
                    Some(e) => self.jump(e),
                    // The instruction does not fall through: if a helper
                    // says otherwise, the interpreter continues.
                    None => self.tx.exit_at(*pc as usize + 1),
                }
                self.tx.drv = Driver::Pc;
                if let (Some(tb), Some(e)) = (tb, target) {
                    self.tx.b.switch_to_block(tb);
                    let t = crate::codegen::target(&self.tx.code.insns[*pc as usize])
                        .expect("a bridge with a target edge has a jump target");
                    self.after_js(*pc, *state, t);
                    self.jump(e);
                }
            }
        }
        self.tx.drv = Driver::Pc;
    }

    /// The exit of state `s`, whose callee frame `f` was inlined at the call
    /// at `s`'s pc (design-jsir.md §7.1 steps 1, 3–5): the caller's values
    /// to its frame, the callee's frame pushed (`h_push_virtual`, which
    /// records the reason), its registers and accumulator written, and the
    /// call finished from the callee's pc (`h_finish`); the exit code is
    /// the call's.
    fn inlined_exit(&mut self, s: StateId, reason: u32) {
        if self.needs_stub(s) {
            let r = self.materialize_stub(s, reason, None, true);
            self.tx.b.ins().return_(&[r]);
            return;
        }
        let st = self.g.state(s).clone();
        let (site, depth) = self.materialize(s, reason, None);
        let inner = st.inlined.last().expect("an inlined state");
        let r = self.tx.call_finish(site, depth, inner.resume_pc());
        let r = if st.inlined.len() > 1 {
            // A pc names where the frame below the innermost continues (its
            // pc is already that): not this function's frame, so the frame
            // stack changed (`EXIT_FRAMES`) for whoever runs this function.
            let b = &mut self.tx.b;
            let pc = b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, r, 0);
            let frames = b.ins().iconst(types::I64, oxide_js_vm::jit::EXIT_FRAMES);
            b.ins().select(pc, frames, r)
        } else {
            r
        };
        self.tx.b.ins().return_(&[r]);
    }

    /// Writes state `s`'s outermost values to the frame and pushes its
    /// inlined frames in order (`h_push_virtual`; the first push records
    /// `reason` against the function and the innermost callee), writing
    /// each one's registers and the innermost one's accumulator (`acc`, or
    /// the state's; neither: it is in the VM's accumulator). Returns the
    /// innermost frame's call site and the frame count; a failure to push
    /// returns its exit code from the function.
    fn materialize(&mut self, s: StateId, reason: u32, acc: Option<ValueId>) -> (i64, V) {
        let st = self.g.state(s).clone();
        self.write_state(s);
        let inner_slot = sink_inner_slot(&st);
        let mut last = None;
        for (k, f) in st.inlined.iter().enumerate() {
            let site = f
                .site
                .unwrap_or_else(|| self.tx.call_site_addr(st.pc as usize));
            let (r, c) = if k == 0 {
                (reason, inner_slot)
            } else {
                (crate::rt::FORCED_EXIT, 0)
            };
            let this = f.construct.map(|t| {
                let w = self.val(t);
                self.tx.spill(w, 0)
            });
            let depth = self.tx.call_push_virtual(site, r, c, this);
            let failed = self.tx.b.ins().icmp_imm_s(IntCC::SignedLessThan, depth, 0);
            let out = self.tx.cold_block();
            let pushed = self.tx.b.create_block();
            self.tx.b.ins().brif(failed, out, &[], pushed, &[]);
            self.tx.b.switch_to_block(out);
            self.tx.b.ins().return_(&[depth]);
            self.tx.b.switch_to_block(pushed);
            // The context block points at the callee's frame now.
            for (r, &v) in f.regs.iter().enumerate() {
                self.store_slot(Slot::Reg(r as u32), v);
            }
            last = Some((site, depth));
        }
        let inner = st.inlined.last().expect("an inlined state");
        if let Some(a) = acc.or(inner.acc) {
            self.store_slot(Slot::Acc, a);
        }
        last.expect("an inlined state")
    }

    /// Whether state `s`'s inlined frames are materialized through the
    /// shared helper: by default, and always for frames no call site
    /// describes (design-jsir.md §14.26).
    fn needs_stub(&self, s: StateId) -> bool {
        crate::inline::mat_stub() || self.g.state(s).inlined.iter().any(|f| f.push.is_some())
    }

    /// [`Lower::materialize`] through the shared helper (`rt::h_materialize`,
    /// design-jsir.md §14.26): state `s`'s outermost values written, its
    /// inlined frames' values not known when compiling stored into the
    /// materialization buffer, and one call with the frames' descriptor;
    /// `finish`: an exit (the helper finishes the innermost frame and
    /// returns the exit code), else 0 or an exit code with the frames
    /// pushed. `acc`: the innermost accumulator if not the state's.
    fn materialize_stub(
        &mut self,
        s: StateId,
        reason: u32,
        acc: Option<ValueId>,
        finish: bool,
    ) -> V {
        use crate::rt::{MatFrame, MatSrc};
        let st = self.g.state(s).clone();
        self.write_state(s);
        let mut buf: Vec<ValueId> = Vec::new();
        let mut src = |g: &Graph, v: ValueId| -> MatSrc {
            if let Op::ConstWord(w) = g.inst(v).op {
                return MatSrc::Word(w);
            }
            let k = match buf.iter().position(|&x| x == v) {
                Some(k) => k,
                None => {
                    buf.push(v);
                    buf.len() - 1
                }
            };
            MatSrc::Buf(k as u32)
        };
        let mut frames = Vec::new();
        for (k, f) in st.inlined.iter().enumerate() {
            let site = match (f.site, &f.push) {
                (_, Some(_)) => 0,
                (Some(s), None) => s,
                (None, None) => self.tx.call_site_addr(st.pc as usize),
            };
            let values = f.push.as_ref().map(|p| crate::rt::MatValues {
                func: src(self.g, p.func),
                this: src(self.g, p.this),
                args: p.args.iter().map(|&a| src(self.g, a)).collect(),
                setter: p.setter,
            });
            frames.push(MatFrame {
                site,
                construct: f.construct.map(|t| src(self.g, t)),
                regs: f.regs.iter().map(|&r| src(self.g, r)).collect(),
                call_pc: if k == 0 { st.pc } else { st.inlined[k - 1].pc },
                values,
            });
        }
        let inner = st.inlined.last().expect("an inlined state");
        let acc = acc.or(inner.acc).map(|a| src(self.g, a));
        let desc = crate::rt::add_mat_desc(crate::rt::MatDesc {
            slot: self.tx.fn_slot(),
            inner_slot: sink_inner_slot(&st),
            frames,
            acc,
            resume_pc: inner.resume_pc(),
        });
        let words = self.mat_words;
        for (k, &v) in buf.iter().enumerate() {
            let a = self.tx.mat_buf_addr(words, k as u32);
            self.store_at(a, v);
        }
        let b0 = self.tx.mat_buf_addr(words, 0);
        let mode = u64::from(reason) | if finish { crate::rt::MAT_FINISH } else { 0 };
        self.tx.call_materialize(desc, b0, mode)
    }

    /// Stores `v` (any representation) as a raw value at address `a`.
    fn store_at(&mut self, a: V, v: ValueId) {
        let d = self.g.inst(v);
        let (x, boxing) = match d.op {
            Op::BoxInt32 => (d.args[0], Some(Boxing::Int32)),
            Op::BoxFloat64 => (d.args[0], Some(Boxing::Float64)),
            Op::BoxBool => (d.args[0], Some(Boxing::Bool)),
            _ => (v, boxing(d.rep)),
        };
        let xv = self.val(x);
        match boxing {
            None => self.tx.store_word(a, xv),
            Some(bx) => self.tx.store_boxed(a, xv, bx),
        }
    }

    /// Callee instruction `pc` of the innermost inlined frame of state `s`
    /// run by the VM (`Op::ExecInlined`): the frames materialized with the
    /// callee's accumulator `acc`, the instruction run and the frames
    /// popped (`h_exec_inlined`); anything but a completed instruction
    /// leaves the function with its exit code (the frames stay).
    fn exec_inlined(&mut self, s: StateId, pc: u32, acc: ValueId) {
        let n = self.g.state(s).inlined.len();
        if self.needs_stub(s) {
            let r = self.materialize_stub(s, crate::rt::FORCED_EXIT, Some(acc), false);
            let bad = self.tx.b.ins().icmp_imm_s(IntCC::NotEqual, r, 0);
            let out = self.tx.cold_block();
            let cont = self.tx.b.create_block();
            self.tx.b.ins().brif(bad, out, &[], cont, &[]);
            self.tx.b.switch_to_block(out);
            self.tx.b.ins().return_(&[r]);
            self.tx.b.switch_to_block(cont);
        } else {
            self.materialize(s, crate::rt::FORCED_EXIT, Some(acc));
        }
        let r = self.tx.call_exec_inlined(pc, n);
        let bad = self.tx.b.ins().icmp_imm_s(IntCC::NotEqual, r, 0);
        let out = self.tx.cold_block();
        let cont = self.tx.b.create_block();
        self.tx.b.ins().brif(bad, out, &[], cont, &[]);
        self.tx.b.switch_to_block(out);
        self.tx.b.ins().return_(&[r]);
        self.tx.b.switch_to_block(cont);
    }

    /// The `Call` at callee pc `pc` of state `s`'s innermost inlined frame
    /// with lazy inlined frames (`Op::CallLazy`, design-jsir.md §14.25):
    /// the inlined frames' functions and arguments go to the slots above
    /// the root slots (descriptor `desc` says where), the call's operands
    /// after them; the callee's frame is pushed from call site `site`'s
    /// template and entered directly, with the frame's virtual-frames word
    /// set. When the template's guards fail, the VM runs the call with the
    /// frames still described (`rt::h_call_lazy`); an exception leaves the
    /// function from the compiled frame (the inlined callees have no
    /// handlers). Continues with the result in the VM's accumulator.
    /// `ways` > 0: `site` is an `rt::LazySites` (design-jsir.md §14.26).
    fn call_lazy(
        &mut self,
        s: StateId,
        site: i64,
        ways: usize,
        desc: u32,
        argc: u32,
        args: &[ValueId],
    ) {
        let base = self.tx.code.num_regs + self.g.roots.slots;
        let n = argc as usize;
        let levels = &args[3 + n..];
        for (k, &x) in levels.iter().enumerate() {
            let w = self.val(x);
            self.tx.store_reg_word(base + k as u32, w);
        }
        let s0 = base + levels.len() as u32;
        for (k, &x) in args[1..3 + n].iter().enumerate() {
            let w = self.val(x);
            self.tx.store_reg_word(s0 + k as u32, w);
        }
        let slow = self.tx.cold_block();
        let done = self.tx.b.create_block();
        let outer = self.g.state(s).pc;
        let virt = (i64::from(base) << 32) | i64::from(desc);
        let levels = self.g.state(s).inlined.len() as u32;
        if let Some(o) = self.tx.obj_layout() {
            if crate::stats_enabled() {
                self.tx.count_lazy_call();
            }
            let (finish, r, depth) = self.tx.call_lazy_fast(
                &o,
                site,
                ways,
                s0,
                s0 + 1,
                s0 + 2,
                argc,
                outer as usize,
                virt,
                i64::from(levels),
                slow,
            );
            self.tx.b.ins().jump(done, &[]);
            self.tx.b.switch_to_block(finish);
            let r2 = self.tx.call_finish_lazy(depth, r, outer, levels);
            let bad = self.tx.b.ins().icmp_imm_s(IntCC::NotEqual, r2, 0);
            let out = self.tx.cold_block();
            self.tx.b.ins().brif(bad, out, &[], done, &[]);
            self.tx.b.switch_to_block(out);
            // An exception: the compiled frame's values, for its handler.
            self.write_state(s);
            self.tx.b.ins().return_(&[r2]);
        } else {
            self.tx.b.ins().jump(slow, &[]);
        }
        // The template did not fit: the call through the VM (the site's
        // template refreshed), still with lazy frames; a callee that is not
        // callable gets the frames materialized (for the VM's error).
        self.tx.b.switch_to_block(slow);
        let r = self
            .tx
            .call_call_lazy(site, ways, s0, argc, outer, levels, virt);
        let ok = self.tx.b.ins().icmp_imm_s(IntCC::Equal, r, 0);
        let not_ok = self.tx.cold_block();
        self.tx.b.ins().brif(ok, done, &[], not_ok, &[]);
        // An exception (a callee that is not callable included: the VM
        // names it after the innermost virtual frame's call).
        self.tx.b.switch_to_block(not_ok);
        self.write_state(s);
        self.tx.b.ins().return_(&[r]);
        self.tx.b.switch_to_block(done);
    }

    /// The direct call of a WebAssembly function (`Op::CallWasm`, the
    /// `wasm::jscall::WasmDirect` at `site`, signature `sig`) at state `s`
    /// with operands `args`: the inlined frames' values go to the slots
    /// above the root slots (descriptor `desc`, as for
    /// [`Lower::call_lazy`]), the converted arguments to the argument
    /// slots, then `rt::h_call_wasm`; an exception leaves the function from
    /// the compiled frame. The result as the operation's representation.
    fn call_wasm(&mut self, s: StateId, site: i64, desc: u32, sig: u32, args: &[ValueId]) -> V {
        use super::graph::{SIG_F32, SIG_F64, SIG_I32, sig_param, sig_params, sig_result};
        let np = sig_params(sig);
        let nchain = args.len() - np;
        let base = self.tx.code.num_regs + self.g.roots.slots;
        for (k, &x) in args[..nchain].iter().enumerate() {
            let w = self.val(x);
            self.tx.store_reg_word(base + k as u32, w);
        }
        let slots = self.tx.wasm_slots();
        for i in 0..np {
            let x = self.val(args[nchain + i]);
            let b = &mut self.tx.b;
            let w = match sig_param(sig, i) {
                SIG_I32 => b.ins().uextend(types::I64, x),
                SIG_F32 => {
                    let f = b.ins().fdemote(types::F32, x);
                    let bits = b.ins().bitcast(types::I32, MemFlagsData::new(), f);
                    b.ins().uextend(types::I64, bits)
                }
                _ => b.ins().bitcast(types::I64, MemFlagsData::new(), x),
            };
            b.ins().store(mem(), w, slots, (8 * i) as i32);
        }
        let st = self.g.state(s);
        let outer = st.pc;
        let levels = st.inlined.len() as u32;
        let virt = (i64::from(base) << 32) | i64::from(desc);
        let r = self.tx.call_call_wasm(site, slots, outer, levels, virt);
        let ok = self.tx.b.ins().icmp_imm_s(IntCC::Equal, r, 0);
        let done = self.tx.b.create_block();
        let thrown = self.tx.cold_block();
        self.tx.b.ins().brif(ok, done, &[], thrown, &[]);
        // An exception (a trap included): the compiled frame's values, for
        // its handler (the inlined callees have none).
        self.tx.b.switch_to_block(thrown);
        self.write_state(s);
        self.tx.b.ins().return_(&[r]);
        self.tx.b.switch_to_block(done);
        let b = &mut self.tx.b;
        match sig_result(sig) {
            SIG_I32 => b.ins().load(types::I32, mem(), slots, 0),
            SIG_F32 => {
                let f = b.ins().load(types::F32, mem(), slots, 0);
                let d = b.ins().fpromote(types::F64, f);
                self.tx.canonical_nan(d)
            }
            SIG_F64 => {
                let d = b.ins().load(types::F64, mem(), slots, 0);
                self.tx.canonical_nan(d)
            }
            _ => b.ins().iconst(types::I32, 0),
        }
    }

    /// Stores the result of `Op::CallWasm` `v` (signature `sig`) boxed into
    /// the VM's accumulator, where a `CallLazy`'s result is (for an exit
    /// through its state after the call).
    fn wasm_result_to_acc(&mut self, v: ValueId, sig: u32) {
        if super::graph::sig_result(sig) == 0 {
            let u = self.tx.b.ins().iconst(types::I64, L::UNDEFINED as i64);
            let a = self.slot_addr(Slot::Acc);
            self.tx.store_word(a, u);
        } else {
            self.store_slot(Slot::Acc, v);
        }
    }

    /// The `GetNamed` / `SetNamed` (`set`) at callee pc `pc` of state `s`'s
    /// innermost inlined frame through inline-cache site `site` with lazy
    /// inlined frames (`Op::CallLazy` of kind `LAZY_GET` / `LAZY_SET`,
    /// design-jsir.md §14.25): the frames' functions and arguments go to
    /// the slots above the root slots, then `rt::h_accessor_lazy` runs the
    /// site's accessor (or data access) as a nested call. When the site does
    /// not apply, the frames are materialized and the VM runs the
    /// instruction; an exception leaves the function from the compiled frame.
    #[allow(clippy::too_many_arguments)]
    fn accessor_lazy(
        &mut self,
        s: StateId,
        pc: u32,
        site: i64,
        desc: u32,
        set: bool,
        strict: bool,
        name: i64,
        args: &[ValueId],
    ) {
        let base = self.tx.code.num_regs + self.g.roots.slots;
        for (k, &x) in args[3..].iter().enumerate() {
            let w = self.val(x);
            self.tx.store_reg_word(base + k as u32, w);
        }
        let virt = (i64::from(base) << 32) | i64::from(desc);
        let levels = self.g.state(s).inlined.len() as u32;
        let outer = self.g.state(s).pc;
        let (acc, recv) = (self.val(args[0]), self.val(args[1]));
        let r = self
            .tx
            .call_accessor_lazy(site, recv, acc, name, set, strict, outer, levels, virt);
        let done = self.tx.b.create_block();
        let ok = self.tx.b.ins().icmp_imm_s(IntCC::Equal, r, 0);
        let not_ok = self.tx.cold_block();
        self.tx.b.ins().brif(ok, done, &[], not_ok, &[]);
        self.tx.b.switch_to_block(not_ok);
        if !set {
            // Loads are always done (`[[Get]]` at worst): an exception.
            self.write_state(s);
            self.tx.b.ins().return_(&[r]);
            self.tx.b.switch_to_block(done);
            return;
        }
        let unhandled = self
            .tx
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, r, crate::rt::LAZY_UNHANDLED);
        let mat = self.tx.cold_block();
        let thrown = self.tx.cold_block();
        self.tx.b.ins().brif(unhandled, mat, &[], thrown, &[]);
        self.tx.b.switch_to_block(thrown);
        self.write_state(s);
        self.tx.b.ins().return_(&[r]);
        self.tx.b.switch_to_block(mat);
        self.exec_inlined(s, pc, args[0]);
        self.tx.b.ins().jump(done, &[]);
        self.tx.b.switch_to_block(done);
    }

    /// After an instruction of inlined code the VM ran (state `s`), if the
    /// code depends on stable shapes: the dependency check (design-jsir.md
    /// §7.4); if the code is no longer valid, it leaves through `s` (the
    /// frames materialized again, the innermost continuing after the
    /// instruction; nothing recorded: the code is already invalidated).
    fn after_js_inlined(&mut self, s: StateId) {
        if self.deps == 0 {
            return;
        }
        let out = self.tx.check_deps(self.deps);
        let cont = self.tx.b.current_block().expect("in a block");
        self.tx.b.switch_to_block(out);
        self.inlined_exit(s, crate::rt::FORCED_EXIT);
        self.tx.b.switch_to_block(cont);
    }

    /// Fills the deopt exits: the state's values to the frame, the reason,
    /// the pc (the interpreter runs the instruction again).
    fn fill_exits(&mut self) {
        let mut exits: Vec<(StateId, Block)> = self.exits.iter().map(|(&s, &b)| (s, b)).collect();
        exits.sort_by_key(|&(s, _)| s);
        for (s, blk) in exits {
            self.fill_exit(s, blk, false);
        }
        let mut forced: Vec<(StateId, Block)> = self.forced.iter().map(|(&s, &b)| (s, b)).collect();
        forced.sort_by_key(|&(s, _)| s);
        for (s, blk) in forced {
            self.fill_exit(s, blk, true);
        }
    }

    /// The exit of state `s` in block `blk`; `forced` (`OXJS_IR_DEOPT`):
    /// no reason is recorded and the code stays installed.
    fn fill_exit(&mut self, s: StateId, blk: Block, forced: bool) {
        self.tx.b.switch_to_block(blk);
        let bound = self.sink_objects(s);
        self.fill_exit_in(s, forced);
        for v in bound {
            self.vals[v.index()] = None;
        }
    }

    /// Materializes state `s`'s sunk allocations (design-jsir.md §5.4,
    /// `Vm::jit_materialize_receiver` through `rt::h_value_op`), contents
    /// before containers, and binds their placeholders to the objects for
    /// the exit's code. Allocation never collects, so the objects need no
    /// root until the exit writes them to frames. Returns the placeholders
    /// bound.
    fn sink_objects(&mut self, s: StateId) -> Vec<ValueId> {
        let sunk = self.g.state(s).sunk.clone();
        let words = self.mat_words;
        let mut bound = Vec::new();
        for o in &sunk {
            for (k, &x) in o.inputs.iter().enumerate() {
                let a = self.tx.mat_buf_addr(words, k as u32);
                self.store_at(a, x);
            }
            let n = o.slot_words();
            let base = o.inputs.len() as u32;
            for slot in 0..n as u32 {
                let a = self.tx.mat_buf_addr(words, base + slot);
                match o.fields.iter().find(|f| f.0 == slot) {
                    Some(&(_, x)) => self.store_at(a, x),
                    None => {
                        let u = self.tx.b.ins().iconst(types::I64, L::UNDEFINED as i64);
                        self.tx.store_word(a, u);
                    }
                }
            }
            let b0 = self.tx.mat_buf_addr(words, 0);
            let imm = ((n as u64) << 32) | u64::from(o.shape);
            let r = self
                .tx
                .call_value_op(rt::value_op::MATERIALIZE, imm, b0, b0);
            self.vals[o.v.index()] = Some(r);
            bound.push(o.v);
        }
        bound
    }

    /// [`Lower::fill_exit`] once the sunk allocations are bound.
    fn fill_exit_in(&mut self, s: StateId, forced: bool) {
        let st = self.g.state(s);
        self.tx.b.set_srcloc(loc(st.pc, LOC_EXIT));
        // `Before`: the interpreter runs the instruction again; `After` (a
        // check of a bridge's result, the exit after a bridge): it continues
        // after it.
        let resume = if st.mode == Mode::Before {
            st.pc
        } else {
            st.pc + 1
        };
        let reason = if forced {
            crate::rt::FORCED_EXIT
        } else {
            st.reason
        };
        if !st.inlined.is_empty() {
            self.inlined_exit(s, reason);
            return;
        }
        self.write_state(s);
        if !forced {
            self.tx.call_deopt(reason);
        }
        let p = self.tx.b.ins().iconst(types::I64, i64::from(resume));
        self.tx.b.ins().return_(&[p]);
    }

    /// The forced exit of state `s` (`OXJS_IR_DEOPT`).
    fn forced_exit(&mut self, s: StateId) -> Block {
        if let Some(&b) = self.forced.get(&s) {
            return b;
        }
        let b = self.tx.cold_block();
        self.forced.insert(s, b);
        b
    }

    /// The deopt-everywhere test before an operation with state `s`.
    fn tick(&mut self, s: StateId) {
        if let Some((_, n)) = self.deopt {
            let f = self.forced_exit(s);
            self.tx.deopt_tick(n, f);
        }
    }

    /// The root check after the safepoint or bridge `v` at `pc`.
    fn check_roots(&mut self, v: ValueId, pc: u32) {
        let Some(live) = self.roots.as_ref().and_then(|r| r.get(&v)).cloned() else {
            return;
        };
        for x in live {
            let w = self.val(x);
            self.tx.call_check_root(w, pc);
        }
    }
}

/// The tagged values live after each safepoint and bridge of `g` (for the
/// root check): used later as operands, by terminators or by frame states.
fn live_after_safepoints(g: &Graph) -> HashMap<ValueId, Vec<ValueId>> {
    use std::collections::HashSet;
    let n = g.blocks.len();
    let term_uses = |b: &super::graph::BlockData| -> Vec<ValueId> {
        let mut u = Vec::new();
        match &b.term {
            Term::Branch { cond, .. } => u.push(*cond),
            Term::Bridge { state, .. } | Term::Leave(state) | Term::Deopt(state) => {
                u.extend(g.state(*state).values())
            }
            _ => {}
        }
        for e in b.term.edges() {
            u.extend(e.args.iter().copied());
        }
        u
    };
    let inst_uses = |v: ValueId| -> Vec<ValueId> {
        let d = g.inst(v);
        let mut u = d.args.clone();
        if let Some(s) = d.state {
            u.extend(g.state(s).values());
        }
        u
    };
    let mut live_in: Vec<HashSet<ValueId>> = vec![HashSet::new(); n];
    let order = g.rpo();
    let mut changed = true;
    while changed {
        changed = false;
        for &b in order.iter().rev() {
            let bd = g.block(b);
            let mut live: HashSet<ValueId> = HashSet::new();
            for s in g.succs(b) {
                let params: HashSet<ValueId> = g.block(s).params.iter().copied().collect();
                live.extend(live_in[s.index()].iter().filter(|v| !params.contains(v)));
            }
            live.extend(term_uses(bd));
            for &v in bd.insts.iter().rev() {
                live.remove(&v);
                live.extend(inst_uses(v));
            }
            if live != live_in[b.index()] {
                live_in[b.index()] = live;
                changed = true;
            }
        }
    }
    let mut out = HashMap::new();
    for &b in &order {
        let bd = g.block(b);
        let mut live: HashSet<ValueId> = HashSet::new();
        for s in g.succs(b) {
            let params: HashSet<ValueId> = g.block(s).params.iter().copied().collect();
            live.extend(live_in[s.index()].iter().filter(|v| !params.contains(v)));
        }
        live.extend(term_uses(bd));
        for &v in bd.insts.iter().rev() {
            if g.inst(v).op.is_safepoint() {
                let mut l: Vec<ValueId> = live
                    .iter()
                    .copied()
                    .filter(|&x| g.inst(x).op.has_result() && g.inst(x).rep == Rep::Tagged)
                    .collect();
                l.sort();
                out.insert(v, l);
            }
            live.remove(&v);
            live.extend(inst_uses(v));
        }
    }
    out
}

/// The extra slots the calls out of inlined code with lazy frames of `g`
/// need above the root slots (design-jsir.md §14.25): the inlined frames'
/// functions and arguments, then the call's callee, `this` and arguments.
fn lazy_slots(g: &Graph) -> u32 {
    g.insts
        .iter()
        .filter_map(|d| match d.op {
            Op::CallLazy { .. } => Some(d.args.len() as u32 - 1),
            // The inlined frames' values (the converted arguments go to a
            // buffer of the machine frame).
            Op::CallWasm { sig, .. } => Some((d.args.len() - super::graph::sig_params(sig)) as u32),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}
