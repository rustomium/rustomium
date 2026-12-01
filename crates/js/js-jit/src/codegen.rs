//! Bytecode â†’ Cranelift IR, one block per instruction.
//!
//! The generated function has the signature `(ctx, pc) -> exit code` (see
//! [`crate::rt`]). It starts with a dispatch on `pc` (a jump table over all
//! instructions), so the interpreter can enter it at any instruction
//! boundary: at the start of a call, at a loop header, after a call
//! returned or at an exception handler. Each instruction reads and writes
//! the interpreter's registers in the VM's value stack and its accumulator
//! (no values are kept in machine registers across instructions), which is
//! what makes leaving compiled code at any instruction trivial.
//!
//! Inline: register moves, constants (numbers, and strings from the code
//! block's constant pool), Number arithmetic, comparisons (fused with a
//! following conditional jump), equality of any two values, `typeof` of
//! primitives, truthiness, bitwise operators on int32-sized operands,
//! jumps, and monomorphic own-property access (the `objects` module).
//! Everything else, and every guard failure, calls a helper: a fast helper
//! for object access, else [`Vm::jit_exec`](oxide_js_vm::Vm::jit_exec) or
//! a dedicated VM helper for that instruction.
//!
//! Only *leaders* (see [`run_lengths`]) are entry points, and helpers
//! return to their instruction's successors or straight out of the
//! function: a function-wide merge point (a shared exit or dispatch block)
//! makes Cranelift's register allocation super-linear in the function
//! size.

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{
    AbiParam, AliasRegionData, Block, BlockArg, Function, InstBuilder, JumpTableData, MemFlagsData,
    SigRef, Signature, Type, Value as V, types,
};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use oxide_js_bytecode::code::{
    BinOp, CodeBlock, Constant, Handler, InlineCache, Insn, JitInfo, UnOp,
};
use oxide_js_vm::value::{RawValue, Value, layout as L};

use crate::rt::{self, Helpers, ObjLayout};

mod calls;
mod elements;
mod globals;
mod inline;
mod objects;
mod opt;

const PTR: Type = types::I64;

/// 2^63: doubles with a smaller magnitude convert to i64 exactly
/// (truncated), which gives ToInt32 by keeping the low 32 bits.
const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;

/// The signature of compiled code.
pub(crate) fn entry_signature(cc: CallConv) -> Signature {
    let mut s = Signature::new(cc);
    s.params.push(AbiParam::new(PTR));
    s.params.push(AbiParam::new(types::I32));
    s.returns.push(AbiParam::new(types::I64));
    s
}

fn sig(cc: CallConv, params: &[Type], ret: Option<Type>) -> Signature {
    let mut s = Signature::new(cc);
    s.params.extend(params.iter().map(|&t| AbiParam::new(t)));
    s.returns.extend(ret.map(AbiParam::new));
    s
}

/// The right operand of a binary operator.
#[derive(Clone, Copy)]
enum Rhs {
    Acc,
    Reg(u32),
    Imm(i32),
}

/// What translation needs of a code block, copied out of it so that it
/// can be translated on a worker thread ([`CodeBlock`] is not `Send`):
/// the instructions, exception handlers and register count, the kind of
/// each constant, and the address of the inline-cache sites (the code
/// block, which owns them, outlives its compiled code: compiled code runs
/// only for frames of that code block).
pub(crate) struct Source {
    pub(crate) insns: Vec<Insn>,
    pub(crate) handlers: Vec<Handler>,
    pub(crate) num_regs: u32,
    pub(crate) consts: Vec<ConstKind>,
    /// Short string constants (property names), for the optimizing tier.
    pub(crate) strs: Vec<Option<String>>,
    ics: usize,
    /// Each inline-cache site's head word (see `oxide_js_vm::ic`) when the
    /// code was submitted for compilation.
    ic_heads: Vec<u64>,
    /// The interpreter's feedback per instruction (`JitInfo` bits) when
    /// the code was submitted, if it recorded any: paths an instruction
    /// never took are left out (they go through the VM).
    pub(crate) feedback: Option<Vec<u8>>,
}

/// The kind of a constant, for `LdaConst`.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ConstKind {
    Number(f64),
    /// A string, copied from the constant pool (see [`pool`]).
    String,
    Other,
}

impl Source {
    pub(crate) fn new(code: &CodeBlock) -> Source {
        Source {
            insns: code.insns.clone(),
            handlers: code.handlers.clone(),
            num_regs: code.num_regs,
            consts: code
                .consts
                .iter()
                .map(|c| match c {
                    Constant::Number(n) => ConstKind::Number(*n),
                    Constant::String(_) => ConstKind::String,
                    _ => ConstKind::Other,
                })
                .collect(),
            strs: code
                .consts
                .iter()
                .map(|c| match c {
                    Constant::String(s) if s.len() <= 24 => Some(s.to_rust_string()),
                    _ => None,
                })
                .collect(),
            ics: code.ics.as_ptr() as usize,
            ic_heads: code.ics.iter().map(|s| s.0[0].get()).collect(),
            feedback: if std::env::var_os("OXJS_JIT_NO_FEEDBACK").is_some() {
                None
            } else {
                code.jit.feedback()
            },
        }
    }

    /// Whether the instruction at `pc` may see case `bit`: true without
    /// feedback (code compiled before it ran, e.g. a threshold of 0) or
    /// if the instruction did not run while the code was watched, else
    /// whether the interpreter saw that case.
    pub(crate) fn may_see(&self, pc: usize, bit: u8) -> bool {
        self.feedback.as_ref().is_none_or(|f| {
            f.get(pc)
                .is_none_or(|&b| b & JitInfo::SEEN == 0 || b & bit != 0)
        })
    }

    /// The kind of site `i`'s head when the code was submitted.
    pub(crate) fn ic_kind(&self, i: u32) -> u8 {
        oxide_js_vm::ic::head_kind(self.ic_head(i))
    }

    /// Site `i`'s head word when the code was submitted.
    pub(crate) fn ic_head(&self, i: u32) -> u64 {
        self.ic_heads.get(i as usize).copied().unwrap_or(0)
    }

    /// The address of inline-cache site `i`.
    pub(crate) fn ic_addr(&self, i: u32) -> Option<i64> {
        let i = i as usize;
        (i < self.ic_heads.len())
            .then(|| (self.ics + i * std::mem::size_of::<InlineCache>()) as i64)
    }

    /// Whether the code can be compiled at all (see [`dynamic_scope`]).
    pub(crate) fn compilable(&self) -> bool {
        // Code that resolves names at run time (in a `with` statement or
        // in the scope of a sloppy direct `eval`) is compiled too: those
        // instructions go through the VM, the rest of the code (loops,
        // property accesses, calls) runs compiled. ARES-6 ML builds its
        // matrix operators with `eval`; left to the interpreter they were
        // 95% of its interpreted time.
        self.insns.len() < i32::MAX as usize
            && (self.num_regs as usize) < (i32::MAX as usize) / L::SIZE
    }
}

struct Tx<'a, 'b> {
    b: FunctionBuilder<'b>,
    code: &'a Source,
    helpers: &'a Helpers,
    /// The context block pointer (the function's first parameter).
    ctx: V,
    blocks: Vec<Block>,
    dispatch: Block,
    /// Exit for entries at instructions that are not leaders (from the
    /// dispatch only; other exits return directly, see [`Tx::resume`]).
    exit: Block,
    sig_exec: SigRef,
    sig_safepoint: SigRef,
    sig_truthy: SigRef,
    sig_drop: SigRef,
    sig_assign: SigRef,
    sig_prop: SigRef,
    sig_strict_eq: SigRef,
    sig_fast: SigRef,
    sig_call: SigRef,
    sig_entry: SigRef,
    sig_finish: SigRef,
    /// Address of the call sites and the site index of each `Call`.
    calls: i64,
    call_index: Vec<u32>,
    /// Run length (instructions up to the next leader) at each leader pc,
    /// 0 elsewhere (see [`run_lengths`]).
    runs: Vec<u32>,
    /// Address of the code block's constant pool (see [`pool`]).
    pool: i64,
    /// How to read objects in place (`None`: only through the VM) and the
    /// address of that layout (for the fast helpers).
    obj: Option<ObjLayout>,
    obj_addr: i64,
    /// Back-edge blocks created by [`Tx::edge`], filled once the current
    /// instruction is complete: `(block, from, target)`.
    pending_edges: Vec<(Block, usize, usize)>,
    /// Memory flags of context block accesses: an alias region of their
    /// own (only compiled code's context stores and helper calls write the
    /// block), so loads of its fields are not repeated after stores to
    /// values.
    ctx_mem: MemFlagsData,
    /// The accumulator's and the VM's addresses, loaded once at the entry
    /// (they do not change while compiled code runs, also across direct
    /// calls, which share the context block): one load less per
    /// instruction, which cannot be forwarded across the run leaders.
    acc_ptr: V,
    vm_ptr: V,
    /// The function's optimizing-tier slot (0: none, see [`Data::slot`]).
    slot: i64,
    sig_tier: SigRef,
    sig_deopt: SigRef,
    sig_f2i: SigRef,
    sig_fmod: SigRef,
    sig_frame_regs: SigRef,
    sig_depth: SigRef,
    sig_math: SigRef,
    sig_str_unit: SigRef,
    sig_str_store: SigRef,
    sig_str_len: SigRef,
    sig_inline_bail: SigRef,
    sig_push: SigRef,
    /// Optimizing mode: the analysis and the lowering state (see the `opt`
    /// module); `None` for the baseline translation.
    opt: Option<opt::OptTx<'a>>,
}

