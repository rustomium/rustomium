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
use oxide_js_vm::object::kind_tags;
use oxide_js_vm::value::{RawValue, Value, raw_layout as L};

use crate::rt::{self, Helpers, ObjLayout};

mod calls;
pub(crate) mod compact;
pub(crate) mod elements;
mod globals;
mod keyed;
mod objects;
pub(crate) mod stubs;
mod tier;

pub(crate) const PTR: Type = types::I64;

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
pub(crate) enum Rhs {
    Acc,
    Reg(u32),
    Imm(i32),
    /// An immediate known at run time only (a shared stub's parameter, an
    /// `i32`).
    ImmV(V),
}

/// What translation needs of a code block, copied out of it so that it
/// can be translated on a worker thread ([`CodeBlock`] is not `Send`):
/// the instructions, exception handlers and register count, the kind of
/// each constant, and the address of the inline-cache sites (the code
/// block, which owns them, outlives its compiled code: compiled code runs
/// only for frames of that code block).
pub(crate) struct Source {
    pub(crate) insns: Vec<Insn>,
    /// Strict mode code.
    pub(crate) strict: bool,
    pub(crate) handlers: Vec<Handler>,
    pub(crate) num_regs: u32,
    pub(crate) consts: Vec<ConstKind>,
    /// Short string constants (property names), for the optimizing tier.
    pub(crate) strs: Vec<Option<String>>,
    ics: usize,
    /// Address of the keyed-load cache sites and their number.
    keyed: usize,
    keyed_len: usize,
    /// Each inline-cache site's head word (see `oxide_js_vm::ic`) when the
    /// code was submitted for compilation.
    ic_heads: Vec<u64>,
    /// Each site's polymorphic own-data entries (`oxide_js_vm::ic`, words
    /// 1..=3) when the code was submitted.
    ic_pics: Vec<[u64; oxide_js_vm::ic::PIC_ENTRIES]>,
    /// Each site's words 4..=6 (with words 1..=3: a prototype chain's
    /// objects and their shapes, `oxide_js_vm::ic`).
    ic_chain: Vec<[u64; 3]>,
    /// Each site's word 7 (`ADD`: the shape after the transition).
    ic_w7: Vec<u64>,
    /// The interpreter's feedback per instruction (`JitInfo` bits) when
    /// the code was submitted, if it recorded any: paths an instruction
    /// never took are left out (they go through the VM).
    pub(crate) feedback: Option<Vec<u8>>,
    /// Shapes of prototype-chain objects that optimized code may assume
    /// without a check (stable shapes, design-jsir.md §7.4; set by the
    /// optimizing tier, which records them as the code's dependencies).
    pub(crate) stable: Vec<u32>,
    /// The layouts of the receiver shapes of the own-data sites (shape,
    /// layout; set by the optimizing tier): JSIR's field operations accept
    /// any shape of those layouts (design-jsir.md §14.17).
    pub(crate) layouts: Vec<(u32, u32)>,
    /// The arguments (bit `i`: argument `i` of the first 64) that were not
    /// Numbers in a call that asked for optimized code (set by the
    /// optimizing tier from [`crate::rt::OptSlot::args_not_numbers`]):
    /// their registers are not speculated to hold Numbers.
    pub(crate) args_not_numbers: u64,
    /// Whether compiled code reads and writes compact objects in place
    /// (`docs/design-nursery.md` stage 4b; set from
    /// `Vm::jit_compact_objects` when the code is submitted). Without it,
    /// a compact object fails every inline guard (correct, slower), and
    /// no code for them is emitted.
    pub(crate) compact: bool,
    /// Whether the code follows forwarded compact cells to their
    /// slot-table cells in place (set from `Vm::jit_compact_forwarded`
    /// when the code is submitted: some compact object was forwarded).
    /// Without it, a forwarded cell fails the inline guards (the helpers
    /// follow it), and the compact paths have no forward check.
    pub(crate) follow_forwarded: bool,
    /// The `New` instructions that called a function object so far (the
    /// others never ran: `crate::inline::cold`).
    pub(crate) new_ran: Vec<u32>,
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
            strict: code.strict,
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
            keyed: code.keyed.as_ptr() as usize,
            keyed_len: code.keyed.len(),
            ic_heads: code.ics.iter().map(|s| s.0[0].get()).collect(),
            ic_pics: code
                .ics
                .iter()
                .map(|s| std::array::from_fn(|i| s.0[1 + i].get()))
                .collect(),
            ic_chain: code
                .ics
                .iter()
                .map(|s| std::array::from_fn(|i| s.0[4 + i].get()))
                .collect(),
            ic_w7: code.ics.iter().map(|s| s.0[7].get()).collect(),
            feedback: if std::env::var_os("OXJS_JIT_NO_FEEDBACK").is_some() {
                None
            } else {
                code.jit.feedback()
            },
            stable: Vec::new(),
            layouts: Vec::new(),
            args_not_numbers: 0,
            compact: true,
            follow_forwarded: true,
            new_ran: (0..code.insns.len())
                .filter(|&pc| {
                    matches!(code.insns[pc], Insn::New { .. }) && code.jit.new_target(pc).is_some()
                })
                .map(|pc| pc as u32)
                .collect(),
        }
    }

    /// The source of a shared stub (see [`stubs`]): the one instruction
    /// `insn`, no constants, sites or feedback (every path is emitted).
    pub(crate) fn stub(insn: Insn) -> Source {
        Source {
            insns: vec![insn],
            strict: false,
            handlers: Vec::new(),
            num_regs: 0,
            consts: Vec::new(),
            strs: Vec::new(),
            ics: 0,
            keyed: 0,
            keyed_len: 0,
            ic_heads: Vec::new(),
            ic_pics: Vec::new(),
            ic_chain: Vec::new(),
            ic_w7: Vec::new(),
            feedback: None,
            stable: Vec::new(),
            layouts: Vec::new(),
            args_not_numbers: 0,
            compact: true,
            follow_forwarded: true,
            new_ran: Vec::new(),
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

    /// The prototype chain of site `i` (a `PROTO_DATA` or `MISSING` site of
    /// depth 1..=4 when the code was submitted): per level, the object's
    /// value word and its shape.
    pub(crate) fn proto_chain(&self, i: u32) -> Option<Vec<(u64, u32)>> {
        use oxide_js_vm::ic::{head_depth, head_kind, kind};
        let h = self.ic_head(i);
        let d = head_depth(h);
        if !matches!(head_kind(h), kind::PROTO_DATA | kind::MISSING) || d > 4 {
            return None;
        }
        let p = self.ic_pics.get(i as usize)?;
        let c = self.ic_chain.get(i as usize)?;
        let w = [p[0], p[1], p[2], c[0], c[1], c[2]];
        // Compact prototypes (design-nursery.md stage 4b) are read in
        // place only by code that handles compact objects.
        if !self.compact
            && w[..d]
                .iter()
                .any(|&x| x as u32 & oxide_js_vm::COMPACT_BIT != 0)
        {
            return None;
        }
        Some(
            (0..d)
                .map(|k| {
                    let shapes = w[4 + k / 2];
                    let s = if k % 2 == 0 { shapes } else { shapes >> 32 };
                    let obj = (w[k] & 0xFFFF_FFFF_FFFF) | (L::TAG_OBJECT << L::TAG_SHIFT);
                    (obj, s as u32)
                })
                .collect(),
        )
    }

    /// What store site `i` did when the code was submitted, for stores
    /// into objects escape analysis removed (design-jsir.md §5.4): its
    /// receiver shape and slot, for an `ADD` the shape after the transition
    /// and the prototype chain (per level, the object's value word and its
    /// shape, `None` for a stable one); `None` for other kinds.
    pub(crate) fn store_site(&self, i: u32) -> Option<crate::ir::StoreSite> {
        use oxide_js_vm::ic::{head_depth, head_kind, head_shape, kind};
        let h = self.ic_head(i);
        let (shape, slot) = (head_shape(h), (h >> 48) as u32);
        match head_kind(h) {
            kind::OWN_DATA => Some(crate::ir::StoreSite {
                shape,
                slot,
                to: None,
                chain: Vec::new(),
            }),
            kind::ADD => {
                let d = head_depth(h);
                if d > 4 {
                    return None;
                }
                let p = self.ic_pics.get(i as usize)?;
                let c = self.ic_chain.get(i as usize)?;
                let w = [p[0], p[1], p[2], c[0], c[1], c[2]];
                if !self.compact
                    && w[..d]
                        .iter()
                        .any(|&x| x as u32 & oxide_js_vm::COMPACT_BIT != 0)
                {
                    return None;
                }
                let chain = (0..d)
                    .map(|k| {
                        let shapes = w[4 + k / 2];
                        let s = if k % 2 == 0 { shapes } else { shapes >> 32 } as u32;
                        let obj = (w[k] & 0xFFFF_FFFF_FFFF) | (L::TAG_OBJECT << L::TAG_SHIFT);
                        (obj, (!self.stable.contains(&s)).then_some(s))
                    })
                    .collect();
                Some(crate::ir::StoreSite {
                    shape,
                    slot,
                    to: Some(*self.ic_w7.get(i as usize)? as u32),
                    chain,
                })
            }
            _ => None,
        }
    }

    /// Site `i`'s head word when the code was submitted.
    pub(crate) fn ic_head(&self, i: u32) -> u64 {
        self.ic_heads.get(i as usize).copied().unwrap_or(0)
    }

    /// The shapes and slots of site `i`'s own-data resolutions when the
    /// code was submitted: its head (if an own data property) and its
    /// polymorphic entries.
    pub(crate) fn own_data_cases(&self, i: u32) -> Vec<(u32, u64)> {
        use oxide_js_vm::ic::{head_kind, head_shape, kind};
        let head = self.ic_head(i);
        if head_kind(head) != kind::OWN_DATA {
            return Vec::new();
        }
        let mut v = vec![(head_shape(head), head >> 48)];
        if let Some(p) = self.ic_pics.get(i as usize) {
            for &e in p {
                if head_kind(e) == kind::OWN_DATA && !v.iter().any(|c| c.0 == head_shape(e)) {
                    v.push((head_shape(e), e >> 48));
                }
            }
        }
        v
    }

    /// The receiver shapes site `i` held when the code was submitted (its
    /// head's, and its polymorphic entries' for an own data property).
    pub(crate) fn site_shapes(&self, i: u32) -> Vec<u32> {
        use oxide_js_vm::ic::{head_kind, head_shape, kind};
        let head = self.ic_head(i);
        match head_kind(head) {
            kind::OWN_DATA => self.own_data_cases(i).into_iter().map(|c| c.0).collect(),
            kind::PROTO_DATA | kind::MISSING | kind::ADD => vec![head_shape(head)],
            _ => Vec::new(),
        }
    }

    /// The address of inline-cache site `i`.
    pub(crate) fn ic_addr(&self, i: u32) -> Option<i64> {
        let i = i as usize;
        (i < self.ic_heads.len())
            .then(|| (self.ics + i * std::mem::size_of::<InlineCache>()) as i64)
    }

    /// The address of keyed-load cache site `i`.
    pub(crate) fn keyed_addr(&self, i: u32) -> Option<i64> {
        let i = i as usize;
        (i < self.keyed_len).then(|| {
            (self.keyed + i * std::mem::size_of::<oxide_js_bytecode::code::KeyedCache>()) as i64
        })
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

/// Who decides where the code of one bytecode instruction continues and
/// what runs before it leaves compiled code (design-jsir.md §13.2 item 1).
/// The per-instruction emitters ([`Tx::emit`] and what it calls) never
/// name a continuation block themselves: they ask [`Tx::next_block`],
/// [`Tx::next`], [`Tx::edge`], [`Tx::fuse_jump`] and [`Tx::ret`], which
/// answer from the driver.
pub(crate) enum Driver {
    /// [`translate`]'s loop over the instructions (the baseline): the next
    /// instruction's block, [`Tx::edge`]'s blocks for jump targets
    /// (back-edges through [`Tx::backedge`]), nothing written back at exits.
    Pc,
    /// An external driver (`ir::lower`) that emits one instruction at a
    /// time with an explicit continuation.
    Ext(Cont),
    /// A shared stub (see [`stubs`]): the instruction's operands are the
    /// stub's parameters.
    Stub(StubCont),
}

/// The parameters and the continuation of a shared stub (see
/// [`Driver::Stub`]): register operands [`STUB_A`] and [`STUB_B`] are the
/// registers numbered `a` and `b`, the inline-cache site is `site`, the
/// instruction's pc `pc`; `next` returns `pc + 1`. A helper's result is
/// returned as it is (the stub's caller resumes from it).
pub(crate) struct StubCont {
    pub(crate) next: Block,
    pub(crate) a: V,
    pub(crate) b: V,
    pub(crate) site: V,
    pub(crate) pc: V,
}

/// Placeholder register operands of a stub's instruction (see
/// [`StubCont`]).
pub(crate) const STUB_A: u32 = u32::MAX - 1;
pub(crate) const STUB_B: u32 = u32::MAX - 2;

/// The continuation of one instruction emitted for an external driver
/// (see [`Driver::Ext`]).
pub(crate) struct Cont {
    /// The block that continues with the next instruction.
    pub(crate) next: Block,
    /// The block that continues at the instruction's jump target in
    /// compiled code; `None`: a helper that returns the target leaves
    /// compiled code there (after [`Cont::exit_stores`]).
    pub(crate) target: Option<Block>,
    /// Stores into this frame's registers before any exit: the driver's
    /// register values that are not in the frame (an exit after a helper
    /// pushed frames finds this frame's registers through `depth`).
    pub(crate) exit_stores: Vec<ExitStore>,
    /// The number of frames when the code was entered (see
    /// [`Tx::frame_depth`]); needed if `exit_stores` is not empty.
    pub(crate) depth: Option<V>,
    /// Exits to the interpreter at a jump target without a `target`
    /// block, filled by [`Tx::fill_cont_exits`]: `(block, pc)`.
    pub(crate) pending_exits: Vec<(Block, usize)>,
}

/// A value an external driver writes back to register `reg` before an exit
/// (see [`Cont::exit_stores`]).
#[derive(Clone, Copy)]
pub(crate) struct ExitStore {
    pub(crate) reg: u32,
    pub(crate) value: V,
    pub(crate) boxing: Boxing,
}

/// How a value held in a machine register is written to the frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Boxing {
    /// An `i32` Number.
    Int32,
    /// An `f64` Number.
    Float64,
    /// An `i8` Boolean.
    Bool,
}

pub(crate) struct Tx<'a, 'b> {
    pub(crate) b: FunctionBuilder<'b>,
    pub(crate) code: &'a Source,
    helpers: &'a Helpers,
    /// The context block pointer (the function's first parameter).
    ctx: V,
    blocks: Vec<Block>,
    pub(crate) dispatch: Block,
    /// Exit for entries at instructions that are not leaders (from the
    /// dispatch only; other exits return directly, see [`Tx::resume`]).
    pub(crate) exit: Block,
    sig_exec: SigRef,
    sig_safepoint: SigRef,
    sig_truthy: SigRef,
    sig_assign: SigRef,
    sig_prop: SigRef,
    /// The stubs' signatures (`stubs::STUB_CC`).
    sig_stub_prop: SigRef,
    sig_stub_call: SigRef,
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
    sig_push: SigRef,
    /// Baseline translation: the register file's address loaded in a
    /// block, reused by later register accesses in that block until a call
    /// (helpers may move the value stack) or a frame switch.
    regs_known: Option<(Block, V)>,
    /// Baseline translation, within a sequence of [`simple`] instructions
    /// sharing one block: the accumulator's word as last stored or loaded
    /// there (no load after a store of a known word).
    acc_known: Option<(Block, V)>,
    /// Whether the instruction being translated is [`simple`] (only then
    /// is `acc_known` read or written).
    acc_track: bool,
    /// Set by [`Tx::next`] when the next instruction continues in the
    /// current block instead of a block of its own.
    merged: bool,
    /// Where the instruction being emitted continues (see [`Driver`]).
    pub(crate) drv: Driver,
    /// A scratch stack slot of two words (see [`Tx::spill`]).
    scratch: Option<cranelift_codegen::ir::StackSlot>,
    /// Signatures imported on first use (JSIR only): `h_push_virtual`,
    /// `h_check_root`.
    sig_push_virtual: Option<SigRef>,
    /// The materialization buffer of JSIR code (`Tx::mat_buf_addr`).
    mat_buf: Option<cranelift_codegen::ir::StackSlot>,
    sig_check_root: Option<SigRef>,
    /// The argument slots of direct WebAssembly calls (`Tx::wasm_slots`).
    wasm_slots: Option<cranelift_codegen::ir::StackSlot>,
}

pub(crate) fn mem() -> MemFlagsData {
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
    // The VM's pinned `typeof` strings (shared with the interpreter),
    // "function" last (`Tx::typeof_object`).
    v.extend_from_slice(&vm.typeof_raws()[..oxide_js_vm::vm::TYPEOF_NAMES.len()]);
    v.into_boxed_slice()
}

/// `typeof` of a primitive value, by tag (objects and the empty marker are
/// left to the VM).
const TYPEOF_NAMES: [&str; 7] = {
    let n = oxide_js_vm::vm::TYPEOF_NAMES;
    [n[0], n[1], n[2], n[3], n[4], n[5], n[6]]
};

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
            | Insn::RequireObjectCoercible
    )
}

/// Instructions whose baseline translation is one straight path that
/// ends in a single jump to the next instruction, stores the accumulator
/// only through the tracked stores, and never refers to the next
/// instruction's block otherwise: the next instruction, if it is not a
/// leader, is translated into the same block (see [`Tx::next`]).
fn simple(insn: &Insn, consts: &[ConstKind]) -> bool {
    match insn {
        Insn::LdaConst(c) => matches!(
            consts.get(*c as usize),
            Some(ConstKind::Number(_) | ConstKind::String)
        ),
        Insn::LdaUndefined
        | Insn::LdaNull
        | Insn::LdaHole
        | Insn::LdaTrue
        | Insn::LdaFalse
        | Insn::LdaInt(_)
        | Insn::Ldar(_)
        | Insn::Star(_)
        | Insn::Mov { .. }
        | Insn::LdaThisArg => true,
        _ => false,
    }
}

/// Step accounting: compiled code charges the step budget once per *run*
/// (a maximal sequence of instructions entered only at its first one, the
/// leader), with the run's length, so it counts the instructions it
/// executes like the interpreter does. Leaders: the first instruction,
/// jump and handler targets, and every instruction after a branch, a VM
/// call or an exit. Returns the run's cost at each leader (its length,
/// less the instructions the interpreter fuses with the previous one), 0
/// elsewhere.
pub(crate) fn run_lengths(code: &Source) -> Vec<u32> {
    run_lengths_of(&code.insns, &code.handlers)
}