fn mem() -> MemFlagsData {
    MemFlagsData::trusted()
}

/// The constant pool of a compiled code block: one raw value per constant
/// (strings pinned in `vm`'s primitive table, other constants
/// `undefined`), then the `typeof` result for each primitive value tag.
/// Compiled code copies values out of it bitwise; the JIT keeps it alive
/// (at a fixed address) as long as the code.
pub(crate) fn pool(vm: &mut oxide_js_vm::Vm, code: &CodeBlock) -> Box<[RawValue]> {
    let mut v: Vec<RawValue> = code
        .consts
        .iter()
        .map(|c| match c {
            Constant::String(s) => vm.jit_pin(&Value::String(s.clone())),
            _ => RawValue::Undefined,
        })
        .collect();
    thread_local! {
        // One string per name: every pool shares its (pinned) entry.
        static NAMES: Vec<Value> = TYPEOF_NAMES.iter().map(|n| Value::str(n)).collect();
    }
    NAMES.with(|names| {
        for n in names {
            v.push(vm.jit_pin(n));
        }
    });
    v.into_boxed_slice()
}

/// `typeof` of a primitive value, by tag (objects and the empty marker are
/// left to the VM).
const TYPEOF_NAMES: [&str; 7] = [
    "undefined",
    "object",
    "boolean",
    "number",
    "string",
    "symbol",
    "bigint",
];

/// The jump target of an instruction, if it has one.
pub(crate) fn target(insn: &Insn) -> Option<u32> {
    match *insn {
        Insn::Jump(t)
        | Insn::JumpIfTrue(t)
        | Insn::JumpIfFalse(t)
        | Insn::JumpIfNullish(t)
        | Insn::JumpIfNotNullish(t)
        | Insn::JumpIfUndefined(t)
        | Insn::JumpIfNotUndefined(t)
        | Insn::JumpIfObject(t)
        | Insn::JumpIfNotHole(t)
        | Insn::ResumeIsReturn(t)
        | Insn::JumpIfIntEq { target: t, .. }
        | Insn::IterStep { done: t, .. }
        | Insn::ForInNext { done: t, .. } => Some(t),
        _ => None,
    }
}

/// Whether compiled code continues with the next instruction after `insn`
/// without a branch or a VM call on its fast path.
fn straight(insn: &Insn) -> bool {
    matches!(
        insn,
        Insn::LdaUndefined
            | Insn::LdaNull
            | Insn::LdaTrue
            | Insn::LdaFalse
            | Insn::LdaHole
            | Insn::LdaInt(_)
            | Insn::LdaConst(_)
            | Insn::Ldar(_)
            | Insn::Star(_)
            | Insn::Mov { .. }
            | Insn::LdaArg(_)
            | Insn::LdaThisArg
            | Insn::Binary { .. }
            | Insn::BinaryReg { .. }
            | Insn::BinaryInt { .. }
            | Insn::Unary(_)
            | Insn::ThrowIfHole(_)
    )
}

/// Step accounting: compiled code charges the step budget once per *run*
/// (a maximal sequence of instructions entered only at its first one, the
/// leader), with the run's length, so it counts the instructions it
/// executes like the interpreter does. Leaders: the first instruction,
/// jump and handler targets, and every instruction after a branch, a VM
/// call or an exit. Returns the run's cost at each leader (its length,
/// less the instructions the interpreter fuses with the previous one), 0
/// elsewhere.
fn run_lengths(code: &Source) -> Vec<u32> {
    let n = code.insns.len();
    let mut lead = vec![false; n + 1];
    lead[0] = true;
    for h in &code.handlers {
        if let Some(l) = lead.get_mut(h.target as usize) {
            *l = true;
        }
    }
    for (pc, insn) in code.insns.iter().enumerate() {
        if let Some(t) = target(insn)
            && let Some(l) = lead.get_mut(t as usize)
        {
            *l = true;
        }
        if !straight(insn) {
            lead[pc + 1] = true;
        }
    }
    // The interpreter executes a comparison and the conditional jump after
    // it, and a `GetNamed` hit and the `Star` after it, as one step.
    let fused = |pc: usize| {
        pc > 0
            && !lead[pc]
            && match (code.insns[pc - 1], code.insns[pc]) {
                (
                    Insn::Binary { op, .. }
                    | Insn::BinaryReg { op, .. }
                    | Insn::BinaryInt { op, .. },
                    Insn::JumpIfFalse(_) | Insn::JumpIfTrue(_),
                ) => is_comparison(op),
                (Insn::GetNamed { .. }, Insn::Star(_)) => true,
                _ => false,
            }
    };
    let mut runs = vec![0u32; n];
    let mut start = 0;
    let mut cost = 0;
    for (pc, &is_lead) in lead.iter().enumerate().take(n) {
        if pc > 0 && is_lead {
            runs[start] = cost.max(1);
            start = pc;
            cost = 0;
        }
        if !fused(pc) {
            cost += 1;
        }
    }
    if n > 0 {
        runs[start] = cost.max(1);
    }
    runs
}

/// Whether the VM executes `insn` without calling into JavaScript,
/// pushing a frame or resizing its stacks (it may allocate and throw), so
/// its helper need not refresh the frame pointers or the step budget.
fn light(insn: &Insn) -> bool {
    matches!(
        insn,
        Insn::CreateObject
            | Insn::CreateArray
            | Insn::ArrayPush(_)
            | Insn::ArrayHole(_)
            | Insn::CreateClosure(_)
            | Insn::PushEnv(_)
            | Insn::PopEnv
            | Insn::CopyEnv
            | Insn::CreateMappedArguments(_)
            | Insn::CreateUnmappedArguments
            | Insn::CreateRest(_)
            | Insn::LdaFunc
            | Insn::LdaNewTarget
            | Insn::LdaGlobalThis
            | Insn::DefineNamed { .. }
            | Insn::LdaUndefined
            | Insn::LdaNull
            | Insn::LdaTrue
            | Insn::LdaFalse
            | Insn::LdaHole
            | Insn::LdaInt(_)
            | Insn::LdaConst(_)
            | Insn::Ldar(_)
            | Insn::Star(_)
            | Insn::Mov { .. }
            | Insn::LdaArg(_)
            | Insn::LdaThisArg
            | Insn::ThrowIfHole(_)
    )
}

/// Whether `op` is a relational or equality operator.
fn is_comparison(op: BinOp) -> bool {
    matches!(
        op,
        BinOp::Lt
            | BinOp::Gt
            | BinOp::LtEq
            | BinOp::GtEq
            | BinOp::Eq
            | BinOp::NotEq
            | BinOp::StrictEq
            | BinOp::StrictNotEq
    )
}

/// Run-time data compiled code refers to (by address, so it must outlive
/// the code): the address of the code block's constant pool (made by
/// [`pool`]) and, if compiled code may read objects in place, their layout
/// and its address.
#[derive(Clone, Copy)]
pub(crate) struct Data {
    pub(crate) pool: usize,
    pub(crate) obj: Option<(ObjLayout, usize)>,
    /// Address of the code block's call sites (see [`call_sites`]).
    pub(crate) calls: usize,
    /// Address of the function's [`rt::OptSlot`] (0: no optimizing tier):
    /// baseline code counts its hotness there and enters the optimized
    /// code it holds (see `docs/design-optjit.md`).
    pub(crate) slot: usize,
}

/// The call sites of a compiled code block, one per `Call` instruction in
/// order (compiled code passes the address of its site to `rt::h_call`).
pub(crate) fn call_sites(code: &CodeBlock) -> Box<[rt::CallSite]> {
    code.insns
        .iter()
        .enumerate()
        .filter_map(|(pc, insn)| match *insn {
            Insn::Call {
                callee,
                this,
                args,
                argc,
            } => Some(rt::CallSite::new(oxide_js_vm::jit::JitCallOp {
                pc: pc as u32,
                callee,
                this,
                args,
                argc,
            })),
            _ => None,
        })
        .collect()
}