/// [`run_lengths`] of instructions `insns` with exception handlers
/// `handlers` (the template baseline reads the code block in place).
pub(crate) fn run_lengths_of(insns: &[Insn], handlers: &[Handler]) -> Vec<u32> {
    let n = insns.len();
    let mut lead = vec![false; n + 1];
    lead[0] = true;
    for h in handlers {
        if let Some(l) = lead.get_mut(h.target as usize) {
            *l = true;
        }
    }
    for (pc, insn) in insns.iter().enumerate() {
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
            && match (insns[pc - 1], insns[pc]) {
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
pub(crate) fn light(insn: &Insn) -> bool {
    matches!(
        insn,
        Insn::CreateObject { .. }
            | Insn::CreateArray
            | Insn::ArrayPush(_)
            | Insn::ArrayHole(_)
            | Insn::CreateClosure(_)
            | Insn::PushEnv(_)
            | Insn::PopEnv
            | Insn::CopyEnv
            | Insn::CreateMappedArguments(_)
            | Insn::CreateUnmappedArguments
            | Insn::LdaArgc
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
            | Insn::RequireObjectCoercible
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
    /// Address of the optimized code's [`rt::Deps`] (0: it depends on no
    /// stable shape).
    pub(crate) deps: usize,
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
) -> Option<()> {
    let n = code.insns.len();
    if !code.compilable() {
        return None;
    }
    let (mut tx, entry_pc) = Tx::new(func, fctx, code, data, helpers, cc);
    let exit = tx.exit;
    tx.emit_tier_up_entry(entry_pc);
    tx.emit_dispatch(n);
    tx.b.switch_to_block(exit);
    let r = tx.b.block_params(exit)[0];
    tx.b.ins().return_(&[r]);
    let mut hist = histogram_enabled().then(std::collections::HashMap::<String, (u64, u64)>::new);
    for pc in 0..n {
        let before = tx.b.func.dfg.num_insts();
        if !std::mem::take(&mut tx.merged) {
            let block = tx.blocks[pc];
            tx.b.switch_to_block(block);
        }
        tx.acc_track = simple(&tx.code.insns[pc], &tx.code.consts);
        // The bytecode pc, shown as `@xxxx` in dumps (`OXJS_JIT_DUMP`).
        tx.b.set_srcloc(cranelift_codegen::ir::SourceLoc::new(pc as u32));
        if tx.runs[pc] > 0 {
            if rt::trace_enabled() {
                // The leader trace (design-template-baseline.md §10.3).
                let ctx = tx.ctx();
                let p = tx.iconst32(pc as i64);
                tx.call(tx.sig_exec, rt::trace_helper(), &[ctx, p]);
            }
            tx.charge(tx.runs[pc]);
        }
        if ext_driver_check() {
            tx.emit_ext_check(pc);
        } else {
            tx.emit(pc);
        }
        while let Some((blk, from, target)) = tx.pending_edges.pop() {
            tx.b.switch_to_block(blk);
            tx.backedge(from, target);
        }
        if let Some(h) = hist.as_mut() {
            let e = h.entry(opcode_name(&tx.code.insns[pc])).or_default();
            e.0 += 1;
            e.1 += (tx.b.func.dfg.num_insts() - before) as u64;
        }
    }
    if let Some(h) = hist {
        merge_histogram(h);
    }
    // Past the last instruction: the implicit `return undefined`.
    let block = tx.blocks[n];
    tx.b.switch_to_block(block);
    let acc = tx.acc_addr();
    tx.store_tag(acc, L::UNDEFINED);
    tx.exit_return(n);
    tx.b.seal_all_blocks();
    tx.b.finalize(config);
    Some(())
}

/// `OXJS_JIT_HIST=1`: a per-opcode histogram of the baseline's Cranelift
/// IR (instructions created per bytecode instruction, including its
/// back-edge code), process-wide, printed with the statistics.
pub(crate) fn histogram_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_JIT_HIST").is_some_and(|v| v == "1"))
}

type Histogram = std::collections::HashMap<String, (u64, u64)>;

fn histogram() -> &'static std::sync::Mutex<Histogram> {
    static H: std::sync::OnceLock<std::sync::Mutex<Histogram>> = std::sync::OnceLock::new();
    H.get_or_init(Default::default)
}

/// The opcode of `insn` (its `Debug` name without operands).
fn opcode_name(insn: &Insn) -> String {
    let s = format!("{insn:?}");
    let end = s.find(|c: char| !c.is_alphanumeric()).unwrap_or(s.len());
    s[..end].to_string()
}

fn merge_histogram(h: Histogram) {
    if let Ok(mut g) = histogram().lock() {
        for (k, (n, ir)) in h {
            let e = g.entry(k).or_default();
            e.0 += n;
            e.1 += ir;
        }
    }
}

/// Prints the histogram of [`histogram_enabled`] (if on): opcode, count,
/// IR instructions per instruction, share of the IR.
pub(crate) fn print_histogram() {
    if !histogram_enabled() {
        return;
    }
    let Ok(g) = histogram().lock() else {
        return;
    };
    let insns: u64 = g.values().map(|e| e.0).sum();
    let ir: u64 = g.values().map(|e| e.1).sum();
    crate::stats_line(&format!(
        "oxjs-jit-hist: {insns} instructions, {ir} IR instructions, {:.1} per instruction",
        ir as f64 / insns.max(1) as f64
    ));
    let mut v: Vec<_> = g.iter().collect();
    v.sort_by_key(|(_, e)| std::cmp::Reverse(e.1));
    for (k, (n, i)) in v.into_iter().take(25) {
        crate::stats_line(&format!(
            "oxjs-jit-hist: {k:<20} {n:>8} {:>7.1} {:>5.1}%",
            *i as f64 / (*n).max(1) as f64,
            100.0 * *i as f64 / ir.max(1) as f64
        ));
    }
}

impl<'a, 'b> Tx<'a, 'b> {
    /// The translation state for `code` in `func` (whose signature is
    /// already set): helper signatures imported, the entry block filled up
    /// to the loads of the accumulator's and the VM's addresses (the
    /// builder is left in it), a block per instruction (and the implicit
    /// return), the dispatch block (parameter: the entry pc) and the exit
    /// block (parameter: the exit code) created but empty. Returns the
    /// entry pc (the function's second parameter) too. The driver is
    /// [`Driver::Pc`].
    pub(crate) fn new(
        func: &'b mut Function,
        fctx: &'b mut FunctionBuilderContext,
        code: &'a Source,
        data: Data,
        helpers: &'a Helpers,
        cc: CallConv,
    ) -> (Tx<'a, 'b>, V) {
        let n = code.insns.len();
        let mut b = FunctionBuilder::new(func, fctx);
        let sig_exec = b.import_signature(sig(cc, &[PTR, types::I32], Some(types::I64)));
        let sig_safepoint = b.import_signature(sig(cc, &[PTR, types::I32], Some(types::I64)));
        let sig_truthy = b.import_signature(sig(cc, &[PTR], Some(types::I32)));
        let sig_assign = b.import_signature(sig(cc, &[PTR, PTR, PTR], None));
        let sig_prop = b.import_signature(sig(
            cc,
            &[PTR, types::I32, types::I32, PTR, types::I32],
            Some(types::I64),
        ));
        let sig_strict_eq = b.import_signature(sig(cc, &[PTR, PTR, PTR], Some(types::I32)));
        let sig_fast = b.import_signature(sig(cc, &[PTR, PTR, PTR, PTR], Some(types::I32)));
        let sig_call = b.import_signature(sig(cc, &[PTR, PTR], Some(types::I64)));
        let sig_stub_prop = b.import_signature(stubs::StubKind::GetNamed.signature(cc));
        let sig_stub_call = b.import_signature(stubs::StubKind::Call.signature(cc));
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

        let tx = Tx {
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
            sig_assign,
            sig_prop,
            sig_stub_prop,
            sig_stub_call,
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
            sig_push,
            regs_known: None,
            acc_known: None,
            acc_track: false,
            merged: false,
            drv: Driver::Pc,
            scratch: None,
            sig_push_virtual: None,
            mat_buf: None,
            sig_check_root: None,
            wasm_slots: None,
        };
        (tx, entry_pc)
    }
}

/// `OXJS_JIT_EXT_DRIVER=1` (a check of [`Driver::Ext`]): the baseline
/// translation emits every instruction through an external driver's
/// continuation, as `ir::lower` does, with no block for back-edge targets
/// (the code leaves for the interpreter at loop headers).
fn ext_driver_check() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_JIT_EXT_DRIVER").is_some_and(|v| v == "1"))
}

impl Tx<'_, '_> {
    /// Emits instruction `pc` through [`Driver::Ext`] (see
    /// [`ext_driver_check`]).
    fn emit_ext_check(&mut self, pc: usize) {
        let target = target(&self.code.insns[pc])
            .map(|t| t as usize)
            .filter(|&t| t > pc && t < self.blocks.len())
            .map(|t| self.blocks[t]);
        self.drv = Driver::Ext(Cont {
            next: self.blocks[pc + 1],
            target,
            exit_stores: Vec::new(),
            depth: None,
            pending_exits: Vec::new(),
        });
        self.emit(pc);
        self.fill_cont_exits();
        self.drv = Driver::Pc;
    }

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
        self.forget_frame();
        self.b.inst_results(inst).first().copied()
    }

    /// After a call: the value stack may have moved and the accumulator
    /// may have changed.
    pub(crate) fn forget_frame(&mut self) {
        self.regs_known = None;
        self.acc_known = None;
    }

    /// The context block pointer.
    fn ctx(&mut self) -> V {
        self.ctx
    }

    /// Loads field `off` of the context block.
    pub(crate) fn ctx_load(&mut self, ty: Type, off: i32) -> V {
        let c = self.ctx();
        self.b.ins().load(ty, self.ctx_mem, c, off)
    }

    /// Stores field `off` of the context block.
    fn ctx_store(&mut self, v: V, off: i32) {
        if off == rt::OFF_REGS {
            self.regs_known = None;
        }
        let c = self.ctx();
        self.b.ins().store(self.ctx_mem, v, c, off);
    }

    /// The block being filled, in the baseline translation (the caches
    /// `regs_known` and `acc_known` are only kept there).
    fn base_block(&self) -> Option<Block> {
        if !matches!(self.drv, Driver::Pc) {
            return None;
        }
        self.b.current_block()
    }

    fn regs(&mut self) -> V {
        let cur = self.base_block();
        if let (Some(c), Some((b, v))) = (cur, self.regs_known)
            && b == c
        {
            return v;
        }
        let v = self.ctx_load(PTR, rt::OFF_REGS);
        self.regs_known = cur.map(|c| (c, v));
        v
    }

    pub(crate) fn reg_addr(&mut self, r: u32) -> V {
        if let Some(i) = self.stub_reg(r) {
            return self.reg_addr_dyn(i);
        }
        let regs = self.regs();
        if r == 0 {
            return regs;
        }
        self.b.ins().iadd_imm_s(regs, i64::from(r) * L::SIZE as i64)
    }

    /// A stub's register operand `r` ([`STUB_A`] or [`STUB_B`]): the `i32`
    /// register number it stands for.
    fn stub_reg(&self, r: u32) -> Option<V> {
        match &self.drv {
            Driver::Stub(c) if r == STUB_A => Some(c.a),
            Driver::Stub(c) if r == STUB_B => Some(c.b),
            _ => None,
        }
    }

    /// The address of the register whose number is the `i32` value `i`.
    pub(crate) fn reg_addr_dyn(&mut self, i: V) -> V {
        let regs = self.regs();
        let i = self.b.ins().uextend(types::I64, i);
        let off = self.b.ins().ishl_imm_s(i, 3);
        self.b.ins().iadd(regs, off)
    }

    /// The word of register `r` (one load at an offset from the register
    /// file, no address computation).
    pub(crate) fn reg_word(&mut self, r: u32) -> V {
        if self.stub_reg(r).is_some() {
            let a = self.reg_addr(r);
            return self.b.ins().load(types::I64, mem(), a, 0);
        }
        let regs = self.regs();
        let off = i32::try_from(u64::from(r) * L::SIZE as u64).expect("checked by `compilable`");
        self.b.ins().load(types::I64, mem(), regs, off)
    }

    /// Stores word `w` into register `r`.
    pub(crate) fn store_reg_word(&mut self, r: u32, w: V) {
        if self.stub_reg(r).is_some() {
            let a = self.reg_addr(r);
            self.b.ins().store(mem(), w, a, 0);
            return;
        }
        let regs = self.regs();
        let off = i32::try_from(u64::from(r) * L::SIZE as u64).expect("checked by `compilable`");
        self.b.ins().store(mem(), w, regs, off);
    }

    /// The accumulator's word if a [`simple`] instruction stored or loaded
    /// it earlier in the current block.
    fn acc_word_known(&self, a: V) -> Option<V> {
        if !self.acc_track || a != self.acc_ptr {
            return None;
        }
        match (self.base_block(), self.acc_known) {
            (Some(c), Some((b, w))) if b == c => Some(w),
            _ => None,
        }
    }

    /// Records the word just stored to or loaded from `a` (if it is the
    /// accumulator, in a [`simple`] instruction).
    fn note_word(&mut self, a: V, w: Option<V>) {
        if a == self.acc_ptr {
            self.acc_known = match (self.acc_track, w, self.base_block()) {
                (true, Some(w), Some(c)) => Some((c, w)),
                _ => None,
            };
        }
    }

    pub(crate) fn acc_addr(&mut self) -> V {
        self.acc_ptr
    }

    /// The VM's address.
    pub(crate) fn vm_addr(&mut self) -> V {
        self.vm_ptr
    }

    /// The word (all 64 bits) of the raw value at `a` (see
    /// `oxide_js_vm::value::raw_layout`).
    fn word(&mut self, a: V) -> V {
        if let Some(w) = self.acc_word_known(a) {
            return w;
        }
        let w = self.b.ins().load(types::I64, mem(), a, 0);
        self.note_word(a, Some(w));
        w
    }

    /// The tag of word `w` (its top 16 bits; doubles have smaller ones).
    fn tag_of(&mut self, w: V) -> V {
        self.b.ins().ushr_imm_s(w, i64::from(L::TAG_SHIFT))
    }

    /// Whether word `w` has tag `tag` (one of the `raw_layout::TAG_*`).
    pub(crate) fn w_has_tag(&mut self, w: V, tag: u64) -> V {
        let t = self.tag_of(w);
        self.b.ins().icmp_imm_s(IntCC::Equal, t, tag as i64)
    }

    /// For object word `w` (`is_obj`: whether it has the object tag): the
    /// flags "a slot-table cell" and "a compact object" (bit 31 of the
    /// handle index, `oxide_js_gc::COMPACT_BIT`; such an index is past the
    /// cell table and its flag array).
    pub(crate) fn split_compact(&mut self, w: V, is_obj: V) -> (V, V) {
        let bit = self
            .b
            .ins()
            .band_imm_s(w, i64::from(oxide_js_vm::COMPACT_BIT));
        let c = self.b.ins().icmp_imm_s(IntCC::NotEqual, bit, 0);
        let compact = self.b.ins().band(is_obj, c);
        let nc = self.b.ins().icmp_imm_s(IntCC::Equal, bit, 0);
        let cell = self.b.ins().band(is_obj, nc);
        (cell, compact)
    }

    /// Whether the value at `a` has tag `tag`.
    fn has_tag(&mut self, a: V, tag: u64) -> V {
        let w = self.word(a);
        self.w_has_tag(w, tag)
    }

    /// Whether word `w` is exactly `bits` (`undefined`, `null`, the empty
    /// marker, a Boolean).
    fn w_is(&mut self, w: V, bits: u64) -> V {
        self.b.ins().icmp_imm_s(IntCC::Equal, w, bits as i64)
    }

    /// Whether the value at `a` is exactly `bits`.
    fn is_bits(&mut self, a: V, bits: u64) -> V {
        let w = self.word(a);
        self.w_is(w, bits)
    }

    /// Whether word `w` is a double (a Number may also be an int32 word:
    /// see [`Tx::w_is_num`]).
    fn w_is_double(&mut self, w: V) -> V {
        self.b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThan, w, L::FIRST_TAGGED as i64)
    }

    /// Whether word `w` is a Number (a double or an int32 word).
    pub(crate) fn w_is_num(&mut self, w: V) -> V {
        self.b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThan, w, L::END_NUMBER as i64)
    }

    /// Whether word `w` is an int32 word.
    pub(crate) fn w_is_int32(&mut self, w: V) -> V {
        self.w_has_tag(w, L::TAG_INT32)
    }

    /// The `f64` of int32 word `w`.
    pub(crate) fn w_int32_f64(&mut self, w: V) -> V {
        let i = self.b.ins().ireduce(types::I32, w);
        self.b.ins().fcvt_from_sint(types::F64, i)
    }

    /// The int32 word of `i` (an `i32`).
    pub(crate) fn int32_word(&mut self, i: V) -> V {
        let w = self.b.ins().uextend(types::I64, i);
        self.b
            .ins()
            .bor_imm_s(w, (L::TAG_INT32 << L::TAG_SHIFT) as i64)
    }

    /// Stores the Number `i` (an `i32`): an int32 word, or a double while
    /// int32 words are disabled (`oxide_js_vm::value::int32_words`).
    pub(crate) fn store_int(&mut self, a: V, i: V) {
        if oxide_js_vm::value::int32_words() {
            let w = self.int32_word(i);
            self.store_word0(a, w);
        } else {
            let f = self.b.ins().fcvt_from_sint(types::F64, i);
            self.store_number_raw(a, f);
        }
    }

    /// Stores the Number `u` (an `i32` read as unsigned): an int32 word if
    /// it fits, else a double.
    pub(crate) fn store_uint(&mut self, a: V, u: V) {
        if oxide_js_vm::value::int32_words() {
            let fits = self
                .b
                .ins()
                .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, u, 0);
            let w = self.int32_word(u);
            let f = self.b.ins().fcvt_from_uint(types::F64, u);
            let d = self.b.ins().bitcast(types::I64, MemFlagsData::new(), f);
            let w = self.b.ins().select(fits, w, d);
            self.store_word0(a, w);
        } else {
            let f = self.b.ins().fcvt_from_uint(types::F64, u);
            self.store_number_raw(a, f);
        }
    }

    /// `x op y` on int32s (`Add`, `Sub`, `Mul`) as an `i32` and whether it
    /// is exact (no overflow, not -0).
    pub(crate) fn int_arith(&mut self, op: BinOp, x: V, y: V) -> (V, V) {
        let a = self.b.ins().sextend(types::I64, x);
        let b = self.b.ins().sextend(types::I64, y);
        let w = match op {
            BinOp::Add => self.b.ins().iadd(a, b),
            BinOp::Sub => self.b.ins().isub(a, b),
            _ => self.b.ins().imul(a, b),
        };
        let n = self.b.ins().ireduce(types::I32, w);
        let back = self.b.ins().sextend(types::I64, n);
        let mut ok = self.b.ins().icmp(IntCC::Equal, back, w);
        if op == BinOp::Mul {
            // 0 with a negative operand is -0.
            let zero = self.b.ins().icmp_imm_s(IntCC::Equal, n, 0);
            let or = self.b.ins().bor(x, y);
            let neg = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, or, 0);
            let bad = self.b.ins().band(zero, neg);
            let good = self.b.ins().bxor_imm_s(bad, 1);
            ok = self.b.ins().band(ok, good);
        }
        (n, ok)
    }

    /// Whether word `w` is `undefined` or `null`.
    fn w_is_nullish(&mut self, w: V) -> V {
        let x = self.b.ins().band_imm_s(w, !1);
        self.b
            .ins()
            .icmp_imm_s(IntCC::Equal, x, L::UNDEFINED as i64)
    }

    /// The bits at `a` as an `f64` (the Number only if `a` holds a double).
    fn load_f64(&mut self, a: V) -> V {
        self.b.ins().load(types::F64, mem(), a, 0)
    }

    /// The Number at `a` as an `f64`, or a jump to `fail`. A double that is
    /// not a NaN is recognized with a float compare of the loaded value with
    /// itself (no integer load of a word just stored from a float register:
    /// store forwarding across register files is slower); NaN-boxed words
    /// (int32 words included, converted there) and NaNs take an integer
    /// test in a cold block.
    pub(crate) fn checked_number(&mut self, a: V, fail: Block) -> V {
        self.number_or(a, Some(fail))
    }

    /// [`Tx::checked_number`]; without `fail`, the value is known to be a
    /// Number.
    fn number_or(&mut self, a: V, fail: Option<Block>) -> V {
        let x = self.load_f64(a);
        let ord = self.b.ins().fcmp(FloatCC::Ordered, x, x);
        let cont = self.b.create_block();
        let r = self.b.append_block_param(cont, types::F64);
        let nan = self.cold_block();
        self.b
            .ins()
            .brif(ord, cont, &[BlockArg::Value(x)], nan, &[]);
        self.b.switch_to_block(nan);
        let w = self.word(a);
        self.word_number(w, x, fail, cont);
        self.b.switch_to_block(cont);
        r
    }

    /// In a block reached for a word `w` whose `f64` view `x` is a NaN:
    /// jumps to `cont` with the Number as an `f64` (an int32 word
    /// converted, a NaN double as it is), or to `fail` for other words
    /// (`None`: `w` is known to be a Number).
    fn word_number(&mut self, w: V, x: V, fail: Option<Block>, cont: Block) {
        let int = self.w_is_int32(w);
        let int_b = self.cold_block();
        let other = self.cold_block();
        self.b.ins().brif(int, int_b, &[], other, &[]);
        self.b.switch_to_block(int_b);
        let f = self.w_int32_f64(w);
        self.b.ins().jump(cont, &[BlockArg::Value(f)]);
        self.b.switch_to_block(other);
        match fail {
            Some(fail) => {
                let isd = self.w_is_double(w);
                self.b
                    .ins()
                    .brif(isd, cont, &[BlockArg::Value(x)], fail, &[]);
            }
            None => {
                self.b.ins().jump(cont, &[BlockArg::Value(x)]);
            }
        }
    }

    /// Whether word `w` refers to a primitive table entry (a string,
    /// symbol or BigInt).
    fn w_is_prim(&mut self, w: V) -> V {
        self.b
            .ins()
            .icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, w, L::FIRST_PRIM as i64)
    }

    /// An object word from a handle's slot index and generation (`i32`s).
    fn object_word(&mut self, index: V, generation: V) -> V {
        let i = self.b.ins().uextend(types::I64, index);
        let g = self.b.ins().uextend(types::I64, generation);
        let g = self.b.ins().ishl_imm_s(g, 32);
        let w = self.b.ins().bor(i, g);
        self.b
            .ins()
            .bor_imm_s(w, (L::TAG_OBJECT << L::TAG_SHIFT) as i64)
    }

    /// The slot index (`i32`) of the object handle at `a`.
    fn object_index(&mut self, a: V) -> V {
        self.b.ins().load(types::I32, mem(), a, L::LOW_OFFSET)
    }

    /// The generation (`i32`) of the object handle at `a`.
    fn object_generation(&mut self, a: V) -> V {
        self.b
            .ins()
            .uload16(types::I32, mem(), a, L::GENERATION_OFFSET)
    }

    /// Continues in a new block after `cond ? then : else`.
    pub(crate) fn cold_block(&mut self) -> Block {
        let blk = self.b.create_block();
        self.b.set_cold_block(blk);
        blk
    }

    /// Stores a value's word. Values are always written whole: a narrow
    /// store followed by the 8-byte load of [`Tx::copy`] would defeat
    /// store-to-load forwarding.
    fn store_word0(&mut self, a: V, word: V) {
        self.b.ins().store(mem(), word, a, 0);
        self.note_word(a, Some(word));
    }

    /// Stores a constant word (`undefined`, `null`, the empty marker, ...)
    /// into raw storage.
    fn store_tag(&mut self, a: V, bits: u64) {
        let t = self.b.ins().iconst(types::I64, bits as i64);
        self.store_word0(a, t);
    }

    /// Stores a Number into raw storage.
    fn store_number(&mut self, a: V, f: V) {
        self.store_number_raw(a, f);
    }

    /// Stores a Number. A double is its own word: the NaNs of machine
    /// arithmetic on the VM's values have a zero payload, which is not a
    /// tagged word (see `raw_layout`); doubles from elsewhere (typed array
    /// loads) go through [`Tx::canonical_nan`] first.
    fn store_number_raw(&mut self, a: V, f: V) {
        self.b.ins().store(mem(), f, a, 0);
        self.note_word(a, None);
    }

    /// `f`, or the canonical NaN if `f` is a NaN (whose payload could look
    /// like a tagged word).
    pub(crate) fn canonical_nan(&mut self, f: V) -> V {
        let nan = self.b.ins().fcmp(FloatCC::Unordered, f, f);
        let c = self.b.ins().f64const(f64::NAN);
        self.b.ins().select(nan, c, f)
    }

    /// Stores a Boolean (`b`: an `i8` 0 / 1) into raw storage.
    fn store_bool(&mut self, a: V, b: V, _known_plain: bool) {
        let w = self.b.ins().uextend(types::I64, b);
        let w = self.b.ins().bor_imm_s(w, L::FALSE as i64);
        self.store_word0(a, w);
    }

    /// Copies the raw value at `src` to the raw storage at `dst` (one
    /// word: raw values own nothing).
    fn copy(&mut self, dst: V, src: V) {
        let w = self.word(src);
        self.store_word0(dst, w);
    }

    /// Copies the raw value at `src` into raw heap storage at `dst` (an
    /// environment slot) whose cell passed the write barrier for it (see
    /// [`Tx::prim_barrier`]): strings, symbols and BigInts are marked
    /// escaped in the primitive table by a helper.
    pub(crate) fn copy_raw_out(&mut self, dst: V, src: V) {
        let w = self.word(src);
        let rc = self.w_is_prim(w);
        let slow = self.cold_block();
        let fast = self.b.create_block();
        let cont = self.b.create_block();
        if let Some(o) = self.obj {
            // An entry already marked escaped needs no helper.
            let check = self.b.create_block();
            self.b.ins().brif(rc, check, &[], fast, &[]);
            self.b.switch_to_block(check);
            let idx = self.b.ins().band_imm_s(w, 0xFFFF_FFFF);
            let w = self.b.ins().ushr_imm_s(idx, 6);
            let vm = self.vm_addr();
            let off = i32::try_from(o.l.escaped).expect("small offset");
            let len = self.b.ins().load(types::I64, mem(), vm, off + o.vec_len);
            let inb = self.b.ins().icmp(IntCC::UnsignedLessThan, w, len);
            let word_blk = self.b.create_block();
            self.b.ins().brif(inb, word_blk, &[], slow, &[]);
            self.b.switch_to_block(word_blk);
            let ptr = self.b.ins().load(PTR, mem(), vm, off + o.vec_ptr);
            let wo = self.b.ins().ishl_imm_s(w, 3);
            let wa = self.b.ins().iadd(ptr, wo);
            let word = self.b.ins().load(types::I64, mem(), wa, 0);
            let bit = self.b.ins().band_imm_s(idx, 63);
            let sh = self.b.ins().ushr(word, bit);
            let set = self.b.ins().band_imm_s(sh, 1);
            self.b.ins().brif(set, fast, &[], slow, &[]);
        } else {
            self.b.ins().brif(rc, slow, &[], fast, &[]);
        }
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

    /// Continues with instruction `pc + 1`: a jump to its block, or, after
    /// a [`simple`] instruction of the baseline translation when `pc + 1`
    /// is not a leader (so this is its only predecessor), in the current
    /// block (fewer blocks and jumps, and the register file's address and
    /// the accumulator's word stay known).
    fn next(&mut self, pc: usize) {
        if let Driver::Ext(Cont { next, .. }) | Driver::Stub(StubCont { next, .. }) = &self.drv {
            let blk = *next;
            self.b.ins().jump(blk, &[]);
            return;
        }
        if self.acc_track && pc + 1 < self.code.insns.len() && self.runs[pc + 1] == 0 {
            self.merged = true;
            return;
        }
        let blk = self.blocks[pc + 1];
        self.b.ins().jump(blk, &[]);
    }

    /// The block that continues with the instruction after `pc` (for a
    /// branch to it; [`Tx::next`] jumps there).
    pub(crate) fn next_block(&self, pc: usize) -> Block {
        match &self.drv {
            Driver::Pc => self.blocks[pc + 1],
            Driver::Ext(c) => c.next,
            Driver::Stub(c) => c.next,
        }
    }

    /// Whether a comparison at `pc` may lower the conditional jump at
    /// `pc + 1` with it (only [`translate`]'s driver: the jump is then
    /// not emitted on its own).
    fn fuse_jump(&self) -> bool {
        matches!(self.drv, Driver::Pc)
    }

    pub(crate) fn exit_at(&mut self, pc: usize) {
        let v = self.b.ins().iconst(types::I64, pc as i64);
        self.ret(v);
    }

    /// Returns exit code `r` from compiled code (after an external driver's
    /// write-back, [`Cont::exit_stores`]).
    fn ret(&mut self, r: V) {
        self.before_exit();
        self.b.ins().return_(&[r]);
    }

    /// What runs before compiled code is left (see [`Tx::ret`]).
    fn before_exit(&mut self) {
        let Driver::Ext(c) = &self.drv else {
            return;
        };
        if c.exit_stores.is_empty() {
            return;
        }
        let stores = c.exit_stores.clone();
        let depth = c.depth.expect("exit stores need the entry frame depth");
        // A helper may have pushed frames: find this frame's registers.
        let ctx = self.ctx();
        let base = self
            .call(self.sig_frame_regs, self.helpers.frame_regs, &[ctx, depth])
            .expect("frame_regs returns a value");
        for s in stores {
            let a = self
                .b
                .ins()
                .iadd_imm_s(base, i64::from(s.reg) * L::SIZE as i64);
            self.store_boxed(a, s.value, s.boxing);
        }
    }

    /// Stores `v`, held as `boxing` says, as a raw value at `a`.
    pub(crate) fn store_boxed(&mut self, a: V, v: V, boxing: Boxing) {
        match boxing {
            Boxing::Int32 => self.store_int(a, v),
            Boxing::Float64 => self.store_number(a, v),
            Boxing::Bool => self.store_bool(a, v, false),
        }
    }

    /// The number of frames now (at the entry: of the frames below and
    /// including this one), for finding this frame's registers after
    /// helpers pushed frames (see `rt::h_frame_regs`).
    pub(crate) fn frame_depth(&mut self) -> V {
        match self.obj {
            Some(o) => {
                let vm = self.vm_addr();
                self.b.ins().load(
                    types::I64,
                    mem(),
                    vm,
                    (o.f.frames + o.vec_len as usize) as i32,
                )
            }
            None => {
                let ctx = self.ctx();
                self.call(self.sig_depth, self.helpers.depth, &[ctx])
                    .expect("depth returns a value")
            }
        }
    }

    /// Fills the exits an external driver's instruction made to jump
    /// targets it has no block for (see [`Cont::pending_exits`]): the
    /// write-back, then the target pc for the interpreter.
    pub(crate) fn fill_cont_exits(&mut self) {
        let pending = match &mut self.drv {
            Driver::Ext(c) => std::mem::take(&mut c.pending_exits),
            Driver::Pc | Driver::Stub(_) => return,
        };
        for (blk, pc) in pending {
            self.b.switch_to_block(blk);
            self.exit_at(pc);
        }
    }

    /// Returns from the frame (the result is in the accumulator): the
    /// caller pops it (see `oxide_js_vm::jit::RETURN_BIT`).
    pub(crate) fn exit_return(&mut self, pc: usize) {
        let v = self
            .b
            .ins()
            .iconst(types::I64, oxide_js_vm::jit::RETURN_BIT | pc as i64);
        self.b.ins().return_(&[v]);
    }

    /// The block a branch from instruction `from` to `target` goes to: the
    /// target itself, or for a back-edge a block that first charges the
    /// safepoint budget.
    /// For an external driver: the block of the instruction's jump target
    /// if the driver gave one, else an exit to the interpreter at `target`.
    fn edge(&mut self, from: usize, target: usize) -> Block {
        if let Driver::Ext(c) = &mut self.drv {
            if let Some(t) = c.target {
                return t;
            }
            let blk = self.b.create_block();
            self.b.set_cold_block(blk);
            if let Driver::Ext(c) = &mut self.drv {
                c.pending_exits.push((blk, target));
            }
            return blk;
        }
        if target > from {
            return self.blocks[target];
        }
        let blk = self.b.create_block();
        self.pending_edges.push((blk, from, target));
        blk
    }

    /// Charges a run of `n` instructions against the step budget (see
    /// [`run_lengths`]).
    pub(crate) fn charge(&mut self, n: u32) {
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
        // Allocations and frame reads: their own helper, which needs no
        // decoding (a stub's instruction is not known here).
        if !matches!(self.drv, Driver::Stub(_))
            && let Some((op, x, y)) = oxide_js_vm::jit::light_op::of(&self.code.insns[pc])
        {
            let addr = self.helpers.light;
            self.operand_call(pc, addr, op, x, y as i64);
            return;
        }
        let addr = if light(&self.code.insns[pc]) {
            self.helpers.exec_light
        } else {
            self.helpers.exec
        };
        self.exec_via(pc, addr);
    }

    /// Instruction `pc`'s number as a pointer-sized word (a shared stub's
    /// pc parameter under [`Driver::Stub`]).
    fn pc_word(&mut self, pc: usize) -> V {
        match &self.drv {
            Driver::Stub(c) => {
                let p = c.pc;
                self.b.ins().uextend(PTR, p)
            }
            _ => self.b.ins().iconst(PTR, pc as i64),
        }
    }

    /// Instruction `pc` through helper `addr`, of [`Tx::exec`]'s signature.
    fn exec_via(&mut self, pc: usize, addr: i64) {
        let p = match &self.drv {
            Driver::Stub(c) => c.pc,
            _ => self.iconst32(pc as i64),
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
        self.operand_call_sig(self.sig_prop, pc, addr, a, name, site);
    }

    /// A stub of the property helpers' signature (T1 with stubs).
    fn stub_operand_call(&mut self, pc: usize, addr: i64, a: u32, name: u32, site: i64) {
        self.operand_call_sig(self.sig_stub_prop, pc, addr, a, name, site);
    }

    fn operand_call_sig(
        &mut self,
        sig: SigRef,
        pc: usize,
        addr: i64,
        a: u32,
        name: u32,
        site: i64,
    ) {
        let (a, name, site, p) = match &self.drv {
            // A stub passes its own parameters on.
            Driver::Stub(c) => (c.a, c.b, c.site, c.pc),
            _ => {
                let site = self.b.ins().iconst(PTR, site);
                let a = self.iconst32(i64::from(a));
                let name = self.iconst32(i64::from(name));
                let p = self.iconst32(pc as i64);
                (a, name, site, p)
            }
        };
        let ctx = self.ctx();
        let r = self
            .call(sig, addr, &[ctx, a, name, site, p])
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
        if matches!(self.drv, Driver::Stub(_)) {
            // The stub's caller resumes.
            self.ret(r);
            return;
        }
        let is_next = self.b.ins().icmp_imm_s(IntCC::Equal, r, (pc + 1) as i64);
        let other = self.cold_block();
        let next = self.next_block(pc);
        self.b.ins().brif(is_next, next, &[], other, &[]);
        self.b.switch_to_block(other);
        match target(&self.code.insns[pc]) {
            Some(t) if (t as usize) <= self.code.insns.len() => {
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
        let f = self.next_block(pc);
        self.b.ins().brif(cond, t, &[], f, &[]);
    }

    /// The VM's "an `[[IsHTMLDDA]]` object exists" flag as an `i32`.
    fn html_dda_used(&mut self) -> V {
        let vm = self.vm_addr();
        let off = oxide_js_vm::Vm::jit_html_dda_offset() as i32;
        self.b.ins().uload8(types::I32, mem(), vm, off)
    }

    /// ToBoolean of the accumulator as an `i32` 0 / 1.
    pub(crate) fn truthy_acc(&mut self) -> V {
        let a = self.acc_addr();
        let w = self.word(a);
        let done = self.b.create_block();
        let res = self.b.append_block_param(done, types::I32);
        let is_num = self.b.create_block();
        let not_num = self.b.create_block();
        let is_special = self.b.create_block();
        let not_special = self.b.create_block();
        let is_obj = self.b.create_block();
        let slow = self.cold_block();
        let c = self.w_is_double(w);
        self.b.ins().brif(c, is_num, &[], not_num, &[]);
        self.b.switch_to_block(is_num);
        let f = self.b.ins().bitcast(types::F64, MemFlagsData::new(), w);
        let zero = self.b.ins().f64const(0.0);
        let nz = self.b.ins().fcmp(FloatCC::OrderedNotEqual, f, zero);
        let v = self.b.ins().uextend(types::I32, nz);
        self.b.ins().jump(done, &[BlockArg::Value(v)]);
        self.b.switch_to_block(not_num);
        let t = self.tag_of(w);
        let c = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, t, L::TAG_SPECIAL as i64);
        self.b.ins().brif(c, is_special, &[], not_special, &[]);
        // undefined, null, false, true, empty: only `true` is truthy.
        self.b.switch_to_block(is_special);
        let c = self.w_is(w, L::TRUE);
        let v = self.b.ins().uextend(types::I32, c);
        self.b.ins().jump(done, &[BlockArg::Value(v)]);
        self.b.switch_to_block(not_special);
        let c = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, t, L::TAG_OBJECT as i64);
        let not_obj = self.b.create_block();
        self.b.ins().brif(c, is_obj, &[], not_obj, &[]);
        // A string: truthy unless it is the empty string's entry; an int32
        // word: unless it is 0.
        self.b.switch_to_block(not_obj);
        let s = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, t, L::TAG_STRING as i64);
        let is_str = self.b.create_block();
        let not_str = self.b.create_block();
        self.b.ins().brif(s, is_str, &[], not_str, &[]);
        self.b.switch_to_block(not_str);
        let int = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, t, L::TAG_INT32 as i64);
        let is_int = self.b.create_block();
        self.b.ins().brif(int, is_int, &[], slow, &[]);
        self.b.switch_to_block(is_int);
        let low = self.b.ins().ireduce(types::I32, w);
        let c = self.b.ins().icmp_imm_s(IntCC::NotEqual, low, 0);
        let v = self.b.ins().uextend(types::I32, c);
        self.b.ins().jump(done, &[BlockArg::Value(v)]);
        self.b.switch_to_block(is_str);
        let c = self
            .b
            .ins()
            .icmp_imm_s(IntCC::NotEqual, w, L::EMPTY_STRING as i64);
        let v = self.b.ins().uextend(types::I32, c);
        self.b.ins().jump(done, &[BlockArg::Value(v)]);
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
    pub(crate) fn eq_generic(&mut self, op: BinOp, la: V, ra: V, done: Block, slow: Block) {
        let neg = matches!(op, BinOp::NotEq | BinOp::StrictNotEq);
        let strict = matches!(op, BinOp::StrictEq | BinOp::StrictNotEq);
        let yes = self.b.ins().iconst(types::I8, i64::from(!neg));
        let no = self.b.ins().iconst(types::I8, i64::from(neg));
        let wl = self.word(la);
        let wr = self.word(ra);
        let nl = self.w_is_nullish(wl);
        let nr = self.w_is_nullish(wr);
        // A Number against anything else (not both are Numbers here: an
        // int32 word and a double never get here, so differing words of
        // Numbers are never taken as unequal): unequal to `undefined` /
        // `null` and for `===`, else converted by the VM.
        let dl = self.w_is_num(wl);
        let dr = self.w_is_num(wr);
        let any_d = self.b.ins().bor(dl, dr);
        let one_double = self.b.create_block();
        let no_double = self.b.create_block();
        self.b.ins().brif(any_d, one_double, &[], no_double, &[]);
        self.b.switch_to_block(one_double);
        if strict {
            self.b.ins().jump(done, &[BlockArg::Value(no)]);
        } else {
            let either = self.b.ins().bor(nl, nr);
            self.b
                .ins()
                .brif(either, done, &[BlockArg::Value(no)], slow, &[]);
        }

        // The same word: the same value (`undefined`, `null`, a Boolean,
        // the same object, the same primitive table entry).
        self.b.switch_to_block(no_double);
        let same_w = self.b.ins().icmp(IntCC::Equal, wl, wr);
        let not_same = self.b.create_block();
        self.b
            .ins()
            .brif(same_w, done, &[BlockArg::Value(yes)], not_same, &[]);
        self.b.switch_to_block(not_same);
        let either = self.b.ins().bor(nl, nr);
        let nullish_b = self.b.create_block();
        let other_b = self.b.create_block();
        self.b.ins().brif(either, nullish_b, &[], other_b, &[]);

        // `undefined` / `null` against a different word.
        self.b.switch_to_block(nullish_b);
        if strict {
            self.b.ins().jump(done, &[BlockArg::Value(no)]);
        } else {
            // `undefined == null`; against anything else unequal, except
            // for an `[[IsHTMLDDA]]` object (and the empty marker, which
            // the VM sees).
            let both = self.b.ins().band(nl, nr);
            let d1 = self.b.create_block();
            self.b
                .ins()
                .brif(both, done, &[BlockArg::Value(yes)], d1, &[]);
            self.b.switch_to_block(d1);
            let other = self.b.ins().select(nl, wr, wl);
            let obj = self.w_has_tag(other, L::TAG_OBJECT);
            let obj_b = self.b.create_block();
            let d2 = self.b.create_block();
            self.b.ins().brif(obj, obj_b, &[], d2, &[]);
            self.b.switch_to_block(d2);
            let e = self.w_is(other, L::EMPTY);
            self.b
                .ins()
                .brif(e, slow, &[], done, &[BlockArg::Value(no)]);
            self.b.switch_to_block(obj_b);
            let dda = self.html_dda_used();
            self.b
                .ins()
                .brif(dda, slow, &[], done, &[BlockArg::Value(no)]);
        }

        // Neither is `undefined` / `null` / a double, and the words differ.
        self.b.switch_to_block(other_b);
        let tl = self.tag_of(wl);
        let tr = self.tag_of(wr);
        let same_t = self.b.ins().icmp(IntCC::Equal, tl, tr);
        let same_b = self.b.create_block();
        if strict {
            self.b
                .ins()
                .brif(same_t, same_b, &[], done, &[BlockArg::Value(no)]);
        } else {
            self.b.ins().brif(same_t, same_b, &[], slow, &[]);
        }
        self.b.switch_to_block(same_b);
        // Strings and BigInts in different table entries may be equal.
        let s = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, tl, L::TAG_STRING as i64);
        let big = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, tl, L::TAG_BIGINT as i64);
        let rc = self.b.ins().bor(s, big);
        let cmp_b = self.b.create_block();
        let rest_b = self.b.create_block();
        self.b.ins().brif(rc, cmp_b, &[], rest_b, &[]);
        // Two different objects, symbols or Booleans are unequal; the empty
        // marker goes to the VM.
        self.b.switch_to_block(rest_b);
        let el = self.w_is(wl, L::EMPTY);
        let er = self.w_is(wr, L::EMPTY);
        let e = self.b.ins().bor(el, er);
        self.b
            .ins()
            .brif(e, slow, &[], done, &[BlockArg::Value(no)]);
        self.b.switch_to_block(cmp_b);
        if let Some(sl) = self.obj.and_then(|o| o.strs.map(|sl| (sl, o.vec_ptr))) {
            // Two strings of different lengths are unequal (most string
            // comparisons): the lengths are read in place, a lazy string's
            // is not known.
            let (sl, vec_ptr) = sl;
            let call_b = self.b.create_block();
            let str_b = self.b.create_block();
            self.b.ins().brif(s, str_b, &[], call_b, &[]);
            self.b.switch_to_block(str_b);
            let vm = self.vm_addr();
            let buf = self.b.ins().load(PTR, mem(), vm, sl.entries + vec_ptr);
            let len_of = |tx: &mut Self, w: V| {
                let i = tx.b.ins().band_imm_s(w, 0xFFFF_FFFF);
                let off = tx.b.ins().imul_imm_s(i, sl.entry_size);
                let e = tx.b.ins().iadd(buf, off);
                let p = tx.b.ins().load(PTR, mem(), e, sl.entry_str);
                tx.b.ins().load(types::I32, mem(), p, sl.len)
            };
            let nl_ = len_of(self, wl);
            let nr_ = len_of(self, wr);
            let differ = self.b.ins().icmp(IntCC::NotEqual, nl_, nr_);
            let lz = i64::from(sl.lazy as i32);
            let ll = self.b.ins().icmp_imm_s(IntCC::Equal, nl_, lz);
            let lr = self.b.ins().icmp_imm_s(IntCC::Equal, nr_, lz);
            let lazy = self.b.ins().bor(ll, lr);
            let known = self.b.ins().bxor_imm_s(lazy, 1);
            let unequal = self.b.ins().band(differ, known);
            self.b
                .ins()
                .brif(unequal, done, &[BlockArg::Value(no)], call_b, &[]);
            self.b.switch_to_block(call_b);
        }
        let (sig, addr) = (self.sig_strict_eq, self.helpers.strict_eq);
        let ctx = self.ctx();
        let r = self
            .call(sig, addr, &[ctx, la, ra])
            .expect("strict_eq returns a value");
        let c = self.b.ins().icmp_imm_s(IntCC::NotEqual, r, 0);
        self.eq_result(c, neg, done);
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

    /// With the shared stubs (`OXJS_JIT_STUBS=1`, [`stubs`]): instruction
    /// `pc` as a call of its stub, if it has one. Only in the baseline's
    /// own translation (JSIR's bridges keep the inline paths).
    fn emit_stub_call(&mut self, pc: usize, insn: Insn) -> bool {
        if !matches!(self.drv, Driver::Pc) {
            return false;
        }
        let t = self.helpers.stubs;
        match insn {
            Insn::GetNamed { obj, name, ic } | Insn::SetNamed { obj, name, ic } => {
                let addr = if matches!(insn, Insn::GetNamed { .. }) {
                    t.get_named
                } else {
                    t.set_named
                };
                let Some(site) = self.code.ic_addr(ic).filter(|_| addr != 0) else {
                    return false;
                };
                self.stub_operand_call(pc, addr, obj, name, site);
            }
            Insn::GetKeyed { obj, ic } => {
                let Some(site) = self.code.keyed_addr(ic).filter(|_| t.get_keyed != 0) else {
                    return false;
                };
                self.stub_operand_call(pc, t.get_keyed, obj, ic, site);
            }
            Insn::SetKeyed { obj, key } if t.set_keyed != 0 => {
                self.stub_operand_call(pc, t.set_keyed, obj, key, 0);
            }
            Insn::LdaEnv { depth, slot } | Insn::StaEnv { depth, slot } => {
                let table = if matches!(insn, Insn::LdaEnv { .. }) {
                    &t.lda_env
                } else {
                    &t.sta_env
                };
                let addr = table.get(depth as usize).copied().unwrap_or(0);
                if addr == 0 {
                    return false;
                }
                self.stub_operand_call(pc, addr, depth, slot, 0);
            }
            Insn::Call { .. } if t.call != 0 => {
                let site = self.calls
                    + i64::from(self.call_index[pc]) * std::mem::size_of::<rt::CallSite>() as i64;
                let site = self.b.ins().iconst(PTR, site);
                let ctx = self.ctx();
                let r = self
                    .call(self.sig_stub_call, t.call, &[ctx, site])
                    .expect("the call stub returns a value");
                self.resume(pc, r);
            }
            _ => return false,
        }
        true
    }

    pub(crate) fn emit(&mut self, pc: usize) {
        let insn = self.code.insns[pc];
        if self.emit_stub_call(pc, insn) {
            return;
        }
        match insn {
            Insn::LdaUndefined => self.load_tag(pc, L::UNDEFINED),
            Insn::LdaNull => self.load_tag(pc, L::NULL),
            Insn::LdaHole => self.load_tag(pc, L::EMPTY),
            Insn::LdaTrue | Insn::LdaFalse => {
                let a = self.acc_addr();
                let v = self
                    .b
                    .ins()
                    .iconst(types::I8, i64::from(insn == Insn::LdaTrue));
                self.store_bool(a, v, false);
                self.next(pc);
            }
            Insn::LdaInt(i) if oxide_js_vm::value::int32_words() => {
                self.load_tag(pc, RawValue::Int32(i).bits());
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
                let hole = self.is_bits(a, L::EMPTY);
                let slow = self.cold_block();
                let next = self.next_block(pc);
                self.b.ins().brif(hole, slow, &[], next, &[]);
                self.b.switch_to_block(slow);
                self.exec(pc);
            }
            Insn::RequireObjectCoercible => {
                // The VM throws the TypeError.
                let a = self.acc_addr();
                let w = self.word(a);
                let bad = self.w_is_nullish(w);
                let slow = self.cold_block();
                let next = self.next_block(pc);
                self.b.ins().brif(bad, slow, &[], next, &[]);
                self.b.switch_to_block(slow);
                self.exec(pc);
            }
            Insn::Ldar(r) => {
                let w = self.reg_word(r);
                let dst = self.acc_addr();
                self.store_word0(dst, w);
                self.next(pc);
            }
            Insn::Star(r) => {
                let a = self.acc_addr();
                let w = self.word(a);
                self.store_reg_word(r, w);
                self.next(pc);
            }
            Insn::Mov { src, dst } => {
                let w = self.reg_word(src);
                self.store_reg_word(dst, w);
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
                self.store_tag(dst, L::UNDEFINED);
                self.next(pc);
            }
            Insn::Jump(t) => {
                let t = t as usize;
                if !matches!(self.drv, Driver::Pc) {
                    let blk = self.edge(pc, t);
                    self.b.ins().jump(blk, &[]);
                } else if t <= pc {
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
                let w = self.word(a);
                let mut c = self.w_is_nullish(w);
                if matches!(insn, Insn::JumpIfNotNullish(_)) {
                    c = self.b.ins().bxor_imm_s(c, 1);
                }
                self.branch(pc, c, t as usize);
            }
            Insn::JumpIfUndefined(t)
            | Insn::JumpIfNotUndefined(t)
            | Insn::JumpIfObject(t)
            | Insn::JumpIfNotHole(t) => {
                let a = self.acc_addr();
                let w = self.word(a);
                let c = match insn {
                    Insn::JumpIfUndefined(_) => self.w_is(w, L::UNDEFINED),
                    Insn::JumpIfNotUndefined(_) => {
                        let c = self.w_is(w, L::UNDEFINED);
                        self.b.ins().bxor_imm_s(c, 1)
                    }
                    Insn::JumpIfObject(_) => self.w_has_tag(w, L::TAG_OBJECT),
                    _ => {
                        let c = self.w_is(w, L::EMPTY);
                        self.b.ins().bxor_imm_s(c, 1)
                    }
                };
                self.branch(pc, c, t as usize);
            }
            Insn::JumpIfIntEq { reg, value, target } => {
                let a = self.reg_addr(reg);
                let next = self.next_block(pc);
                let f = self.checked_number(a, next);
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
            Insn::DefineNamed { obj, ic, .. } => {
                self.define_named_fast(pc, obj, ic);
                self.exec(pc);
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
            Insn::GetKeyed { obj, ic } => {
                // A miss of the inline paths (dense elements, typed
                // arrays) goes to the VM, with the keyed site.
                self.get_keyed_paths(pc, obj);
                match self.code.keyed_addr(ic) {
                    Some(site) => {
                        if self.obj.is_some() && keyed_fast() {
                            // String keys through the site and the keyed
                            // megamorphic cache before the VM (V2).
                            let vm_path = self.cold_block();
                            let ra = self.reg_addr(obj);
                            let s = self.b.ins().iconst(PTR, site);
                            let ka = self.acc_addr();
                            self.fast_helper_with(
                                pc,
                                self.helpers.get_keyed_str,
                                [ra, s, ka],
                                vm_path,
                            );
                            self.b.switch_to_block(vm_path);
                        }
                        self.operand_call(pc, self.helpers.get_keyed, obj, ic, site)
                    }
                    None => self.exec(pc),
                }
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
            Insn::ForInNext { .. } => self.exec_via(pc, self.helpers.for_in_next),
            Insn::GetIterator { .. }
            | Insn::IterStep { .. }
            | Insn::IterClose { .. }
            | Insn::IterCloseQuiet { .. }
                if !matches!(self.drv, Driver::Stub(_)) =>
            {
                self.exec_via(pc, self.helpers.iter);
            }
            // `arguments.length` and `arguments[i]` of a function whose
            // arguments object is not made: read from the frame (an index
            // that is not one of a passed argument: the VM).
            Insn::LdaArgc if !matches!(self.drv, Driver::Stub(_)) => {
                let argc = self.ctx_load(types::I64, rt::OFF_ARGC);
                let n = self.b.ins().ireduce(types::I32, argc);
                let dst = self.acc_addr();
                self.store_int(dst, n);
                self.next(pc);
            }
            Insn::GetArgKeyed { .. } if !matches!(self.drv, Driver::Stub(_)) => {
                let miss = self.cold_block();
                let acc = self.acc_addr();
                let i = self.index_at(acc, miss);
                let argc = self.ctx_load(types::I64, rt::OFF_ARGC);
                let c = self.b.ins().icmp(IntCC::UnsignedLessThan, i, argc);
                self.guard(c, miss);
                let args = self.ctx_load(PTR, rt::OFF_ARGS);
                let off = self.b.ins().imul_imm_s(i, L::SIZE as i64);
                let src = self.b.ins().iadd(args, off);
                self.copy(acc, src);
                self.next(pc);
                self.b.switch_to_block(miss);
                self.exec_via(pc, self.helpers.get_arg_keyed);
            }
            _ => self.exec(pc),
        }
    }

    /// The index into [`TYPEOF_NAMES`] (an `i64`) of the `typeof` of word
    /// `w`, or a larger number for objects and the empty marker.
    fn typeof_index(&mut self, w: V) -> V {
        // Numbers: "number" (3). Specials: undefined 0, null 1, Booleans 2,
        // the empty marker 4 -> out of range. Strings, symbols, BigInts:
        // 4, 5, 6; objects: out of range.
        let d = self.w_is_num(w);
        let t = self.tag_of(w);
        let special = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, t, L::TAG_SPECIAL as i64);
        let low = self.b.ins().band_imm_s(w, 7);
        // undefined 0 -> 0, null 1 -> 1, false 2 -> 2, true 3 -> 2,
        // empty 4 -> 100.
        let is_true = self.b.ins().icmp_imm_s(IntCC::Equal, low, 3);
        let two = self.b.ins().iconst(types::I64, 2);
        let s1 = self.b.ins().select(is_true, two, low);
        let is_empty = self.b.ins().icmp_imm_s(IntCC::UnsignedGreaterThan, low, 3);
        let big = self.b.ins().iconst(types::I64, 100);
        let s_idx = self.b.ins().select(is_empty, big, s1);
        // Strings 0xFFFC -> 4 ... BigInts 0xFFFE -> 6; objects 0xFFFB -> 3
        // must not pass: map them out of range.
        let p = self.b.ins().iadd_imm_s(t, 4 - L::TAG_STRING as i64);
        let is_prim = self.w_is_prim(w);
        let p_idx = self.b.ins().select(is_prim, p, big);
        let tagged = self.b.ins().select(special, s_idx, p_idx);
        let three = self.b.ins().iconst(types::I64, 3);
        self.b.ins().select(d, three, tagged)
    }

    /// `typeof` of the object word `w` (the accumulator, at `a`) when it
    /// needs no VM: "function" for bytecode functions, built-ins and bound
    /// functions, "object" for other objects except proxies, while no
    /// `[[IsHTMLDDA]]` object exists; then continues after `pc`. Anything
    /// else (not an object, a proxy, a forwarded or stale cell) falls
    /// through for the VM, in the block current on return.
    fn typeof_object(&mut self, pc: usize, a: V, w: V) {
        let Some(o) = self.obj else {
            return;
        };
        let vm_path = self.b.create_block();
        let dda = self.html_dda_used();
        let none = self.b.ins().icmp_imm_s(IntCC::Equal, dda, 0);
        self.guard(none, vm_path);
        let r = self.word_oref(&o, w, vm_path, None, None);
        // The kind tag (a compact object is ordinary; one forwarded to a
        // cell goes to the VM).
        let ob = r.addr;
        let kind = self.split_repr(
            r.repr,
            types::I32,
            |t| t.b.ins().uload8(types::I32, mem(), ob, o.l.kind as i32),
            |t| {
                let shape = t.b.ins().load(types::I32, mem(), ob, 0);
                let real = t.b.ins().icmp_imm_s(
                    IntCC::UnsignedLessThan,
                    shape,
                    i64::from(oxide_js_vm::COMPACT_FORWARDED as i32),
                );
                let ordinary = t.b.ins().iconst(types::I32, i64::from(kind_tags::ORDINARY));
                let proxy = t.b.ins().iconst(types::I32, i64::from(kind_tags::PROXY));
                t.b.ins().select(real, ordinary, proxy)
            },
        );
        let proxy = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, kind, i64::from(kind_tags::PROXY));
        let not_proxy = self.b.ins().icmp_imm_s(IntCC::Equal, proxy, 0);
        self.guard(not_proxy, vm_path);
        let callable =
            (1 << kind_tags::FUNCTION) | (1 << kind_tags::NATIVE) | (1 << kind_tags::BOUND);
        let m = self.b.ins().iconst(types::I32, i64::from(callable));
        let small = self.b.ins().icmp_imm_s(IntCC::UnsignedLessThan, kind, 32);
        let k = self.b.ins().band_imm_s(kind, 31);
        let bit = self.b.ins().ushr(m, k);
        let bit = self.b.ins().band_imm_s(bit, 1);
        let set = self.b.ins().icmp_imm_s(IntCC::NotEqual, bit, 0);
        let is_fn = self.b.ins().band(set, small);
        // `TYPEOF_NAMES` order: "object" 1, "function" 7.
        let base = self.typeof_base();
        let f_at = self.b.ins().iadd_imm_s(base, (7 * L::SIZE) as i64);
        let o_at = self.b.ins().iadd_imm_s(base, L::SIZE as i64);
        let src = self.b.ins().select(is_fn, f_at, o_at);
        self.copy(a, src);
        self.next(pc);
        self.b.switch_to_block(vm_path);
    }

    /// The address of the `typeof` names after the constant pool (a
    /// stub's site parameter under [`Driver::Stub`]).
    fn typeof_base(&mut self) -> V {
        match &self.drv {
            Driver::Stub(c) => c.site,
            _ => self.pool_addr(self.code.consts.len()),
        }
    }

    /// Address of entry `i` of the constant pool.
    fn pool_addr(&mut self, i: usize) -> V {
        self.b.ins().iconst(PTR, self.pool + (i * L::SIZE) as i64)
    }

    fn load_tag(&mut self, pc: usize, tag: u64) {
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

    pub(crate) fn binary(&mut self, pc: usize, op: BinOp, lhs: u32, rhs: Rhs) {
        if matches!(op, BinOp::InstanceOf | BinOp::In) && !matches!(rhs, Rhs::Imm(_) | Rhs::ImmV(_))
        {
            // A plain function's default `@@hasInstance`, or a key in an
            // ordinary object, without the VM round trip
            // (`Vm::jit_binary_prim`), else the VM.
            let vm_path = self.cold_block();
            let p = self.pc_word(pc);
            let none = self.b.ins().iconst(PTR, 0);
            self.fast_helper(pc, self.helpers.binary_fast, p, none, vm_path);
            self.b.switch_to_block(vm_path);
            self.exec(pc);
            return;
        }
        if matches!(op, BinOp::Exp | BinOp::InstanceOf | BinOp::In) {
            self.exec(pc);
            return;
        }
        let slow = self.cold_block();
        // Operands: both must be Numbers.
        let la = self.reg_addr(lhs);
        let ra = match rhs {
            Rhs::Acc => Some(self.acc_addr()),
            Rhs::Reg(r) => Some(self.reg_addr(r)),
            Rhs::Imm(_) | Rhs::ImmV(_) => None,
        };
        let fast = self.b.create_block();
        let x = self.b.append_block_param(fast, types::F64);
        let y = self.b.append_block_param(fast, types::F64);
        let is_eq = matches!(
            op,
            BinOp::Eq | BinOp::NotEq | BinOp::StrictEq | BinOp::StrictNotEq
        ) && ra.is_some();
        let generic = if is_eq { self.b.create_block() } else { slow };
        // Both non-NaN doubles: one float compare (see
        // `Tx::checked_number`); otherwise the integer tests (int32 words
        // are converted there).
        let x0 = self.load_f64(la);
        let y0 = match (rhs, ra) {
            (Rhs::Imm(i), _) => self.b.ins().f64const(f64::from(i)),
            (Rhs::ImmV(v), _) => self.b.ins().fcvt_from_sint(types::F64, v),
            (_, Some(ra)) => self.load_f64(ra),
            (_, None) => unreachable!("register operand without an address"),
        };
        let ord = self.b.ins().fcmp(FloatCC::Ordered, x0, y0);
        let nan = self.cold_block();
        self.b.ins().brif(
            ord,
            fast,
            &[BlockArg::Value(x0), BlockArg::Value(y0)],
            nan,
            &[],
        );
        self.b.switch_to_block(nan);
        let int_op = matches!(
            op,
            BinOp::Add
                | BinOp::Sub
                | BinOp::Mul
                | BinOp::BitAnd
                | BinOp::BitOr
                | BinOp::BitXor
                | BinOp::Shl
                | BinOp::Shr
        );
        if int_op && oxide_js_vm::value::int32_words() {
            // Two int32 words: integer arithmetic, an int32 word result
            // unless it overflows (or is -0).
            let wl = self.word(la);
            let mut both = self.w_is_int32(wl);
            let wr = ra.map(|ra| self.word(ra));
            if let Some(wr) = wr {
                let c = self.w_is_int32(wr);
                both = self.b.ins().band(both, c);
            }
            let ib = self.cold_block();
            let conv = self.cold_block();
            self.b.ins().brif(both, ib, &[], conv, &[]);
            self.b.switch_to_block(ib);
            let a = self.b.ins().ireduce(types::I32, wl);
            let b = match (rhs, wr) {
                (Rhs::Imm(i), _) => self.iconst32(i64::from(i)),
                (Rhs::ImmV(v), _) => v,
                (_, Some(wr)) => self.b.ins().ireduce(types::I32, wr),
                (_, None) => unreachable!("register operand without a word"),
            };
            let (n, ok) = match op {
                BinOp::Add | BinOp::Sub | BinOp::Mul => self.int_arith(op, a, b),
                _ => {
                    // Cranelift masks shift amounts by the type width.
                    let n = match op {
                        BinOp::BitAnd => self.b.ins().band(a, b),
                        BinOp::BitOr => self.b.ins().bor(a, b),
                        BinOp::BitXor => self.b.ins().bxor(a, b),
                        BinOp::Shl => self.b.ins().ishl(a, b),
                        _ => self.b.ins().sshr(a, b),
                    };
                    (n, self.b.ins().iconst(types::I8, 1))
                }
            };
            let store = self.cold_block();
            self.b.ins().brif(ok, store, &[], conv, &[]);
            self.b.switch_to_block(store);
            let acc = self.acc_addr();
            self.store_int(acc, n);
            self.next(pc);
            self.b.switch_to_block(conv);
        }
        let x1 = self.checked_number(la, generic);
        let y1 = match ra {
            Some(ra) => self.checked_number(ra, generic),
            None => y0,
        };
        self.b
            .ins()
            .jump(fast, &[BlockArg::Value(x1), BlockArg::Value(y1)]);
        self.b.switch_to_block(fast);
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
            let following = if self.fuse_jump() {
                self.code.insns.get(pc + 1)
            } else {
                None
            };
            match following {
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
            let acc = self.acc_addr();
            match r {
                Some(r) if acc_plain => self.store_number_raw(acc, r),
                Some(r) => self.store_number(acc, r),
                None => {
                    // Integer results: int32 words.
                    let (i, unsigned) = match op {
                        BinOp::Rem => (self.int_rem(x, y, slow), false),
                        _ => self.int_op(op, x, y, rhs, slow),
                    };
                    let acc = self.acc_addr();
                    if unsigned {
                        self.store_uint(acc, i);
                    } else {
                        self.store_int(acc, i);
                    }
                }
            }
            self.next(pc);
        }
        self.b.switch_to_block(slow);
        if !matches!(rhs, Rhs::Imm(_) | Rhs::ImmV(_)) {
            // Primitive operands (string concatenation, say) without the
            // full VM round trip.
            let vm_path = self.cold_block();
            let p = self.pc_word(pc);
            let none = self.b.ins().iconst(PTR, 0);
            self.fast_helper(pc, self.helpers.binary_fast, p, none, vm_path);
            self.b.switch_to_block(vm_path);
        }
        self.exec(pc);
    }

    /// `x % y` (an `i32`) for a non-negative int32 `x` (not -0) and a
    /// positive int32 `y`; other operands go to `slow`.
    fn int_rem(&mut self, x: V, y: V, slow: Block) -> V {
        let xi = self.b.ins().fcvt_to_sint_sat(types::I32, x);
        let xb = self.b.ins().fcvt_from_sint(types::F64, xi);
        let x_int = self.b.ins().fcmp(FloatCC::Equal, xb, x);
        // The sign bit of the double (not of the operand's word, which may
        // be an int32 word).
        let x_bits = self.b.ins().bitcast(types::I64, MemFlagsData::new(), x);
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
        // Non-negative: an int32.
        self.b.ins().urem(xi, yi)
    }

    /// Bitwise operators and shifts on operands of magnitude < 2^63 (whose
    /// ToInt32 is a truncating conversion); others go to `slow`. The result
    /// is an `i32` and whether to read it as unsigned (`>>>`).
    fn int_op(&mut self, op: BinOp, x: V, y: V, rhs: Rhs, slow: Block) -> (V, bool) {
        let mut ok = self.int_convertible(x);
        if !matches!(rhs, Rhs::Imm(_) | Rhs::ImmV(_)) {
            let c = self.int_convertible(y);
            ok = self.b.ins().band(ok, c);
        }
        let go = self.b.create_block();
        self.b.ins().brif(ok, go, &[], slow, &[]);
        self.b.switch_to_block(go);
        let xi = self.emit_to_int32(x);
        let yi = match rhs {
            Rhs::Imm(i) => self.iconst32(i64::from(i)),
            Rhs::ImmV(v) => v,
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
        (r, unsigned)
    }

    /// `++` / `--` of an int32 word in the accumulator at `a`: the int32
    /// word result (to the next instruction) unless it overflows; other
    /// values continue in a new block.
    fn int_inc_dec(&mut self, pc: usize, op: UnOp, a: V) {
        let w = self.word(a);
        let int = self.w_is_int32(w);
        let ib = self.b.create_block();
        let other = self.b.create_block();
        self.b.ins().brif(int, ib, &[], other, &[]);
        self.b.switch_to_block(ib);
        let i = self.b.ins().ireduce(types::I32, w);
        let lim = if op == UnOp::Inc { i32::MAX } else { i32::MIN };
        let ok = self.b.ins().icmp_imm_s(IntCC::NotEqual, i, i64::from(lim));
        let store = self.b.create_block();
        self.b.ins().brif(ok, store, &[], other, &[]);
        self.b.switch_to_block(store);
        let n = self
            .b
            .ins()
            .iadd_imm_s(i, if op == UnOp::Inc { 1 } else { -1 });
        let w = self.int32_word(n);
        self.store_word0(a, w);
        self.next(pc);
        self.b.switch_to_block(other);
    }

    pub(crate) fn unary(&mut self, pc: usize, op: UnOp) {
        match op {
            UnOp::Inc | UnOp::Dec | UnOp::Neg | UnOp::Plus | UnOp::ToNumeric | UnOp::BitNot => {
                let a = self.acc_addr();
                let slow = self.cold_block();
                if matches!(op, UnOp::Inc | UnOp::Dec) && oxide_js_vm::value::int32_words() {
                    self.int_inc_dec(pc, op, a);
                }
                let f = self.checked_number(a, slow);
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
                        self.store_int(a, n);
                        None
                    }
                    _ => None,
                };
                if let Some(r) = r {
                    // The accumulator holds a Number: only the payload changes.
                    self.b.ins().store(mem(), r, a, 0);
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
                let w = self.word(a);
                let t = self.typeof_index(w);
                let prim =
                    self.b
                        .ins()
                        .icmp_imm_s(IntCC::UnsignedLessThan, t, TYPEOF_NAMES.len() as i64);
                let fast = self.b.create_block();
                let slow = self.cold_block();
                self.b.ins().brif(prim, fast, &[], slow, &[]);
                self.b.switch_to_block(fast);
                let off = self.b.ins().imul_imm_s(t, L::SIZE as i64);
                let base = self.typeof_base();
                let src = self.b.ins().iadd(base, off);
                self.copy(a, src);
                self.next(pc);
                self.b.switch_to_block(slow);
                self.typeof_object(pc, a, w);
                self.exec(pc);
            }
            UnOp::ToPropertyKey => {
                // Numbers, strings and symbols stay as they are (see the
                // VM's `unary_op`).
                let a = self.acc_addr();
                let w = self.word(a);
                let n = self.w_is_num(w);
                let t = self.tag_of(w);
                let s = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::Equal, t, L::TAG_STRING as i64);
                let y = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::Equal, t, L::TAG_SYMBOL as i64);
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

/// Value-level operations for `ir::lower`: the baseline's encodings and
/// helper calls on values in machine registers rather than frame slots.
impl Tx<'_, '_> {
    /// Stores word `w` at `a`.
    pub(crate) fn store_word(&mut self, a: V, w: V) {
        self.store_word0(a, w);
    }

    /// The word at `a`.
    pub(crate) fn load_word(&mut self, a: V) -> V {
        self.word(a)
    }

    /// The raw value word of the int32 `i` (see [`Tx::store_int`]).
    pub(crate) fn box_int32(&mut self, i: V) -> V {
        if oxide_js_vm::value::int32_words() {
            self.int32_word(i)
        } else {
            let f = self.b.ins().fcvt_from_sint(types::F64, i);
            self.b.ins().bitcast(types::I64, MemFlagsData::new(), f)
        }
    }

    /// The int32 of word `w`, a Number known to hold an int32 (opt1's
    /// `I32` type): the low word of an int32 word, else the double
    /// converted.
    pub(crate) fn word_int32(&mut self, w: V) -> V {
        let int = self.w_is_int32(w);
        let done = self.b.create_block();
        let r = self.b.append_block_param(done, types::I32);
        let ib = self.b.create_block();
        let db = self.b.create_block();
        self.b.ins().brif(int, ib, &[], db, &[]);
        self.b.switch_to_block(ib);
        let i = self.b.ins().ireduce(types::I32, w);
        self.b.ins().jump(done, &[BlockArg::Value(i)]);
        self.b.switch_to_block(db);
        let f = self.b.ins().bitcast(types::F64, MemFlagsData::new(), w);
        let i = self.b.ins().fcvt_to_sint_sat(types::I32, f);
        self.b.ins().jump(done, &[BlockArg::Value(i)]);
        self.b.switch_to_block(done);
        r
    }

    /// The Number at `a` as an `f64`, or a jump to `fail` (`None`: it is
    /// known to be a Number). See [`Tx::checked_number`].
    pub(crate) fn number_at(&mut self, a: V, fail: Option<Block>) -> V {
        self.number_or(a, fail)
    }

    /// [`Tx::number_at`] of a word in a machine register.
    pub(crate) fn word_to_number(&mut self, w: V, fail: Option<Block>) -> V {
        let x = self.b.ins().bitcast(types::F64, MemFlagsData::new(), w);
        let ord = self.b.ins().fcmp(FloatCC::Ordered, x, x);
        let cont = self.b.create_block();
        let r = self.b.append_block_param(cont, types::F64);
        let nan = self.cold_block();
        self.b
            .ins()
            .brif(ord, cont, &[BlockArg::Value(x)], nan, &[]);
        self.b.switch_to_block(nan);
        self.word_number(w, x, fail, cont);
        self.b.switch_to_block(cont);
        r
    }

    /// ToInt32 of `f` (inline below 2^63 in magnitude, else `h_to_int32`).
    pub(crate) fn float_to_int32(&mut self, f: V) -> V {
        let done = self.b.create_block();
        let r = self.b.append_block_param(done, types::I32);
        let fast = self.b.create_block();
        let slow = self.cold_block();
        let ok = self.int_convertible(f);
        self.b.ins().brif(ok, fast, &[], slow, &[]);
        self.b.switch_to_block(fast);
        let i = self.emit_to_int32(f);
        self.b.ins().jump(done, &[BlockArg::Value(i)]);
        self.b.switch_to_block(slow);
        let i = self
            .call(self.sig_f2i, self.helpers.to_int32, &[f])
            .expect("to_int32 returns a value");
        self.b.ins().jump(done, &[BlockArg::Value(i)]);
        self.b.switch_to_block(done);
        r
    }

    /// `x % y` on doubles (`h_fmod`).
    pub(crate) fn fmod(&mut self, x: V, y: V) -> V {
        self.call(self.sig_fmod, self.helpers.fmod, &[x, y])
            .expect("fmod returns a value")
    }

    /// Calls `h_safepoint` for a back-edge to `target`; returns its result
    /// (negative: leave compiled code with it).
    pub(crate) fn call_safepoint(&mut self, target: u32) -> V {
        let pc = self.iconst32(i64::from(target));
        let (sig, addr) = (self.sig_safepoint, self.helpers.safepoint);
        let ctx = self.ctx();
        self.call(sig, addr, &[ctx, pc])
            .expect("safepoint returns a value")
    }

    /// Calls `h_deopt` with `reason` for the function's slot.
    pub(crate) fn call_deopt(&mut self, reason: u32) {
        let s = self.b.ins().iconst(PTR, self.slot);
        let reason = self.iconst32(i64::from(reason));
        let ctx = self.ctx();
        self.call(self.sig_deopt, self.helpers.deopt, &[ctx, s, reason]);
    }
}

/// Direct helper calls of the built-ins opt1 runs without a call (for
/// `ir::lower`).
impl Tx<'_, '_> {
    /// The object layout, if compiled code reads objects in place.
    pub(crate) fn obj_layout(&self) -> Option<ObjLayout> {
        self.obj
    }

    /// `Math` function `op` of `x` (and `y`) through `h_math`, NaN
    /// canonicalized.
    pub(crate) fn call_math(&mut self, op: crate::opt::MathOp, x: V, y: V) -> V {
        let opc = self.iconst32(op as i64);
        let r = self
            .call(self.sig_math, self.helpers.math, &[opc, x, y])
            .expect("math returns a value");
        self.canonical_nan(r)
    }

    /// `h_char_code_at` of the string at `sa` and index `x`: the code
    /// unit, or a negative number.
    pub(crate) fn call_char_code_at(&mut self, sa: V, x: V) -> V {
        let ctx = self.ctx();
        self.call(self.sig_str_unit, self.helpers.char_code_at, &[ctx, sa, x])
            .expect("char_code_at returns a value")
    }

    /// `h_from_char_code` of `x` into the accumulator.
    pub(crate) fn call_from_char_code(&mut self, x: V) {
        let a = self.acc_addr();
        let ctx = self.ctx();
        self.call(
            self.sig_str_store,
            self.helpers.from_char_code,
            &[ctx, a, x],
        );
    }

    /// `h_array_push` of the value at `va` onto the Array at `ta`: the new
    /// length, or a negative number.
    pub(crate) fn call_array_push(&mut self, ta: V, va: V) -> V {
        let ctx = self.ctx();
        self.call(self.sig_push, self.helpers.array_push, &[ctx, ta, va])
            .expect("array_push returns a value")
    }

    /// `h_str_length` of the value at `ra`: the length, or a negative
    /// number.
    pub(crate) fn call_str_length(&mut self, ra: V) -> V {
        let ctx = self.ctx();
        self.call(self.sig_str_len, self.helpers.str_length, &[ctx, ra])
            .expect("str_length returns a value")
    }
}

/// Calls run inline by JSIR (`ir::lower`, design-jsir.md §5.3 stage (a)):
/// the guards on the callee, the inlined body's value operations, and the
/// frame materialization of an inlined frame state.
impl Tx<'_, '_> {
    /// The address of the call site of the `Call` at `pc`.
    pub(crate) fn call_site_addr(&self, pc: usize) -> i64 {
        self.calls + i64::from(self.call_index[pc]) * std::mem::size_of::<rt::CallSite>() as i64
    }

    /// 1 if the `Call` operands in registers `callee` and `this` may run
    /// inline (opt1's guards: a function with code `code_word` of the
    /// running frame's realm, native stack and frame vector room, an object
    /// `this` if `this_object`), else 0.
    pub(crate) fn inline_guard(
        &mut self,
        o: &ObjLayout,
        callee: u32,
        this: u32,
        code_word: u64,
        this_object: bool,
    ) -> V {
        let ca = self.reg_addr(callee);
        let ta = self.reg_addr(this);
        self.inline_guard_at(o, ca, ta, code_word, this_object)
    }

    /// [`Tx::inline_guard`] with the callee and `this` at addresses `ca`
    /// and `ta`.
    pub(crate) fn inline_guard_at(
        &mut self,
        o: &ObjLayout,
        ca: V,
        ta: V,
        code_word: u64,
        this_object: bool,
    ) -> V {
        let (l, f) = (o.l, o.f);
        let done = self.b.create_block();
        let r = self.b.append_block_param(done, types::I8);
        let no = self.cold_block();
        let ob = self.value_object(o, ca, no, None);
        let ktag = self.b.ins().uload8(types::I32, mem(), ob, l.kind as i32);
        let is_fn = self.b.ins().icmp_imm_s(
            IntCC::Equal,
            ktag,
            i64::from(oxide_js_vm::object::kind_tags::FUNCTION),
        );
        self.guard(is_fn, no);
        let fd = self
            .b
            .ins()
            .load(PTR, mem(), ob, (l.kind + f.kind_box) as i32);
        let code = self.b.ins().load(types::I64, mem(), fd, f.fn_code as i32);
        let same = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, code, code_word as i64);
        let realm = self.b.ins().load(types::I32, mem(), fd, f.fn_realm as i32);
        let fr = self.frame_field(o, f.frame_realm);
        let crealm = self.b.ins().load(types::I32, mem(), fr, 0);
        let same_realm = self.b.ins().icmp(IntCC::Equal, realm, crealm);
        let sp = self.b.ins().get_stack_pointer(PTR);
        let floor = self.ctx_load(PTR, rt::OFF_STACK_FLOOR);
        let room = self.b.ins().icmp(IntCC::UnsignedGreaterThan, sp, floor);
        let vm = self.vm_addr();
        let flen = self.b.ins().load(
            types::I64,
            mem(),
            vm,
            (f.frames + o.vec_len as usize) as i32,
        );
        let maxf = self
            .b
            .ins()
            .load(types::I64, mem(), vm, f.max_frames as i32);
        let frames = self.b.ins().icmp(IntCC::UnsignedLessThan, flen, maxf);
        let a = self.b.ins().band(same, same_realm);
        let b2 = self.b.ins().band(room, frames);
        let ok = self.b.ins().band(a, b2);
        self.guard(ok, no);
        if this_object {
            let is_obj = self.has_tag(ta, L::TAG_OBJECT);
            self.guard(is_obj, no);
        }
        let one = self.b.ins().iconst(types::I8, 1);
        self.b.ins().jump(done, &[BlockArg::Value(one)]);
        self.b.switch_to_block(no);
        let zero = self.b.ins().iconst(types::I8, 0);
        self.b.ins().jump(done, &[BlockArg::Value(zero)]);
        self.b.switch_to_block(done);
        r
    }

    /// Whether the value at address `ca` is the native function whose
    /// behaviour (at offset `off` of its native data) is `f` (an `i8`).
    pub(crate) fn is_builtin_at(&mut self, o: &ObjLayout, ca: V, f: usize, off: usize) -> V {
        let done = self.b.create_block();
        let r = self.b.append_block_param(done, types::I8);
        let no = self.cold_block();
        self.guard_builtin_at(o, ca, f, off, no);
        let one = self.b.ins().iconst(types::I8, 1);
        self.b.ins().jump(done, &[BlockArg::Value(one)]);
        self.b.switch_to_block(no);
        let zero = self.b.ins().iconst(types::I8, 0);
        self.b.ins().jump(done, &[BlockArg::Value(zero)]);
        self.b.switch_to_block(done);
        r
    }

    /// Whether word `w` is `undefined` or `null` (an `i8`).
    pub(crate) fn word_is_nullish(&mut self, w: V) -> V {
        self.w_is_nullish(w)
    }

    /// Whether word `w` is an object (an `i8`).
    pub(crate) fn word_is_object(&mut self, w: V) -> V {
        self.w_has_tag(w, L::TAG_OBJECT)
    }

    /// The address of a scratch word of the machine frame holding `w`
    /// (`k`: 0, 1 or 2), for emitters that read a value at an address.
    pub(crate) fn spill(&mut self, w: V, k: usize) -> V {
        let ss = match self.scratch {
            Some(s) => s,
            None => {
                let s = self
                    .b
                    .create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
                        cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
                        3 * L::SIZE as u32,
                        3,
                    ));
                self.scratch = Some(s);
                s
            }
        };
        let a = self.b.ins().stack_addr(PTR, ss, (k * L::SIZE) as i32);
        self.b.ins().store(mem(), w, a, 0);
        a
    }

    /// `h_push_virtual` for the call at site `site` with deopt `reason`:
    /// the frame count after pushing the callee's frame, or a negative
    /// exit code.
    /// `callee`: the address of the slot of the inlined function whose
    /// check failed (0: none).
    /// `this`: the address of the receiver of a `new` run inline (a
    /// construct frame), or `None` for a call.
    pub(crate) fn call_push_virtual(
        &mut self,
        site: i64,
        reason: u32,
        callee: i64,
        this: Option<V>,
    ) -> V {
        let cc = self.b.func.signature.call_conv;
        let sg = match self.sig_push_virtual {
            Some(s) => s,
            None => {
                let s = self.b.import_signature(sig(
                    cc,
                    &[PTR, PTR, PTR, types::I32, PTR, PTR],
                    Some(types::I64),
                ));
                self.sig_push_virtual = Some(s);
                s
            }
        };
        let s = self.b.ins().iconst(PTR, site);
        let slot = self.b.ins().iconst(PTR, self.slot);
        let r = self.iconst32(i64::from(reason));
        let c = self.b.ins().iconst(PTR, callee);
        let t = match this {
            Some(t) => t,
            None => self.b.ins().iconst(PTR, 0),
        };
        let ctx = self.ctx();
        self.call(sg, self.helpers.push_virtual, &[ctx, s, slot, r, c, t])
            .expect("push_virtual returns a value")
    }

    /// The address of the compiled function's `rt::OptSlot`.
    pub(crate) fn fn_slot(&self) -> i64 {
        self.slot
    }

    /// `h_materialize` of descriptor `desc` (an `rt::MatDesc`) with the
    /// words at `buf` and `mode` (the deopt reason, `rt::MAT_FINISH`): 0 or
    /// an exit code (design-jsir.md §14.26).
    pub(crate) fn call_materialize(&mut self, desc: i64, buf: V, mode: u64) -> V {
        let cc = self.b.func.signature.call_conv;
        let sg = self
            .b
            .import_signature(sig(cc, &[PTR, PTR, PTR, types::I64], Some(types::I64)));
        let d = self.b.ins().iconst(PTR, desc);
        let m = self.b.ins().iconst(types::I64, mode as i64);
        let ctx = self.ctx();
        self.call(sg, self.helpers.materialize, &[ctx, d, buf, m])
            .expect("materialize returns a value")
    }

    /// The address of word `k` of the materialization buffer of `words`
    /// words (a stack slot of the machine frame, made on first use).
    pub(crate) fn mat_buf_addr(&mut self, words: u32, k: u32) -> V {
        let ss = match self.mat_buf {
            Some(s) => s,
            None => {
                let s = self
                    .b
                    .create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
                        cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
                        words.max(1) * 8,
                        3,
                    ));
                self.mat_buf = Some(s);
                s
            }
        };
        self.b.ins().stack_addr(PTR, ss, (k * 8) as i32)
    }

    /// The address of the argument slots of a direct WebAssembly call
    /// (`wasm::jscall::MAX_ARGS` words, a stack slot of the machine frame
    /// made on first use).
    pub(crate) fn wasm_slots(&mut self) -> V {
        let ss = match self.wasm_slots {
            Some(s) => s,
            None => {
                let s = self
                    .b
                    .create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
                        cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
                        8 * 8,
                        3,
                    ));
                self.wasm_slots = Some(s);
                s
            }
        };
        self.b.ins().stack_addr(PTR, ss, 0)
    }

    /// `rt::h_call_wasm` of the function `func` (a `wasm::jscall::WasmDirect`)
    /// with the arguments in `slots` ([`Tx::wasm_slots`]), from the
    /// compiled function's call at `pc` with `levels` virtual frames
    /// described by `virt`: 0 (the result in the first slot), or an exit
    /// code.
    pub(crate) fn call_call_wasm(
        &mut self,
        func: i64,
        slots: V,
        pc: u32,
        levels: u32,
        virt: i64,
    ) -> V {
        let cc = self.b.func.signature.call_conv;
        let sg = self.b.import_signature(sig(
            cc,
            &[PTR, PTR, PTR, types::I64, types::I64],
            Some(types::I64),
        ));
        let f = self.b.ins().iconst(PTR, func);
        let pl = self
            .b
            .ins()
            .iconst(types::I64, (i64::from(levels) << 32) | i64::from(pc));
        let w = self.b.ins().iconst(types::I64, virt);
        let ctx = self.ctx();
        self.call(sg, self.helpers.call_wasm, &[ctx, f, slots, pl, w])
            .expect("call_wasm returns a value")
    }

    /// `h_exec_inlined` of instruction `pc` of the innermost of `levels`
    /// inlined frames just materialized: 0, or an exit code.
    pub(crate) fn call_exec_inlined(&mut self, pc: u32, levels: usize) -> V {
        let cc = self.b.func.signature.call_conv;
        let sg = self
            .b
            .import_signature(sig(cc, &[PTR, types::I32, types::I64], Some(types::I64)));
        let p = self.iconst32(i64::from(pc));
        let n = self.b.ins().iconst(types::I64, levels as i64);
        let ctx = self.ctx();
        self.call(sg, self.helpers.exec_inlined, &[ctx, p, n])
            .expect("exec_inlined returns a value")
    }

    /// Counts a call out of inlined code with lazy frames
    /// (`rt::LAZY_CALLS`, statistics; a plain add: races only lose counts).
    pub(crate) fn count_lazy_call(&mut self) {
        let at = self
            .b
            .ins()
            .iconst(PTR, std::ptr::from_ref(&rt::LAZY_CALLS) as i64);
        let c = self.b.ins().load(types::I64, mem(), at, 0);
        let c = self.b.ins().iadd_imm_s(c, 1);
        self.b.ins().store(mem(), c, at, 0);
    }

    /// `h_call_lazy` of a call out of inlined code through call site
    /// `site` (callee register `callee`, `argc` arguments, the compiled
    /// function's call at `pc`, `levels` virtual frames with word `virt`):
    /// 0, `rt::LAZY_UNHANDLED`, or an exit code.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn call_call_lazy(
        &mut self,
        site: i64,
        ways: usize,
        callee: u32,
        argc: u32,
        pc: u32,
        levels: u32,
        virt: i64,
    ) -> V {
        let cc = self.b.func.signature.call_conv;
        let sg = self.b.import_signature(sig(
            cc,
            &[PTR, PTR, types::I64, types::I64, types::I64],
            Some(types::I64),
        ));
        let s = self.b.ins().iconst(PTR, site);
        let regs = self
            .b
            .ins()
            .iconst(types::I64, (i64::from(argc) << 32) | i64::from(callee));
        let pl = self.b.ins().iconst(
            types::I64,
            ((ways as i64) << 48) | (i64::from(levels) << 32) | i64::from(pc),
        );
        let w = self.b.ins().iconst(types::I64, virt);
        let ctx = self.ctx();
        self.call(sg, self.helpers.call_lazy, &[ctx, s, regs, pl, w])
            .expect("call_lazy returns a value")
    }

    /// `h_accessor_lazy` of an inlined callee's `GetNamed` / `SetNamed`
    /// (`set`) through inline-cache site `site` on the receiver word `recv`
    /// (with the stored word `value`), `levels` virtual frames with word
    /// `virt` hanging from the compiled function's instruction `pc`: 0,
    /// `rt::LAZY_UNHANDLED`, or an exit code. `strict`: a store of strict
    /// code (a failed `[[Set]]` throws).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn call_accessor_lazy(
        &mut self,
        site: i64,
        recv: V,
        value: V,
        name: i64,
        set: bool,
        strict: bool,
        pc: u32,
        levels: u32,
        virt: i64,
    ) -> V {
        let cc = self.b.func.signature.call_conv;
        let sg = self.b.import_signature(sig(
            cc,
            &[PTR, PTR, PTR, PTR, PTR, types::I64, types::I64],
            Some(types::I64),
        ));
        let ra = self.spill(recv, 0);
        let va = self.spill(value, 1);
        let s = self.b.ins().iconst(PTR, site);
        let w = self.b.ins().iconst(types::I64, virt);
        let ls = self.b.ins().iconst(
            types::I64,
            (i64::from(pc) << 32)
                | (i64::from(strict) << rt::LAZY_STRICT_BIT)
                | (i64::from(set) << rt::LAZY_SET_BIT)
                | i64::from(levels),
        );
        let na = self.b.ins().iconst(PTR, name);
        let ctx = self.ctx();
        self.call(sg, self.helpers.accessor_lazy, &[ctx, s, ra, va, na, w, ls])
            .expect("accessor_lazy returns a value")
    }

    /// `h_finish_lazy` of a call out of inlined code (exit code `r`, frame
    /// count `depth`, the compiled function's call at `pc`): 0, or an exit
    /// code.
    pub(crate) fn call_finish_lazy(&mut self, depth: V, r: V, pc: u32, levels: u32) -> V {
        let cc = self.b.func.signature.call_conv;
        let sg = self.b.import_signature(sig(
            cc,
            &[PTR, types::I64, types::I64, types::I32, types::I32],
            Some(types::I64),
        ));
        let p = self.iconst32(i64::from(pc));
        let n = self.iconst32(i64::from(levels));
        let ctx = self.ctx();
        self.call(sg, self.helpers.finish_lazy, &[ctx, depth, r, p, n])
            .expect("finish_lazy returns a value")
    }

    /// `h_value_op` (`rt::value_op`) with immediate `imm` and the values at
    /// addresses `a` and `b`: the result word.
    /// `h_light_v` of [`oxide_js_vm::jit::light_op`] operation `op` with
    /// operands `x`, `y` of instruction `pc`: the value's word or the hole.
    pub(crate) fn call_light_v(&mut self, op: u32, x: u32, y: u32, pc: u32) -> V {
        let cc = self.b.func.signature.call_conv;
        let sg = self.b.import_signature(sig(
            cc,
            &[PTR, types::I32, types::I32, PTR, types::I32],
            Some(types::I64),
        ));
        let o = self.iconst32(i64::from(op));
        let x = self.iconst32(i64::from(x));
        let y = self.b.ins().iconst(PTR, i64::from(y));
        let p = self.iconst32(i64::from(pc));
        let ctx = self.ctx();
        self.call(sg, self.helpers.light_v, &[ctx, o, x, y, p])
            .expect("h_light_v returns a value")
    }

    pub(crate) fn call_value_op(&mut self, op: u32, imm: u64, a: V, b: V) -> V {
        let cc = self.b.func.signature.call_conv;
        let sg = self.b.import_signature(sig(
            cc,
            &[PTR, types::I32, types::I64, PTR, PTR],
            Some(types::I64),
        ));
        let o = self.iconst32(i64::from(op));
        let k = self.b.ins().iconst(types::I64, imm as i64);
        let ctx = self.ctx();
        self.call(sg, self.helpers.value_op, &[ctx, o, k, a, b])
            .expect("value_op returns a value")
    }

    /// `h_named_get_v` (`set`: `h_named_set_v`) of the object at address
    /// `oa` through site `site`, with the name (or 0) or the value at `x`.
    pub(crate) fn call_named_v(&mut self, set: bool, oa: V, site: i64, x: V) -> V {
        let cc = self.b.func.signature.call_conv;
        let sg = self
            .b
            .import_signature(sig(cc, &[PTR, PTR, PTR, PTR, PTR], Some(types::I64)));
        let s = self.b.ins().iconst(PTR, site);
        let layout = self.b.ins().iconst(PTR, self.obj_addr);
        let ctx = self.ctx();
        let addr = if set {
            self.helpers.named_set_v
        } else {
            self.helpers.named_get_v
        };
        self.call(sg, addr, &[ctx, oa, s, layout, x])
            .expect("named helpers return a value")
    }

    /// `h_keyed_get_v` (`set`: `h_keyed_set_v`) of the object and key at
    /// addresses `oa` and `ka`, with the keyed site (or null) or the value
    /// at `x`.
    pub(crate) fn call_keyed_v(&mut self, set: bool, oa: V, ka: V, x: V) -> V {
        let cc = self.b.func.signature.call_conv;
        let sg = self
            .b
            .import_signature(sig(cc, &[PTR, PTR, PTR, PTR], Some(types::I64)));
        let ctx = self.ctx();
        let addr = if set {
            self.helpers.keyed_set_v
        } else {
            self.helpers.keyed_get_v
        };
        self.call(sg, addr, &[ctx, oa, ka, x])
            .expect("keyed helpers return a value")
    }

    /// `h_finish` of the call at site `site` whose callee's frame (frame
    /// count `depth`) continues at callee pc `pc`: the exit code.
    pub(crate) fn call_finish(&mut self, site: i64, depth: V, pc: u32) -> V {
        let s = self.b.ins().iconst(PTR, site);
        let p = self.b.ins().iconst(types::I64, i64::from(pc));
        let ctx = self.ctx();
        self.call(self.sig_finish, self.helpers.finish, &[ctx, s, depth, p])
            .expect("finish returns a value")
    }
}

/// The test modes of JSIR (design-jsir.md §9.4, §9.5).
impl Tx<'_, '_> {
    /// `h_check_root` of word `w` held after the safepoint at `pc`.
    pub(crate) fn call_check_root(&mut self, w: V, pc: u32) {
        let cc = self.b.func.signature.call_conv;
        let sg = match self.sig_check_root {
            Some(s) => s,
            None => {
                let s = self
                    .b
                    .import_signature(sig(cc, &[PTR, types::I64, types::I32], None));
                self.sig_check_root = Some(s);
                s
            }
        };
        let p = self.iconst32(i64::from(pc));
        let ctx = self.ctx();
        self.call(sg, self.helpers.check_root, &[ctx, w, p]);
    }

    /// Whether the stable epoch moved on since the code with dependency
    /// record `deps` last checked (design-jsir.md §7.4): if it did,
    /// `rt::h_revalidate`; continues in a new block when the code is still
    /// valid, else in the returned block (cold, empty: the caller leaves
    /// compiled code there).
    pub(crate) fn check_deps(&mut self, deps: i64) -> Block {
        let a = self.b.ins().iconst(PTR, deps);
        let mine = self.b.ins().load(types::I64, mem(), a, rt::DEPS_EPOCH);
        let vm = self.vm_addr();
        let off = oxide_js_vm::Vm::jit_stable_epoch_offset() as i32;
        let now = self.b.ins().load(types::I64, mem(), vm, off);
        let moved = self.b.ins().icmp(IntCC::NotEqual, mine, now);
        let slow = self.cold_block();
        let cont = self.b.create_block();
        self.b.ins().brif(moved, slow, &[], cont, &[]);
        self.b.switch_to_block(slow);
        let cc = self.b.func.signature.call_conv;
        let sg = self
            .b
            .import_signature(sig(cc, &[PTR, PTR], Some(types::I64)));
        let ctx = self.ctx();
        let r = self
            .call(sg, self.helpers.revalidate, &[ctx, a])
            .expect("revalidate returns a value");
        let ok = self.b.ins().icmp_imm_s(IntCC::NotEqual, r, 0);
        let out = self.cold_block();
        self.b.ins().brif(ok, cont, &[], out, &[]);
        self.b.switch_to_block(cont);
        out
    }