/// Translates `code` into `func` (whose signature is already set), with
/// run-time data `data`. Returns `None` if the code cannot be compiled.
#[allow(clippy::too_many_arguments)]
pub(crate) fn translate(
    func: &mut Function,
    fctx: &mut FunctionBuilderContext,
    code: &Source,
    data: Data,
    helpers: &Helpers,
    cc: CallConv,
    config: TargetFrontendConfig,
    plan: Option<&crate::opt::Plan>,
) -> Option<()> {
    let n = code.insns.len();
    if !code.compilable() {
        return None;
    }
    let mut b = FunctionBuilder::new(func, fctx);
    let sig_exec = b.import_signature(sig(cc, &[PTR, types::I32], Some(types::I64)));
    let sig_safepoint = b.import_signature(sig(cc, &[PTR, types::I32], Some(types::I64)));
    let sig_truthy = b.import_signature(sig(cc, &[PTR], Some(types::I32)));
    let sig_drop = b.import_signature(sig(cc, &[PTR], None));
    let sig_assign = b.import_signature(sig(cc, &[PTR, PTR, PTR], None));
    let sig_prop = b.import_signature(sig(
        cc,
        &[PTR, types::I32, types::I32, PTR, types::I32],
        Some(types::I64),
    ));
    let sig_strict_eq = b.import_signature(sig(cc, &[PTR, PTR, PTR], Some(types::I32)));
    let sig_fast = b.import_signature(sig(cc, &[PTR, PTR, PTR, PTR], Some(types::I32)));
    let sig_call = b.import_signature(sig(cc, &[PTR, PTR], Some(types::I64)));
    let sig_entry = b.import_signature(entry_signature(cc));
    let sig_finish = b.import_signature(sig(
        cc,
        &[PTR, PTR, types::I64, types::I64],
        Some(types::I64),
    ));
    let sig_tier = b.import_signature(sig(cc, &[PTR, PTR, types::I32], Some(types::I64)));
    let sig_deopt = b.import_signature(sig(cc, &[PTR, PTR, types::I32], None));
    let sig_f2i = b.import_signature(sig(cc, &[types::F64], Some(types::I32)));
    let sig_fmod = b.import_signature(sig(cc, &[types::F64, types::F64], Some(types::F64)));
    let sig_frame_regs = b.import_signature(sig(cc, &[PTR, types::I64], Some(PTR)));
    let sig_depth = b.import_signature(sig(cc, &[PTR], Some(types::I64)));
    let sig_math = b.import_signature(sig(
        cc,
        &[types::I32, types::F64, types::F64],
        Some(types::F64),
    ));
    let sig_str_unit = b.import_signature(sig(cc, &[PTR, PTR, types::F64], Some(types::I32)));
    let sig_str_store = b.import_signature(sig(cc, &[PTR, PTR, types::F64], None));
    let sig_str_len = b.import_signature(sig(cc, &[PTR, PTR], Some(types::I32)));
    let sig_push = b.import_signature(sig(cc, &[PTR, PTR, PTR], Some(types::I32)));
    let sig_inline_bail =
        b.import_signature(sig(cc, &[PTR, PTR, PTR, types::I32, PTR], Some(types::I64)));
    let mut ncalls = 0u32;
    let call_index = code
        .insns
        .iter()
        .map(|i| {
            let k = ncalls;
            if matches!(i, Insn::Call { .. }) {
                ncalls += 1;
            }
            k
        })
        .collect();

    let ctx_region = b.func.dfg.alias_regions.insert(AliasRegionData {
        user_id: 1,
        description: "ctx".into(),
    });
    let ctx_mem = MemFlagsData::trusted().with_alias_region(Some(ctx_region));
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    let dispatch = b.create_block();
    b.append_block_param(dispatch, types::I32);
    let exit = b.create_block();
    b.append_block_param(exit, types::I64);
    let blocks: Vec<Block> = (0..=n).map(|_| b.create_block()).collect();

    b.switch_to_block(entry);
    let ctx = b.block_params(entry)[0];
    let pc = b.block_params(entry)[1];
    let acc_ptr = b.ins().load(PTR, ctx_mem, ctx, rt::OFF_ACC);
    let vm_ptr = b.ins().load(PTR, ctx_mem, ctx, rt::OFF_VM);
    let entry_pc = pc;

    let mut tx = Tx {
        b,
        code,
        helpers,
        ctx,
        blocks,
        dispatch,
        exit,
        sig_exec,
        sig_safepoint,
        sig_truthy,
        sig_drop,
        sig_assign,
        sig_prop,
        sig_strict_eq,
        runs: run_lengths(code),
        pool: data.pool as i64,
        obj: data.obj.map(|(o, _)| o),
        obj_addr: data.obj.map_or(0, |(_, a)| a as i64),
        sig_fast,
        sig_call,
        sig_entry,
        sig_finish,
        calls: data.calls as i64,
        call_index,
        pending_edges: Vec::new(),
        ctx_mem,
        acc_ptr,
        vm_ptr,
        slot: data.slot as i64,
        sig_tier,
        sig_deopt,
        sig_f2i,
        sig_fmod,
        sig_frame_regs,
        sig_depth,
        sig_math,
        sig_str_unit,
        sig_str_store,
        sig_str_len,
        sig_inline_bail,
        sig_push,
        opt: None,
    };
    if let Some(plan) = plan {
        tx.opt = Some(opt::OptTx::new(&mut tx.b, plan));
        tx.opt_prologue();
        tx.b.ins().jump(dispatch, &[BlockArg::Value(entry_pc)]);
        tx.emit_opt_dispatch(n);
    } else {
        tx.emit_tier_up_entry(entry_pc);
        tx.emit_dispatch(n);
    }
    tx.b.switch_to_block(exit);
    let r = tx.b.block_params(exit)[0];
    tx.b.ins().return_(&[r]);
    for pc in 0..n {
        let block = tx.blocks[pc];
        tx.b.switch_to_block(block);
        // The bytecode pc, shown as `@xxxx` in dumps (`OXJS_JIT_DUMP`).
        tx.b.set_srcloc(cranelift_codegen::ir::SourceLoc::new(pc as u32));
        if tx.runs[pc] > 0 {
            tx.charge(tx.runs[pc]);
        }
        if tx.opt.is_some() {
            tx.opt_emit(pc);
        } else {
            tx.emit(pc);
        }
        while let Some((blk, from, target)) = tx.pending_edges.pop() {
            tx.b.switch_to_block(blk);
            tx.backedge(from, target);
        }
    }
    // Past the last instruction: the implicit `return undefined`.
    let block = tx.blocks[n];
    tx.b.switch_to_block(block);
    let acc = tx.acc_addr();
    tx.store_tag(acc, L::TAG_UNDEFINED);
    tx.exit_return(n);
    tx.b.seal_all_blocks();
    tx.b.finalize(config);
    Some(())
}

impl Tx<'_, '_> {
    fn emit_dispatch(&mut self, n: usize) {
        self.b.switch_to_block(self.dispatch);
        let pc = self.b.block_params(self.dispatch)[0];
        let pc64 = self.b.ins().uextend(types::I64, pc);
        let default = self
            .b
            .func
            .dfg
            .block_call(self.exit, &[BlockArg::Value(pc64)]);
        // Only leaders are entry points (see `run_lengths`): the
        // instructions of a run after its leader have a single predecessor.
        // An entry anywhere else returns the pc, so the interpreter runs
        // from there (it never asks for one in practice).
        let table: Vec<_> = (0..=n)
            .map(|i| {
                if i == n || self.runs[i] > 0 {
                    self.b.func.dfg.block_call(self.blocks[i], &[])
                } else {
                    default
                }
            })
            .collect();
        let jt = self
            .b
            .create_jump_table(JumpTableData::new(default, &table));
        self.b.ins().br_table(pc, jt);
    }

    // ------------------------------------------------------------ helpers

    fn iconst32(&mut self, v: i64) -> V {
        self.b.ins().iconst(types::I32, v)
    }

    fn call(&mut self, sig: SigRef, addr: i64, args: &[V]) -> Option<V> {
        let callee = self.b.ins().iconst(PTR, addr);
        let inst = self.b.ins().call_indirect(sig, callee, args);
        self.b.inst_results(inst).first().copied()
    }

    /// The context block pointer.
    fn ctx(&mut self) -> V {
        self.ctx
    }