    /// Makes sure the frame has `n` extra root slots above its registers
    /// (`rt::h_reserve_roots` when the value stack ends below them; with the
    /// object layout the stack's length is compared inline). A failure
    /// returns its exit code.
    pub(crate) fn reserve_roots(&mut self, n: u32) {
        let need = i64::from(self.code.num_regs + n) * L::SIZE as i64;
        let slow = self.cold_block();
        let cont = self.b.create_block();
        if let Some(o) = self.obj {
            let vm = self.vm_addr();
            let sv = o.f.stack;
            let slen = self
                .b
                .ins()
                .load(types::I64, mem(), vm, (sv + o.vec_len as usize) as i32);
            let sptr = self
                .b
                .ins()
                .load(PTR, mem(), vm, (sv + o.vec_ptr as usize) as i32);
            let sbytes = self.b.ins().imul_imm_s(slen, L::SIZE as i64);
            let end = self.b.ins().iadd(sptr, sbytes);
            let regs = self.regs();
            let want = self.b.ins().iadd_imm_s(regs, need);
            let short = self.b.ins().icmp(IntCC::UnsignedGreaterThan, want, end);
            self.b.ins().brif(short, slow, &[], cont, &[]);
        } else {
            self.b.ins().jump(slow, &[]);
        }
        self.b.switch_to_block(slow);
        let cc = self.b.func.signature.call_conv;
        let sg = self
            .b
            .import_signature(sig(cc, &[PTR, types::I64], Some(types::I64)));
        let k = self.b.ins().iconst(types::I64, i64::from(n));
        let ctx = self.ctx();
        let r = self
            .call(sg, self.helpers.reserve_roots, &[ctx, k])
            .expect("reserve_roots returns a value");
        let failed = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, r, 0);
        let out = self.cold_block();
        self.b.ins().brif(failed, out, &[], cont, &[]);
        self.b.switch_to_block(out);
        self.b.ins().return_(&[r]);
        self.b.switch_to_block(cont);
    }

    /// Counts down `rt::DEOPT_TICK`: jumps to `forced` (setting it back to
    /// `n`) when it reaches 0, else continues in a new block.
    pub(crate) fn deopt_tick(&mut self, n: i64, forced: Block) {
        let at = self.b.ins().iconst(PTR, rt::deopt_tick_addr());
        let c = self.b.ins().load(types::I64, mem(), at, 0);
        let c = self.b.ins().iadd_imm_s(c, -1);
        self.b.ins().store(mem(), c, at, 0);
        let due = self.b.ins().icmp_imm_s(IntCC::SignedLessThanOrEqual, c, 0);
        let reset = self.cold_block();
        let cont = self.b.create_block();
        self.b.ins().brif(due, reset, &[], cont, &[]);
        self.b.switch_to_block(reset);
        let nv = self.b.ins().iconst(types::I64, n);
        self.b.ins().store(mem(), nv, at, 0);
        self.b.ins().jump(forced, &[]);
        self.b.switch_to_block(cont);
    }
}

/// Whether `GetKeyed` tries string keys in a fast helper before the VM
/// (default; `OXJS_KEYED_FAST=0`: not, for A/B runs).
pub(crate) fn keyed_fast() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_KEYED_FAST").is_none_or(|v| v != "0"))
}