    /// Loads field `off` of the context block.
    fn ctx_load(&mut self, ty: Type, off: i32) -> V {
        let c = self.ctx();
        self.b.ins().load(ty, self.ctx_mem, c, off)
    }

    /// Stores field `off` of the context block.
    fn ctx_store(&mut self, v: V, off: i32) {
        let c = self.ctx();
        self.b.ins().store(self.ctx_mem, v, c, off);
    }

    fn regs(&mut self) -> V {
        self.ctx_load(PTR, rt::OFF_REGS)
    }

    fn reg_addr(&mut self, r: u32) -> V {
        let regs = self.regs();
        self.b.ins().iadd_imm_s(regs, i64::from(r) * L::SIZE as i64)
    }

    fn acc_addr(&mut self) -> V {
        self.acc_ptr
    }

    /// The VM's address.
    pub(crate) fn vm_addr(&mut self) -> V {
        self.vm_ptr
    }

    fn tag(&mut self, a: V) -> V {
        self.b.ins().uload8(types::I32, mem(), a, L::TAG_OFFSET)
    }

    fn tag_is(&mut self, a: V, tag: u8) -> V {
        let t = self.tag(a);
        self.b.ins().icmp_imm_s(IntCC::Equal, t, i64::from(tag))
    }

    fn number(&mut self, a: V) -> V {
        self.b.ins().load(types::F64, mem(), a, L::NUMBER_OFFSET)
    }

    /// Whether a value with tag `t` owns a reference count.
    fn is_rc(&mut self, t: V) -> V {
        let x = self.b.ins().iadd_imm_s(t, -i64::from(L::FIRST_RC));
        self.b.ins().icmp_imm_s(
            IntCC::UnsignedLessThanOrEqual,
            x,
            i64::from(L::LAST_RC - L::FIRST_RC),
        )
    }

    /// Continues in a new block after `cond ? then : else`.
    fn cold_block(&mut self) -> Block {
        let blk = self.b.create_block();
        self.b.set_cold_block(blk);
        blk
    }

    /// Makes the owned value at `a` (an object slot, element or
    /// environment slot: a `Value`) safe to overwrite bytewise. Raw storage
    /// (registers, arguments, the accumulator, `this`: `RawValue`s) owns
    /// nothing and needs no release.
    fn release_owned(&mut self, a: V) {
        let t = self.tag(a);
        let rc = self.is_rc(t);
        let slow = self.cold_block();
        let cont = self.b.create_block();
        self.b.ins().brif(rc, slow, &[], cont, &[]);
        self.b.switch_to_block(slow);
        let (sig, addr) = (self.sig_drop, self.helpers.drop);
        self.call(sig, addr, &[a]);
        self.b.ins().jump(cont, &[]);
        self.b.switch_to_block(cont);
    }

    /// Stores the first word of a value (its tag, padding and any payload
    /// in bytes 1..8) with one 8-byte store. Values are always written in
    /// whole words: a narrow store followed by the 8-byte loads of
    /// [`Tx::copy`] would defeat store-to-load forwarding.
    fn store_word0(&mut self, a: V, word: V) {
        self.b.ins().store(mem(), word, a, L::TAG_OFFSET);
    }

    /// Stores a tag-only value into raw storage.
    fn store_tag(&mut self, a: V, tag: u8) {
        let t = self.b.ins().iconst(types::I64, i64::from(tag));
        self.store_word0(a, t);
    }

    /// Stores a Number into raw storage.
    fn store_number(&mut self, a: V, f: V) {
        self.store_number_raw(a, f);
    }

    /// Stores a Number into owned storage (see [`Tx::release_owned`]).
    fn store_number_owned(&mut self, a: V, f: V) {
        self.release_owned(a);
        self.store_number_raw(a, f);
    }

    /// Stores a Number over a value that owns nothing.
    fn store_number_raw(&mut self, a: V, f: V) {
        let t = self.b.ins().iconst(types::I64, i64::from(L::TAG_NUMBER));
        self.store_word0(a, t);
        self.b.ins().store(mem(), f, a, L::NUMBER_OFFSET);
    }

    /// Stores a Boolean (`b`: an `i8` 0 / 1) into raw storage.
    fn store_bool(&mut self, a: V, b: V, _known_plain: bool) {
        let w = self.b.ins().uextend(types::I64, b);
        let w = self.b.ins().ishl_imm_s(w, 8 * i64::from(L::BOOL_OFFSET));
        let w = self.b.ins().bor_imm_s(w, i64::from(L::TAG_BOOL));
        self.store_word0(a, w);
    }

    /// Copies the raw value at `src` to the raw storage at `dst` (two
    /// words: raw values own nothing).
    fn copy(&mut self, dst: V, src: V) {
        let w0 = self.b.ins().load(types::I64, mem(), src, 0);
        let w1 = self.b.ins().load(types::I64, mem(), src, 8);
        self.b.ins().store(mem(), w0, dst, 0);
        self.b.ins().store(mem(), w1, dst, 8);
    }

    /// Copies the accumulator to the raw storage at `dst`.
    pub(crate) fn star(&mut self, dst: V) {
        let src = self.acc_addr();
        self.copy(dst, src);
    }

    /// Copies the owned value at `src` (an object slot, element,
    /// environment slot or constant) to the raw storage at `dst`: strings,
    /// symbols and BigInts are entered in the VM's primitive table by a
    /// helper, the other kinds have the same bits in both forms.
    fn copy_in(&mut self, dst: V, src: V) {
        let t = self.tag(src);
        let rc = self.is_rc(t);
        let slow = self.cold_block();
        let fast = self.b.create_block();
        let cont = self.b.create_block();
        self.b.ins().brif(rc, slow, &[], fast, &[]);
        self.b.switch_to_block(fast);
        self.copy(dst, src);
        self.b.ins().jump(cont, &[]);
        self.b.switch_to_block(slow);
        let (sig, addr) = (self.sig_assign, self.helpers.enter);
        let ctx = self.ctx();
        self.call(sig, addr, &[ctx, dst, src]);
        self.b.ins().jump(cont, &[]);
        self.b.switch_to_block(cont);
    }

    /// Copies the raw value at `src` into the owned storage at `dst`
    /// (releasing what it held).
    fn copy_out(&mut self, dst: V, src: V) {
        let ts = self.tag(src);
        let td = self.tag(dst);
        let a = self.is_rc(ts);
        let c = self.is_rc(td);
        let slow_needed = self.b.ins().bor(a, c);
        let slow = self.cold_block();
        let fast = self.b.create_block();
        let cont = self.b.create_block();
        self.b.ins().brif(slow_needed, slow, &[], fast, &[]);
        self.b.switch_to_block(fast);
        self.copy(dst, src);
        self.b.ins().jump(cont, &[]);
        self.b.switch_to_block(slow);
        let (sig, addr) = (self.sig_assign, self.helpers.assign);
        let ctx = self.ctx();
        self.call(sig, addr, &[ctx, dst, src]);
        self.b.ins().jump(cont, &[]);
        self.b.switch_to_block(cont);
    }

    /// Copies the raw value at `src` into raw heap storage at `dst` (an
    /// environment slot) whose cell passed the write barrier for it (see
    /// [`Tx::prim_barrier`]): strings, symbols and BigInts are marked
    /// escaped in the primitive table by a helper.
    pub(crate) fn copy_raw_out(&mut self, dst: V, src: V) {
        let t = self.tag(src);
        let rc = self.is_rc(t);
        let slow = self.cold_block();
        let fast = self.b.create_block();
        let cont = self.b.create_block();
        self.b.ins().brif(rc, slow, &[], fast, &[]);
        self.b.switch_to_block(fast);
        self.copy(dst, src);
        self.b.ins().jump(cont, &[]);
        self.b.switch_to_block(slow);
        let (sig, addr) = (self.sig_assign, self.helpers.escape);
        let ctx = self.ctx();
        self.call(sig, addr, &[ctx, dst, src]);
        self.b.ins().jump(cont, &[]);
        self.b.switch_to_block(cont);
    }

    fn next(&mut self, pc: usize) {
        let blk = self.blocks[pc + 1];
        self.b.ins().jump(blk, &[]);
    }

    fn exit_at(&mut self, pc: usize) {
        let v = self.b.ins().iconst(types::I64, pc as i64);
        self.ret(v);
    }

    /// Returns exit code `r` from compiled code (in optimizing mode after
    /// writing the unboxed registers back to the frame).
    fn ret(&mut self, r: V) {
        self.opt_flush_exit();
        self.b.ins().return_(&[r]);
    }

    /// Returns from the frame (the result is in the accumulator): the
    /// caller pops it (see `oxide_js_vm::jit::RETURN_BIT`).
    fn exit_return(&mut self, pc: usize) {
        let v = self
            .b
            .ins()
            .iconst(types::I64, oxide_js_vm::jit::RETURN_BIT | pc as i64);
        self.b.ins().return_(&[v]);
    }

    /// The block a branch from instruction `from` to `target` goes to: the
    /// target itself, or for a back-edge a block that first charges the
    /// safepoint budget.
    fn edge(&mut self, from: usize, target: usize) -> Block {
        if target > from {
            return self.blocks[target];
        }
        let blk = self.b.create_block();
        self.pending_edges.push((blk, from, target));
        blk
    }

    /// Charges a run of `n` instructions against the step budget (see
    /// [`run_lengths`]).
    fn charge(&mut self, n: u32) {
        let budget = self.ctx_load(types::I64, rt::OFF_BUDGET);
        let left = self.b.ins().iadd_imm_s(budget, -i64::from(n));
        self.ctx_store(left, rt::OFF_BUDGET);
    }

    /// Jumps to `target` (a loop header), through a safepoint when the
    /// step budget is exhausted.
    fn backedge(&mut self, from: usize, target: usize) {
        debug_assert!(target <= from);
        self.tier_up_backedge(target);
        let left = self.ctx_load(types::I64, rt::OFF_BUDGET);
        let out = self
            .b
            .ins()
            .icmp_imm_s(IntCC::SignedLessThanOrEqual, left, 0);
        let sp = self.cold_block();
        let dest = self.blocks[target];
        self.b.ins().brif(out, sp, &[], dest, &[]);
        self.b.switch_to_block(sp);
        let pc = self.iconst32(target as i64);
        let (sig, addr) = (self.sig_safepoint, self.helpers.safepoint);
        let ctx = self.ctx();
        let r = self
            .call(sig, addr, &[ctx, pc])
            .expect("safepoint returns a value");
        let failed = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, r, 0);
        let out = self.cold_block();
        self.b.ins().brif(failed, out, &[], dest, &[]);
        self.b.switch_to_block(out);
        self.ret(r);
    }

    /// Executes instruction `pc` in the VM and continues where it says.
    fn exec(&mut self, pc: usize) {
        let p = self.iconst32(pc as i64);
        let addr = if light(&self.code.insns[pc]) {
            self.helpers.exec_light
        } else {
            self.helpers.exec
        };
        let sig = self.sig_exec;
        let ctx = self.ctx();
        let r = self
            .call(sig, addr, &[ctx, p])
            .expect("exec returns a value");
        self.resume(pc, r);
    }

    /// A property or global instruction through its helper (`addr`), with
    /// the instruction's inline-cache site.
    fn prop(&mut self, pc: usize, addr: i64, a: u32, name: u32, ic: u32) {
        let Some(site) = self.code.ic_addr(ic) else {
            self.exec(pc);
            return;
        };
        self.operand_call(pc, addr, a, name, site);
    }

    /// An instruction through a helper with the property-helper signature
    /// `(ctx, a, b, site, pc)`.
    fn operand_call(&mut self, pc: usize, addr: i64, a: u32, name: u32, site: i64) {
        let site = self.b.ins().iconst(PTR, site);
        let a = self.iconst32(i64::from(a));
        let name = self.iconst32(i64::from(name));
        let p = self.iconst32(pc as i64);
        let ctx = self.ctx();
        let r = self
            .call(self.sig_prop, addr, &[ctx, a, name, site, p])
            .expect("property helpers return a value");
        self.resume(pc, r);
    }

    /// Continues after a helper for instruction `pc` returned `r`: the
    /// next instruction, the instruction's jump target, or an exit (with
    /// the exit code, or any other pc for the interpreter to continue at).
    /// Helpers never return to the central dispatch: a function-wide merge
    /// point there makes register allocation super-linear in the function
    /// size.
    fn resume(&mut self, pc: usize, r: V) {
        let is_next = self.b.ins().icmp_imm_s(IntCC::Equal, r, (pc + 1) as i64);
        let other = self.cold_block();
        let next = self.blocks[pc + 1];
        self.b.ins().brif(is_next, next, &[], other, &[]);
        self.b.switch_to_block(other);
        match target(&self.code.insns[pc]) {
            Some(t) if (t as usize) < self.blocks.len() => {
                let is_target = self.b.ins().icmp_imm_s(IntCC::Equal, r, i64::from(t));
                let dest = self.edge(pc, t as usize);
                let out = self.cold_block();
                self.b.ins().brif(is_target, dest, &[], out, &[]);
                self.b.switch_to_block(out);
                self.ret(r);
            }
            _ => {
                self.ret(r);
            }
        }
    }

    /// Branches on `cond` to `target` (from instruction `pc`) or falls
    /// through to `pc + 1`.
    fn branch(&mut self, pc: usize, cond: V, target: usize) {
        let t = self.edge(pc, target);
        let f = self.blocks[pc + 1];
        self.b.ins().brif(cond, t, &[], f, &[]);
    }

    /// The VM's "an `[[IsHTMLDDA]]` object exists" flag as an `i32`.
    fn html_dda_used(&mut self) -> V {
        let vm = self.vm_addr();
        let off = oxide_js_vm::Vm::jit_html_dda_offset() as i32;
        self.b.ins().uload8(types::I32, mem(), vm, off)
    }

    /// ToBoolean of the accumulator as an `i32` 0 / 1.
    fn truthy_acc(&mut self) -> V {
        let a = self.acc_addr();
        let t = self.tag(a);
        let done = self.b.create_block();
        let res = self.b.append_block_param(done, types::I32);
        let is_bool = self.b.create_block();
        let not_bool = self.b.create_block();
        let is_num = self.b.create_block();
        let not_num = self.b.create_block();
        let not_nullish = self.b.create_block();
        let is_obj = self.b.create_block();
        let slow = self.cold_block();
        let c = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, t, i64::from(L::TAG_BOOL));
        self.b.ins().brif(c, is_bool, &[], not_bool, &[]);
        self.b.switch_to_block(is_bool);
        let v = self.b.ins().uload8(types::I32, mem(), a, L::BOOL_OFFSET);
        self.b.ins().jump(done, &[BlockArg::Value(v)]);
        self.b.switch_to_block(not_bool);
        let c = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, t, i64::from(L::TAG_NUMBER));
        self.b.ins().brif(c, is_num, &[], not_num, &[]);
        self.b.switch_to_block(is_num);
        let f = self.number(a);
        let zero = self.b.ins().f64const(0.0);
        let nz = self.b.ins().fcmp(FloatCC::OrderedNotEqual, f, zero);
        let v = self.b.ins().uextend(types::I32, nz);
        self.b.ins().jump(done, &[BlockArg::Value(v)]);
        self.b.switch_to_block(not_num);
        // undefined = 0, null = 1.
        let c = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, t, i64::from(L::TAG_NULL));
        let zero = self.iconst32(0);
        self.b
            .ins()
            .brif(c, done, &[BlockArg::Value(zero)], not_nullish, &[]);
        self.b.switch_to_block(not_nullish);
        let c = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, t, i64::from(L::TAG_OBJECT));
        self.b.ins().brif(c, is_obj, &[], slow, &[]);
        self.b.switch_to_block(is_obj);
        let dda = self.html_dda_used();
        let one = self.iconst32(1);
        self.b
            .ins()
            .brif(dda, slow, &[], done, &[BlockArg::Value(one)]);
        self.b.switch_to_block(slow);
        let (sig, addr) = (self.sig_truthy, self.helpers.truthy);
        let ctx = self.ctx();
        let v = self
            .call(sig, addr, &[ctx])
            .expect("truthy returns a value");
        self.b.ins().jump(done, &[BlockArg::Value(v)]);
        self.b.switch_to_block(done);
        res
    }

    /// Equality (`op`: `==`, `!=`, `===` or `!==`) of the values at `la`
    /// and `ra`, which are not both Numbers: jumps to `done` with the
    /// result (an `i8`), or to `slow` for the cases left to the VM
    /// (conversions, `[[IsHTMLDDA]]` objects).
    fn eq_generic(&mut self, op: BinOp, la: V, ra: V, done: Block, slow: Block) {
        let neg = matches!(op, BinOp::NotEq | BinOp::StrictNotEq);
        let strict = matches!(op, BinOp::StrictEq | BinOp::StrictNotEq);
        let yes = self.b.ins().iconst(types::I8, i64::from(!neg));
        let no = self.b.ins().iconst(types::I8, i64::from(neg));
        let tl = self.tag(la);
        let tr = self.tag(ra);
        let same_b = self.b.create_block();
        let diff_b = self.b.create_block();
        let same = self.b.ins().icmp(IntCC::Equal, tl, tr);
        self.b.ins().brif(same, same_b, &[], diff_b, &[]);

        // Same type.
        self.b.switch_to_block(same_b);
        let not_nullish = self.b.create_block();
        let c = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, tl, i64::from(L::TAG_NULL));
        self.b
            .ins()
            .brif(c, done, &[BlockArg::Value(yes)], not_nullish, &[]);
        self.b.switch_to_block(not_nullish);
        let bool_b = self.b.create_block();
        let not_bool = self.b.create_block();
        let c = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, tl, i64::from(L::TAG_BOOL));
        self.b.ins().brif(c, bool_b, &[], not_bool, &[]);
        self.b.switch_to_block(bool_b);
        let x = self.b.ins().uload8(types::I32, mem(), la, L::BOOL_OFFSET);
        let y = self.b.ins().uload8(types::I32, mem(), ra, L::BOOL_OFFSET);
        let c = self.b.ins().icmp(IntCC::Equal, x, y);
        self.eq_result(c, neg, done);
        self.b.switch_to_block(not_bool);
        let obj_b = self.b.create_block();
        let not_obj = self.b.create_block();
        let c = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, tl, i64::from(L::TAG_OBJECT));
        self.b.ins().brif(c, obj_b, &[], not_obj, &[]);
        self.b.switch_to_block(obj_b);
        // The same object: the same handle (index and generation).
        let xi = self.b.ins().load(types::I32, mem(), la, L::OBJECT_OFFSET);
        let yi = self.b.ins().load(types::I32, mem(), ra, L::OBJECT_OFFSET);
        let xg = self
            .b
            .ins()
            .load(types::I32, mem(), la, L::OBJECT_OFFSET + 4);
        let yg = self
            .b
            .ins()
            .load(types::I32, mem(), ra, L::OBJECT_OFFSET + 4);
        let ci = self.b.ins().icmp(IntCC::Equal, xi, yi);
        let cg = self.b.ins().icmp(IntCC::Equal, xg, yg);
        let c = self.b.ins().band(ci, cg);
        self.eq_result(c, neg, done);
        self.b.switch_to_block(not_obj);
        // Strings, symbols, BigInts (same-type loose equality is strict).
        let rc_b = self.b.create_block();
        let rc = self.is_rc(tl);
        self.b.ins().brif(rc, rc_b, &[], slow, &[]);
        self.b.switch_to_block(rc_b);
        // The same primitive table entry: the same value (different
        // entries may still hold equal strings or BigInts).
        let xp = self.b.ins().load(types::I32, mem(), la, L::PRIM_OFFSET);
        let yp = self.b.ins().load(types::I32, mem(), ra, L::PRIM_OFFSET);
        let same_p = self.b.ins().icmp(IntCC::Equal, xp, yp);
        let cmp_b = self.b.create_block();
        let yes_now = self.b.ins().iconst(types::I8, i64::from(!neg));
        self.b
            .ins()
            .brif(same_p, done, &[BlockArg::Value(yes_now)], cmp_b, &[]);
        self.b.switch_to_block(cmp_b);
        let (sig, addr) = (self.sig_strict_eq, self.helpers.strict_eq);
        let ctx = self.ctx();
        let r = self
            .call(sig, addr, &[ctx, la, ra])
            .expect("strict_eq returns a value");
        let c = self.b.ins().icmp_imm_s(IntCC::NotEqual, r, 0);
        self.eq_result(c, neg, done);

        // Different types.
        self.b.switch_to_block(diff_b);
        if strict {
            self.b.ins().jump(done, &[BlockArg::Value(no)]);
            return;
        }
        let nl =
            self.b
                .ins()
                .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, tl, i64::from(L::TAG_NULL));
        let nr =
            self.b
                .ins()
                .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, tr, i64::from(L::TAG_NULL));
        let both = self.b.ins().band(nl, nr);
        let d1 = self.b.create_block();
        self.b
            .ins()
            .brif(both, done, &[BlockArg::Value(yes)], d1, &[]);
        self.b.switch_to_block(d1);
        let either = self.b.ins().bor(nl, nr);
        let d2 = self.b.create_block();
        self.b.ins().brif(either, d2, &[], slow, &[]);
        // `null` / `undefined` against another type: unequal, except for
        // an `[[IsHTMLDDA]]` object.
        self.b.switch_to_block(d2);
        let other = self.b.ins().select(nl, tr, tl);
        let obj2 = self.b.create_block();
        let d3 = self.b.create_block();
        let c = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, other, i64::from(L::TAG_OBJECT));
        self.b.ins().brif(c, obj2, &[], d3, &[]);
        self.b.switch_to_block(d3);
        let c = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, other, i64::from(L::TAG_EMPTY));
        self.b
            .ins()
            .brif(c, slow, &[], done, &[BlockArg::Value(no)]);
        self.b.switch_to_block(obj2);
        let dda = self.html_dda_used();
        self.b
            .ins()
            .brif(dda, slow, &[], done, &[BlockArg::Value(no)]);
    }

    /// Jumps to `done` with equality result `c` (negated for `!=`, `!==`).
    fn eq_result(&mut self, c: V, neg: bool, done: Block) {
        let c = if neg {
            self.b.ins().bxor_imm_s(c, 1)
        } else {
            c
        };
        self.b.ins().jump(done, &[BlockArg::Value(c)]);
    }

    /// Converts a double known to have magnitude < 2^63 to its ToInt32.
    fn emit_to_int32(&mut self, f: V) -> V {
        let i = self.b.ins().fcvt_to_sint_sat(types::I64, f);
        self.b.ins().ireduce(types::I32, i)
    }

    /// `|f| < 2^63` (false for NaN).
    fn int_convertible(&mut self, f: V) -> V {
        let a = self.b.ins().fabs(f);
        let lim = self.b.ins().f64const(TWO_POW_63);
        self.b.ins().fcmp(FloatCC::LessThan, a, lim)
    }

    // ------------------------------------------------------- instructions

    fn emit(&mut self, pc: usize) {
        let insn = self.code.insns[pc];
        match insn {
            Insn::LdaUndefined => self.load_tag(pc, L::TAG_UNDEFINED),
            Insn::LdaNull => self.load_tag(pc, L::TAG_NULL),
            Insn::LdaHole => self.load_tag(pc, L::TAG_EMPTY),
            Insn::LdaTrue | Insn::LdaFalse => {
                let a = self.acc_addr();
                let v = self
                    .b
                    .ins()
                    .iconst(types::I8, i64::from(insn == Insn::LdaTrue));
                self.store_bool(a, v, false);
                self.next(pc);
            }
            Insn::LdaInt(i) => self.load_number(pc, f64::from(i)),
            Insn::LdaConst(c) => match self.code.consts.get(c as usize) {
                Some(ConstKind::Number(n)) => self.load_number(pc, *n),
                Some(ConstKind::String) => {
                    let src = self.pool_addr(c as usize);
                    let dst = self.acc_addr();
                    self.copy(dst, src);
                    self.next(pc);
                }
                _ => self.exec(pc),
            },
            Insn::LdaThisArg => {
                let src = self.ctx_load(PTR, rt::OFF_THIS);
                let dst = self.acc_addr();
                self.copy(dst, src);
                self.next(pc);
            }
            Insn::ThrowIfHole(_) => {
                let a = self.acc_addr();
                let hole = self.tag_is(a, L::TAG_EMPTY);
                let slow = self.cold_block();
                let next = self.blocks[pc + 1];
                self.b.ins().brif(hole, slow, &[], next, &[]);
                self.b.switch_to_block(slow);
                self.exec(pc);
            }
            Insn::Ldar(r) => {
                let src = self.reg_addr(r);
                let dst = self.acc_addr();
                self.copy(dst, src);
                self.next(pc);
            }
            Insn::Star(r) => {
                let dst = self.reg_addr(r);
                self.star(dst);
                self.next(pc);
            }
            Insn::Mov { src, dst } => {
                let s = self.reg_addr(src);
                let d = self.reg_addr(dst);
                self.copy(d, s);
                self.next(pc);
            }
            Insn::LdaArg(i) => {
                let argc = self.ctx_load(types::I64, rt::OFF_ARGC);
                let have = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::UnsignedGreaterThan, argc, i64::from(i));
                let yes = self.b.create_block();
                let no = self.b.create_block();
                self.b.ins().brif(have, yes, &[], no, &[]);
                self.b.switch_to_block(yes);
                let args = self.ctx_load(PTR, rt::OFF_ARGS);
                let src = self.b.ins().iadd_imm_s(args, i64::from(i) * L::SIZE as i64);
                let dst = self.acc_addr();
                self.copy(dst, src);
                self.next(pc);
                self.b.switch_to_block(no);
                let dst = self.acc_addr();
                self.store_tag(dst, L::TAG_UNDEFINED);
                self.next(pc);
            }
            Insn::Jump(t) => {
                let t = t as usize;
                if t <= pc {
                    self.backedge(pc, t);
                } else {
                    let blk = self.blocks[t];
                    self.b.ins().jump(blk, &[]);
                }
            }
            Insn::JumpIfTrue(t) => {
                let c = self.truthy_acc();
                self.branch(pc, c, t as usize);
            }
            Insn::JumpIfFalse(t) => {
                let c = self.truthy_acc();
                let c = self.b.ins().icmp_imm_s(IntCC::Equal, c, 0);
                self.branch(pc, c, t as usize);
            }
            Insn::JumpIfNullish(t) | Insn::JumpIfNotNullish(t) => {
                let a = self.acc_addr();
                let tag = self.tag(a);
                let cc = if matches!(insn, Insn::JumpIfNullish(_)) {
                    IntCC::UnsignedLessThanOrEqual
                } else {
                    IntCC::UnsignedGreaterThan
                };
                // undefined = 0, null = 1.
                let c = self.b.ins().icmp_imm_s(cc, tag, i64::from(L::TAG_NULL));
                self.branch(pc, c, t as usize);
            }
            Insn::JumpIfUndefined(t)
            | Insn::JumpIfNotUndefined(t)
            | Insn::JumpIfObject(t)
            | Insn::JumpIfNotHole(t) => {
                let (tag, eq) = match insn {
                    Insn::JumpIfUndefined(_) => (L::TAG_UNDEFINED, true),
                    Insn::JumpIfNotUndefined(_) => (L::TAG_UNDEFINED, false),
                    Insn::JumpIfObject(_) => (L::TAG_OBJECT, true),
                    _ => (L::TAG_EMPTY, false),
                };
                let a = self.acc_addr();
                let t0 = self.tag(a);
                let cc = if eq { IntCC::Equal } else { IntCC::NotEqual };
                let c = self.b.ins().icmp_imm_s(cc, t0, i64::from(tag));
                self.branch(pc, c, t as usize);
            }
            Insn::JumpIfIntEq { reg, value, target } => {
                let a = self.reg_addr(reg);
                let is_num = self.tag_is(a, L::TAG_NUMBER);
                let check = self.b.create_block();
                let next = self.blocks[pc + 1];
                self.b.ins().brif(is_num, check, &[], next, &[]);
                self.b.switch_to_block(check);
                let f = self.number(a);
                let k = self.b.ins().f64const(f64::from(value));
                let c = self.b.ins().fcmp(FloatCC::Equal, f, k);
                self.branch(pc, c, target as usize);
            }
            Insn::Binary { op, lhs } => self.binary(pc, op, lhs, Rhs::Acc),
            Insn::BinaryReg { op, lhs, rhs } => self.binary(pc, op, lhs, Rhs::Reg(rhs)),
            Insn::BinaryInt { op, lhs, imm } => self.binary(pc, op, lhs, Rhs::Imm(imm)),
            Insn::Unary(op) => self.unary(pc, op),
            Insn::GetNamed { obj, name, ic } => {
                if !self.get_named_inline(pc, obj, name, ic) {
                    self.prop(pc, self.helpers.get_named, obj, name, ic);
                }
            }
            Insn::SetNamed { obj, name, ic } => {
                if !self.set_named_inline(pc, obj, name, ic) {
                    self.prop(pc, self.helpers.set_named, obj, name, ic);
                }
            }
            Insn::LdaGlobal { name, ic } => {
                self.global_inline(pc, ic, false);
                self.global_fast(pc, self.helpers.lda_global_fast, ic);
                self.prop(pc, self.helpers.lda_global, 0, name, ic);
            }
            Insn::StaGlobal { name, ic } => {
                self.global_inline(pc, ic, true);
                self.global_fast(pc, self.helpers.sta_global_fast, ic);
                self.prop(pc, self.helpers.sta_global, 0, name, ic);
            }
            Insn::Call { .. } => {
                let site = self.calls
                    + i64::from(self.call_index[pc]) * std::mem::size_of::<rt::CallSite>() as i64;
                self.call_insn(pc, site);
            }
            Insn::GetKeyed { obj } => {
                // A miss of the inline paths (dense elements, typed
                // arrays) goes to the VM.
                self.get_keyed_paths(pc, obj);
                self.operand_call(pc, self.helpers.get_keyed, obj, 0, 0);
            }
            Insn::SetKeyed { obj, key } => {
                self.set_keyed_paths(pc, obj, key);
                if !self.set_keyed_inline(pc, obj, key) {
                    self.operand_call(pc, self.helpers.set_keyed, obj, key, 0);
                }
            }
            Insn::LdaEnv { depth, slot } => {
                self.env_inline(pc, depth, slot, false);
                self.operand_call(pc, self.helpers.lda_env, depth, slot, 0);
            }
            Insn::StaEnv { depth, slot } => {
                self.env_inline(pc, depth, slot, true);
                self.operand_call(pc, self.helpers.sta_env, depth, slot, 0);
            }
            // The caller pops the frame (the interpreter, or `rt` for a
            // direct call).
            Insn::Return => self.exit_return(pc),
            // Suspensions (generators, async functions): the interpreter
            // suspends the frame; a resumed frame re-enters compiled code
            // after the instruction (a leader).
            Insn::GeneratorStart | Insn::Yield | Insn::YieldRaw | Insn::Await => {
                self.exit_at(pc);
            }
            _ => self.exec(pc),
        }
    }

    /// Address of entry `i` of the constant pool.
    fn pool_addr(&mut self, i: usize) -> V {
        self.b.ins().iconst(PTR, self.pool + (i * L::SIZE) as i64)
    }

    fn load_tag(&mut self, pc: usize, tag: u8) {
        let a = self.acc_addr();
        self.store_tag(a, tag);
        self.next(pc);
    }

    fn load_number(&mut self, pc: usize, n: f64) {
        let a = self.acc_addr();
        let f = self.b.ins().f64const(n);
        self.store_number(a, f);
        self.next(pc);
    }

    fn binary(&mut self, pc: usize, op: BinOp, lhs: u32, rhs: Rhs) {
        if matches!(op, BinOp::Exp | BinOp::InstanceOf | BinOp::In) {
            self.exec(pc);
            return;
        }
        let slow = self.cold_block();
        // Operands: both must be Numbers.
        let la = self.reg_addr(lhs);
        let mut ok = self.tag_is(la, L::TAG_NUMBER);
        let ra = match rhs {
            Rhs::Acc => Some(self.acc_addr()),
            Rhs::Reg(r) => Some(self.reg_addr(r)),
            Rhs::Imm(_) => None,
        };
        if let Some(ra) = ra {
            let c = self.tag_is(ra, L::TAG_NUMBER);
            ok = self.b.ins().band(ok, c);
        }
        let fast = self.b.create_block();
        let is_eq = matches!(
            op,
            BinOp::Eq | BinOp::NotEq | BinOp::StrictEq | BinOp::StrictNotEq
        ) && ra.is_some();
        let generic = if is_eq { self.b.create_block() } else { slow };
        self.b.ins().brif(ok, fast, &[], generic, &[]);
        self.b.switch_to_block(fast);
        let x = self.number(la);
        let y = match (rhs, ra) {
            (Rhs::Imm(i), _) => self.b.ins().f64const(f64::from(i)),
            (_, Some(ra)) => self.number(ra),
            (_, None) => unreachable!("register operand without an address"),
        };
        // The accumulator's old value is a Number when it is the right
        // operand, so it can be overwritten without a release.
        let acc_plain = matches!(rhs, Rhs::Acc);
        let cmp = match op {
            BinOp::Lt => Some(FloatCC::LessThan),
            BinOp::Gt => Some(FloatCC::GreaterThan),
            BinOp::LtEq => Some(FloatCC::LessThanOrEqual),
            BinOp::GtEq => Some(FloatCC::GreaterThanOrEqual),
            BinOp::Eq | BinOp::StrictEq => Some(FloatCC::Equal),
            BinOp::NotEq | BinOp::StrictNotEq => Some(FloatCC::NotEqual),
            _ => None,
        };
        if let Some(cc) = cmp {
            let mut c = self.b.ins().fcmp(cc, x, y);
            if let (true, Some(ra)) = (is_eq, ra) {
                let done = self.b.create_block();
                let r = self.b.append_block_param(done, types::I8);
                self.b.ins().jump(done, &[BlockArg::Value(c)]);
                self.b.switch_to_block(generic);
                self.eq_generic(op, la, ra, done, slow);
                self.b.switch_to_block(done);
                c = r;
            }
            let acc = self.acc_addr();
            self.store_bool(acc, c, acc_plain && !is_eq);
            // Fuse the conditional jump that usually follows.
            match self.code.insns.get(pc + 1) {
                Some(&Insn::JumpIfFalse(t)) => {
                    let t = self.edge(pc + 1, t as usize);
                    let f = self.blocks[pc + 2];
                    self.b.ins().brif(c, f, &[], t, &[]);
                }
                Some(&Insn::JumpIfTrue(t)) => {
                    let t = self.edge(pc + 1, t as usize);
                    let f = self.blocks[pc + 2];
                    self.b.ins().brif(c, t, &[], f, &[]);
                }
                _ => self.next(pc),
            }
        } else {
            let r = match op {
                BinOp::Add => Some(self.b.ins().fadd(x, y)),
                BinOp::Sub => Some(self.b.ins().fsub(x, y)),
                BinOp::Mul => Some(self.b.ins().fmul(x, y)),
                BinOp::Div => Some(self.b.ins().fdiv(x, y)),
                _ => None,
            };
            let r = match r {
                Some(r) => r,
                None => match op {
                    BinOp::Rem => self.int_rem(x, la, y, slow),
                    _ => self.int_op(op, x, y, rhs, slow),
                },
            };
            let acc = self.acc_addr();
            if acc_plain {
                self.store_number_raw(acc, r);
            } else {
                self.store_number(acc, r);
            }
            self.next(pc);
        }
        self.b.switch_to_block(slow);
        if !matches!(rhs, Rhs::Imm(_)) {
            // Primitive operands (string concatenation, say) without the
            // full VM round trip.
            let vm_path = self.cold_block();
            let p = self.b.ins().iconst(PTR, pc as i64);
            let none = self.b.ins().iconst(PTR, 0);
            self.fast_helper(pc, self.helpers.binary_fast, p, none, vm_path);
            self.b.switch_to_block(vm_path);
        }
        self.exec(pc);
    }

    /// `x % y` for a non-negative int32 `x` (not -0) and a positive int32
    /// `y`; other operands go to `slow`.
    fn int_rem(&mut self, x: V, la: V, y: V, slow: Block) -> V {
        let xi = self.b.ins().fcvt_to_sint_sat(types::I32, x);
        let xb = self.b.ins().fcvt_from_sint(types::F64, xi);
        let x_int = self.b.ins().fcmp(FloatCC::Equal, xb, x);
        let x_bits = self.b.ins().load(types::I64, mem(), la, L::NUMBER_OFFSET);
        let x_pos = self
            .b
            .ins()
            .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, x_bits, 0);
        let yi = self.b.ins().fcvt_to_sint_sat(types::I32, y);
        let yb = self.b.ins().fcvt_from_sint(types::F64, yi);
        let y_int = self.b.ins().fcmp(FloatCC::Equal, yb, y);
        let y_pos = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThan, yi, 0);
        let a = self.b.ins().band(x_int, x_pos);
        let c = self.b.ins().band(y_int, y_pos);
        let ok = self.b.ins().band(a, c);
        let go = self.b.create_block();
        self.b.ins().brif(ok, go, &[], slow, &[]);
        self.b.switch_to_block(go);
        let r = self.b.ins().urem(xi, yi);
        self.b.ins().fcvt_from_uint(types::F64, r)
    }

    /// Bitwise operators and shifts on operands of magnitude < 2^63 (whose
    /// ToInt32 is a truncating conversion); others go to `slow`.
    fn int_op(&mut self, op: BinOp, x: V, y: V, rhs: Rhs, slow: Block) -> V {
        let mut ok = self.int_convertible(x);
        if !matches!(rhs, Rhs::Imm(_)) {
            let c = self.int_convertible(y);
            ok = self.b.ins().band(ok, c);
        }
        let go = self.b.create_block();
        self.b.ins().brif(ok, go, &[], slow, &[]);
        self.b.switch_to_block(go);
        let xi = self.emit_to_int32(x);
        let yi = match rhs {
            Rhs::Imm(i) => self.iconst32(i64::from(i)),
            _ => self.emit_to_int32(y),
        };
        // Cranelift masks shift amounts by the type width, as JS does.
        let (r, unsigned) = match op {
            BinOp::BitAnd => (self.b.ins().band(xi, yi), false),
            BinOp::BitOr => (self.b.ins().bor(xi, yi), false),
            BinOp::BitXor => (self.b.ins().bxor(xi, yi), false),
            BinOp::Shl => (self.b.ins().ishl(xi, yi), false),
            BinOp::Shr => (self.b.ins().sshr(xi, yi), false),
            BinOp::UShr => (self.b.ins().ushr(xi, yi), true),
            _ => unreachable!("not an integer operator: {op:?}"),
        };
        if unsigned {
            self.b.ins().fcvt_from_uint(types::F64, r)
        } else {
            self.b.ins().fcvt_from_sint(types::F64, r)
        }
    }

    fn unary(&mut self, pc: usize, op: UnOp) {
        match op {
            UnOp::Inc | UnOp::Dec | UnOp::Neg | UnOp::Plus | UnOp::ToNumeric | UnOp::BitNot => {
                let a = self.acc_addr();
                let is_num = self.tag_is(a, L::TAG_NUMBER);
                let fast = self.b.create_block();
                let slow = self.cold_block();
                self.b.ins().brif(is_num, fast, &[], slow, &[]);
                self.b.switch_to_block(fast);
                let f = self.number(a);
                let r = match op {
                    UnOp::Inc | UnOp::Dec => {
                        let one = self
                            .b
                            .ins()
                            .f64const(if op == UnOp::Inc { 1.0 } else { -1.0 });
                        Some(self.b.ins().fadd(f, one))
                    }
                    UnOp::Neg => Some(self.b.ins().fneg(f)),
                    UnOp::BitNot => {
                        let ok = self.int_convertible(f);
                        let go = self.b.create_block();
                        self.b.ins().brif(ok, go, &[], slow, &[]);
                        self.b.switch_to_block(go);
                        let i = self.emit_to_int32(f);
                        let n = self.b.ins().bnot(i);
                        Some(self.b.ins().fcvt_from_sint(types::F64, n))
                    }
                    _ => None,
                };
                if let Some(r) = r {
                    // The accumulator holds a Number: only the payload changes.
                    self.b.ins().store(mem(), r, a, L::NUMBER_OFFSET);
                }
                self.next(pc);
                self.b.switch_to_block(slow);
                self.exec(pc);
            }
            UnOp::Not => {
                let c = self.truthy_acc();
                let r = self.b.ins().icmp_imm_s(IntCC::Equal, c, 0);
                let a = self.acc_addr();
                self.store_bool(a, r, false);
                self.next(pc);
            }
            UnOp::TypeOf => {
                let a = self.acc_addr();
                let t = self.tag(a);
                let prim =
                    self.b
                        .ins()
                        .icmp_imm_s(IntCC::UnsignedLessThan, t, TYPEOF_NAMES.len() as i64);
                let fast = self.b.create_block();
                let slow = self.cold_block();
                self.b.ins().brif(prim, fast, &[], slow, &[]);
                self.b.switch_to_block(fast);
                let t64 = self.b.ins().uextend(PTR, t);
                let off = self.b.ins().imul_imm_s(t64, L::SIZE as i64);
                let base = self.pool_addr(self.code.consts.len());
                let src = self.b.ins().iadd(base, off);
                self.copy(a, src);
                self.next(pc);
                self.b.switch_to_block(slow);
                self.exec(pc);
            }
            UnOp::ToPropertyKey => {
                // Numbers, strings and symbols stay as they are (see the
                // VM's `unary_op`).
                let a = self.acc_addr();
                let t = self.tag(a);
                let n = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::Equal, t, i64::from(L::TAG_NUMBER));
                let s = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::Equal, t, i64::from(L::TAG_STRING));
                let y = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::Equal, t, i64::from(L::TAG_SYMBOL));
                let ns = self.b.ins().bor(n, s);
                let keep = self.b.ins().bor(ns, y);
                let fast = self.b.create_block();
                let slow = self.cold_block();
                self.b.ins().brif(keep, fast, &[], slow, &[]);
                self.b.switch_to_block(fast);
                self.next(pc);
                self.b.switch_to_block(slow);
                self.exec(pc);
            }
            _ => self.exec(pc),
        }
    }
}
