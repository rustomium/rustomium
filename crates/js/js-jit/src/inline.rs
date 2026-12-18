//! Inlining in optimized code (design-jsir.md §5.3, stage (c); JSIR builds
//! the callee's body into the caller's graph, `ir::build`).
//!
//! A `Call` whose site always called the same bytecode function (the
//! site's frame template, captured by the baseline's call path: one
//! capture, `rt::CallSite::captures`) is inlined when the callee qualifies
//! ([`classify`]) and the budgets allow it (`Inner::inline_candidates`).
//! Callees may branch forward, call, allocate and throw:
//!
//! * the instructions JSIR has value operations for run as such, with the
//!   caller's facts: register moves, constants, arguments, `this`, own and
//!   prototype data property loads and own data property stores (field
//!   operations of the callee's sites), global loads, arithmetic and
//!   comparisons on Numbers (unless the callee's feedback saw something
//!   else), truthiness, forward jumps, `Return`;
//! * a `Call` whose own site is monomorphic is inlined in turn, up to
//!   [`INLINE_MAX_DEPTH`] levels;
//! * every other instruction that writes only the accumulator runs in the
//!   VM with the inlined frames materialized around it (`Op::ExecInlined`:
//!   calls, `new`, literals, closures, keyed and generic named accesses,
//!   operators on other values); a `throw` leaves compiled code from the
//!   materialized frames (`Term::Leave`).
//!
//! A failed check in an inlined body leaves through an inlined frame
//! state: the callees' frames are pushed as the calls would have pushed
//! them and the interpreter continues the innermost there. The deopt is
//! also recorded against the callee (`rt::OptSlot::inline_deopts`): after
//! one, it is inlined without deopting field operations; after
//! [`max_inline_deopts`], not at all.
//!
//! Not inlined: callees with loops (back-edges), handlers, environments of
//! their own (`PushEnv` and friends), mapped `arguments`, dynamic scope
//! (`with`, sloppy direct `eval`), `super`, class fields, generators, async
//! functions, arrows and class constructors; recursive calls (a code block
//! appears at most once in an inlining chain).

use oxide_js_bytecode::code::{BinOp, CodeBlock, CodeKind, Insn, JitInfo, UnOp};
use oxide_js_vm::ic::kind;

use crate::codegen::{ConstKind, Source};

/// Callees larger than this are not inlined (monomorphic sites).
pub(crate) const INLINE_MAX_INSNS: usize = 120;
/// Callees with more registers than this are not inlined (every register
/// is written at a frame materialization).
pub(crate) const INLINE_MAX_REGS: u32 = 48;
/// Inlining levels below the compiled function.
pub(crate) const INLINE_MAX_DEPTH: usize = 3;
/// Bytecode instructions inlined into one function at most (and at most
/// twice the function's own, but always [`INLINE_SMALL_ROOT`]).
pub(crate) const INLINE_TOTAL_MAX: usize = 600;
/// The inlining budget of a small function.
pub(crate) const INLINE_SMALL_ROOT: usize = 160;

/// A call the optimized code runs inline.
pub(crate) struct InlineCall {
    /// The callee's code.
    pub(crate) src: Source,
    /// The callee function's code pointer (what `fn_code` holds).
    pub(crate) code_word: u64,
    /// The callee's constant pool.
    pub(crate) pool: i64,
    /// Whether `this` must be an object (a sloppy callee reading `this`).
    pub(crate) this_object: bool,
    /// The address of the callee's `rt::OptSlot` (deopts in its inlined
    /// code are recorded there).
    pub(crate) slot: i64,
    /// Leaf inlining (stage (c) off, [`stage_c`]): the rules of stages (a)
    /// and (b) (Number operators speculated without feedback).
    pub(crate) leaf: bool,
    /// The callee deopted in inlined code before: its property accesses
    /// read the sites at run time, with the VM on a miss (no deopt).
    pub(crate) soft: bool,
    /// The callee's `Math` calls run inline (callee pc, the built-in), as
    /// the compiled function's are.
    pub(crate) math: Vec<(usize, crate::opt::MathCall)>,
    /// The callee's calls inlined in turn: (callee pc, address of the
    /// callee's call site for it, the call).
    pub(crate) nested: Vec<(usize, i64, std::sync::Arc<InlineCall>)>,
    /// A `new` run inline (`ConstructKnown`, design-jsir.md §14.24): the
    /// address of the call site the backend made for the `New` (its
    /// operands, for materialized construct frames); 0 for a call.
    pub(crate) new_site: i64,
    /// The callee's calls that are not inlined but run with lazy inlined
    /// frames (design-jsir.md §14.25, [`lazy_frames`]).
    pub(crate) lazy: Vec<LazyCall>,
    /// The callee's code block (its address: the snapshot finds the `Rc`
    /// among the inlined code blocks it keeps).
    pub(crate) code_addr: usize,
    /// The other callees of a polymorphic call site (design-jsir.md §5.3,
    /// §14.25): tried in order after this one, each behind its own guard;
    /// the call runs as a call when none matches.
    pub(crate) alts: Vec<std::sync::Arc<InlineCall>>,
    /// `Function.prototype.apply` of the callee's realm (its native behaviour
    /// and the behaviour's offset) when its `CallApplyArgs` run with lazy
    /// frames ([`lazy_apply`]).
    pub(crate) apply_fn: Option<(usize, usize)>,
    /// How the call is entered (design-jsir.md §14.26).
    pub(crate) via: Via,
    /// For a `new`: the prototype its receiver got when the snapshot was
    /// taken and the shape of that receiver before its constructor ran
    /// (`Vm::jit_receiver_shape`), for escape analysis (design-jsir.md
    /// §5.4); `None` if not known.
    pub(crate) recv: Option<(u64, u32)>,
}

/// How an inlined callee is entered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Via {
    /// A `Call` or `new` through a call site.
    Call,
    /// The getter of the `GetNamed` whose plain site is at `site`, on a
    /// prototype `depth` levels up (design-jsir.md §14.26).
    Getter { site: i64, depth: u8 },
    /// The setter of a `SetNamed` (as for `Getter`).
    Setter { site: i64, depth: u8 },
    /// The function `f.apply(x, arguments)` calls (design-jsir.md §14.26).
    Apply,
    /// The function `f.call(x, ...)` calls.
    CallFn,
}

/// A call out of inlined code with lazy inlined frames (design-jsir.md
/// §14.25): the callee pc, the address of the callee's call site for it
/// (its frame template), and the virtual-frames descriptor of the call
/// (`Virtuals`; set by the snapshot once the inlining tree is final).
#[derive(Debug)]
pub(crate) struct LazyCall {
    pub(crate) pc: usize,
    pub(crate) site: i64,
    pub(crate) desc: std::sync::atomic::AtomicU32,
    /// Nonzero: `site` is an `rt::LazySites` of that many frame templates
    /// (design-jsir.md §14.26, [`lazy_ways`]).
    pub(crate) ways: u8,
    /// `Function.prototype.call` of the callee's realm (its native
    /// behaviour and the behaviour's offset) when the site called through
    /// it (`f.call(x, ...)`, `rt::CallSite::through`): such a call forwards
    /// to `f` with lazy frames (design-jsir.md §14.26).
    pub(crate) call_fn: Option<(usize, usize)>,
    /// The WebAssembly function the call's site called (a call, `None`
    /// for accessors): compiled code calls it directly behind a guard on
    /// the callee (`ir::Op::CallWasm`).
    pub(crate) wasm: Option<WasmTarget>,
}

/// A WebAssembly function a call out of inlined code calls directly
/// (`ir::Op::CallWasm`, design-jsir.md §14.25): the callee's word the guard
/// compares with, the `wasm::jscall::WasmDirect` compiled code passes to
/// `rt::h_call_wasm`, and the signature (`wasm::jscall::sig_code`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct WasmTarget {
    pub(crate) word: u64,
    pub(crate) site: i64,
    pub(crate) sig: u32,
}

/// Whether calls out of inlined code call WebAssembly functions directly
/// (`OXJS_IR_WASM_CALLS=0`: through `rt::h_call_lazy`, as before).
#[cfg(feature = "wasm")]
pub(crate) fn wasm_calls() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_IR_WASM_CALLS").map_or(true, |v| v.trim() != "0"))
}

thread_local! {
    /// While the calls inlined at one call of the compiled function are
    /// snapshotted: a direct WebAssembly call there deoptimized before
    /// (`ir::analysis::REASON_WASM`), so none is made again.
    pub(crate) static WASM_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl InlineCall {
    /// The nested call inlined at callee pc `pc`.
    pub(crate) fn nested_at(&self, pc: usize) -> Option<(i64, &InlineCall)> {
        self.nested.iter().find(|n| n.0 == pc).map(|n| (n.1, &*n.2))
    }

    /// The nested call at callee pc `pc` entered as `via` says (`f` decides
    /// which entries qualify).
    pub(crate) fn nested_via(&self, pc: usize, f: impl Fn(Via) -> bool) -> Option<&InlineCall> {
        self.nested
            .iter()
            .find(|n| n.0 == pc && f(n.2.via))
            .map(|n| &*n.2)
    }

    /// The call at callee pc `pc` run with lazy inlined frames, if any.
    pub(crate) fn lazy_at(&self, pc: usize) -> Option<&LazyCall> {
        self.lazy.iter().find(|l| l.pc == pc)
    }

    /// The `Math` built-in called at callee pc `pc`, if run inline.
    pub(crate) fn math_at(&self, pc: usize) -> Option<crate::opt::MathCall> {
        self.math.iter().find(|m| m.0 == pc).map(|m| m.1)
    }

    /// Calls inlined in this tree (this one included).
    pub(crate) fn count(&self) -> usize {
        1 + self.nested.iter().map(|n| n.2.count()).sum::<usize>()
            + self.alts.iter().map(|a| a.count()).sum::<usize>()
    }

    /// Bytecode instructions inlined in this tree.
    pub(crate) fn size(&self) -> usize {
        self.src.insns.len()
            + self.nested.iter().map(|n| n.2.size()).sum::<usize>()
            + self.alts.iter().map(|a| a.size()).sum::<usize>()
    }

    /// Instructions run by the VM ([`Rule::Generic`], calls not inlined)
    /// in this tree that may run: the callee's feedback does not show them
    /// as never executed ([`cold`]).
    pub(crate) fn generic(&self) -> usize {
        let own = (0..self.src.insns.len())
            .filter(|&p| {
                (match rule(&self.src, p, self.soft, self.leaf) {
                    Rule::Generic => self.lazy_at(p).is_none(),
                    Rule::Call => {
                        self.nested_at(p).is_none()
                            && self.math_at(p).is_none()
                            && self.lazy_at(p).is_none()
                    }
                    _ => false,
                }) && !cold(&self.src, p)
            })
            .count();
        own + self.nested.iter().map(|n| n.2.generic()).sum::<usize>()
            + self.alts.iter().map(|a| a.generic()).sum::<usize>()
    }

    /// The instruction kinds [`InlineCall::generic`] counts in this tree,
    /// each once (statistics: what keeps trees from being inlined).
    pub(crate) fn generic_kinds(&self, out: &mut Vec<&'static str>) {
        for p in 0..self.src.insns.len() {
            if cold(&self.src, p) {
                continue;
            }
            let insn = &self.src.insns[p];
            let k = match rule(&self.src, p, self.soft, self.leaf) {
                Rule::Call
                    if self.nested_at(p).is_some()
                        || self.math_at(p).is_some()
                        || self.lazy_at(p).is_some() =>
                {
                    continue;
                }
                Rule::Generic if self.lazy_at(p).is_some() => continue,
                Rule::Call | Rule::Generic => vm_kind(insn),
                _ => continue,
            };
            if !out.contains(&k) {
                out.push(k);
            }
        }
        for n in &self.nested {
            n.2.generic_kinds(out);
        }
        for a in &self.alts {
            a.generic_kinds(out);
        }
    }
}

/// Interning of statistics names (one per instruction variant).
trait LeakInterned {
    fn leak_interned(self) -> &'static str;
}

impl LeakInterned for String {
    fn leak_interned(self) -> &'static str {
        thread_local! {
            static NAMES: std::cell::RefCell<std::collections::HashMap<String, &'static str>> =
                std::cell::RefCell::new(std::collections::HashMap::new());
        }
        NAMES.with(|n| {
            *n.borrow_mut()
                .entry(self.clone())
                .or_insert_with(|| Box::leak(self.into_boxed_str()))
        })
    }
}

/// `"vm <variant>"` for an instruction run by the VM in inlined code
/// (statistics), with the operator for unary and binary operators.
pub(crate) fn vm_kind(insn: &Insn) -> &'static str {
    let d = format!("{insn:?}");
    let variant: String = d.chars().take_while(char::is_ascii_alphanumeric).collect();
    let key = match insn {
        Insn::Binary { op, .. } | Insn::BinaryReg { op, .. } | Insn::BinaryInt { op, .. } => {
            format!("vm {variant} {op:?}")
        }
        Insn::Unary(op) => format!("vm Unary {op:?}"),
        Insn::GetNamed { .. } | Insn::SetNamed { .. } => {
            format!("vm {variant} (site not monomorphic data)")
        }
        _ => format!("vm {variant}"),
    };
    // Bounded: one name per instruction variant and operator.
    key.leak_interned()
}

impl std::fmt::Debug for InlineCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "inline({} insns, this object {}, soft {}, {} nested, construct {})",
            self.src.insns.len(),
            self.this_object,
            self.soft,
            self.nested.len(),
            self.new_site != 0
        )
    }
}

/// How the inline builder translates a callee instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rule {
    /// A value operation of JSIR (or nothing).
    Native,
    /// Run by the VM in the materialized inlined frames
    /// (`Op::ExecInlined`); the instruction writes only the accumulator.
    Generic,
    /// A `Call`: inlined in turn when its site allows it, else generic.
    Call,
    /// Always throws: compiled code leaves from the materialized frames.
    Throw,
    /// The callee is not inlined.
    Refuse(&'static str),
}

/// Whether the callee's feedback saw a value other than a Number at `pc`.
pub(crate) fn saw_non_number(s: &Source, pc: usize) -> bool {
    s.feedback.as_ref().is_some_and(|f| {
        f.get(pc)
            .is_some_and(|&b| b & JitInfo::SEEN != 0 && b & JitInfo::SEEN_NON_NUMBER != 0)
    })
}

/// Whether instruction `pc` of `s` provably never ran while the callee was
/// watched: an instruction kind that records [`JitInfo::SEEN`] whenever it
/// runs (calls, keyed accesses), without the bit, in recorded feedback; a
/// `new` without a recorded target; a global load with an empty site.
pub(crate) fn cold(s: &Source, pc: usize) -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // `OXJS_IR_INLINE_COLD=0`: every such instruction counts as one that runs.
    if !*ON.get_or_init(|| std::env::var("OXJS_IR_INLINE_COLD").map_or(true, |v| v.trim() != "0")) {
        return false;
    }
    // A `new` that never ran (its target is recorded at every run, design-
    // jsir.md §14.24) and a global load whose site was never filled.
    match s.insns[pc] {
        Insn::New { .. } if value_ops() => return !s.new_ran.contains(&(pc as u32)),
        Insn::LdaGlobal { ic, .. } if value_ops() => return s.ic_kind(ic) == kind::EMPTY,
        _ => {}
    }
    matches!(
        s.insns[pc],
        Insn::Call { .. } | Insn::GetKeyed { .. } | Insn::SetKeyed { .. }
    ) && s
        .feedback
        .as_ref()
        .is_some_and(|f| f.get(pc).is_some_and(|&b| b & JitInfo::SEEN == 0))
}

/// Whether a named site's kind calls an accessor (a getter or setter,
/// which the VM runs).
pub(crate) fn accessor_kind(k: u8) -> bool {
    matches!(
        k,
        kind::OWN_ACCESSOR
            | kind::PROTO_ACCESSOR
            | kind::SETTER
            | kind::X_OWN_ACCESSOR
            | kind::X_PROTO_ACCESSOR
            | kind::X_SETTER
    )
}

/// An equality operator (`==`, `!=`, `===`, `!==`).
pub(crate) fn is_eq(op: BinOp) -> bool {
    matches!(
        op,
        BinOp::Eq | BinOp::NotEq | BinOp::StrictEq | BinOp::StrictNotEq
    )
}

/// Value operations for the instructions of stage (c)'s inlined callees
/// that used to run in the VM (`OXJS_IR_INLINE_OPS`, default on;
/// design-jsir.md §14.24): keyed access, equality of words, environment
/// slots, closures, `ThrowIfHole`.
pub(crate) fn value_ops() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_IR_INLINE_OPS").map_or(true, |v| v.trim() != "0"))
}

fn numeric_op(op: BinOp) -> bool {
    !matches!(
        op,
        BinOp::InstanceOf | BinOp::In | BinOp::Exp | BinOp::Rem | BinOp::UShr
    )
}

/// Whether a binary operator of an inlined body at `pc` runs on Numbers
/// (leaf inlining, [`stage_c`] off: always, as stage (a) did).
pub(crate) fn binary_native(s: &Source, pc: usize, op: BinOp, leaf: bool) -> bool {
    numeric_op(op) && (leaf || !saw_non_number(s, pc))
}

/// Stage (c) inlining (`OXJS_IR_INLINE`, design-jsir.md §5.3, §14.24):
/// callees that call, allocate and throw, nested inlining, `new` of known
/// constructors, per-callee deopt memory; the default. Off with
/// `OXJS_IR_INLINE=0`: the leaf inlining of stages (a) and (b) (callees of
/// at most [`LEAF_MAX_INSNS`] instructions with value operations only, one
/// level; a deopt in inlined code turns inlining off for the function).
/// `OXJS_OPT_INLINE=0` turns all inlining off. Read on the JavaScript
/// thread only (each `InlineCall` records the mode it was chosen in).
pub(crate) fn stage_c() -> bool {
    if let Some(on) = STAGE_C_OVERRIDE.with(std::cell::Cell::get) {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_IR_INLINE").map_or(true, |v| v.trim() != "0"))
}

/// The callee size limit of leaf inlining ([`stage_c`] off).
pub(crate) const LEAF_MAX_INSNS: usize = 32;
/// The callee register limit of leaf inlining.
const LEAF_MAX_REGS: u32 = 16;

/// The rule for instruction `pc` of callee `s` (`soft`: no deopting field
/// operations).
pub(crate) fn rule(s: &Source, pc: usize, soft: bool, leaf: bool) -> Rule {
    let n = s.insns.len();
    let insn = s.insns[pc];
    match insn {
        Insn::LdaUndefined
        | Insn::LdaNull
        | Insn::LdaTrue
        | Insn::LdaFalse
        | Insn::LdaHole
        | Insn::LdaInt(_)
        | Insn::LdaFunc
        | Insn::LdaArg(_)
        | Insn::LdaArgc
        | Insn::LdaNewTarget
        | Insn::LdaThisArg
        | Insn::Ldar(_)
        | Insn::Star(_)
        | Insn::Mov { .. }
        | Insn::Nop
        | Insn::Return => Rule::Native,
        Insn::LdaConst(c) => match s.consts.get(c as usize) {
            Some(ConstKind::Number(_) | ConstKind::String) => Rule::Native,
            _ => Rule::Generic,
        },
        Insn::GetNamed { ic, .. } => match s.ic_kind(ic) {
            kind::OWN_DATA => Rule::Native,
            kind::PROTO_DATA if (1..=4).contains(&oxide_js_vm::ic::head_depth(s.ic_head(ic))) => {
                Rule::Native
            }
            kind::MISSING if !soft && s.proto_chain(ic).is_some() => Rule::Native,
            // A getter runs in the VM anyway (with the frames materialized):
            // such a site counts as an instruction run by the VM.
            k if !leaf && value_ops() && s.ic_addr(ic).is_some() && !accessor_kind(k) => {
                Rule::Native
            }
            _ => Rule::Generic,
        },
        Insn::SetNamed { ic, .. } if !soft && s.own_data_cases(ic).len() == 1 => Rule::Native,
        Insn::SetNamed { ic, .. }
            if !leaf && value_ops() && s.ic_addr(ic).is_some() && !accessor_kind(s.ic_kind(ic)) =>
        {
            Rule::Native
        }
        Insn::LdaGlobal { ic, .. }
            if matches!(
                s.ic_kind(ic),
                kind::GLOBAL_LEX | kind::GLOBAL_SHAPED | kind::GLOBAL_DICT
            ) =>
        {
            Rule::Native
        }
        Insn::Binary { op, .. } | Insn::BinaryReg { op, .. } => {
            if binary_native(s, pc, op, leaf) || (!leaf && is_eq(op) && value_ops()) {
                Rule::Native
            } else {
                Rule::Generic
            }
        }
        Insn::BinaryInt { op, .. } => {
            if binary_native(s, pc, op, leaf) {
                Rule::Native
            } else {
                Rule::Generic
            }
        }
        // Value operations of stage (c) (design-jsir.md §14.24): a fast
        // path, the VM in the materialized frames on a miss.
        Insn::GetKeyed { .. }
        | Insn::SetKeyed { .. }
        | Insn::LdaEnv { .. }
        | Insn::StaEnv { .. }
        | Insn::CreateClosure(_)
        | Insn::ThrowIfHole(_)
        | Insn::RequireObjectCoercible
        | Insn::InitFields { .. }
            if !leaf && value_ops() =>
        {
            Rule::Native
        }
        Insn::Unary(UnOp::Not) => Rule::Native,
        Insn::Unary(UnOp::Inc | UnOp::Dec | UnOp::Neg) if !saw_non_number(s, pc) => Rule::Native,
        Insn::Jump(t)
        | Insn::JumpIfTrue(t)
        | Insn::JumpIfFalse(t)
        | Insn::JumpIfNullish(t)
        | Insn::JumpIfNotNullish(t)
        | Insn::JumpIfUndefined(t)
        | Insn::JumpIfNotUndefined(t) => {
            // Forward only: no loops in inlined code.
            if (t as usize) <= pc || t as usize > n {
                Rule::Refuse("loop")
            } else {
                Rule::Native
            }
        }
        Insn::Call { .. } => Rule::Call,
        // A `new` of a constructor the snapshot proved: inlined as
        // `ConstructKnown` (design-jsir.md §14.24), else run by the VM.
        Insn::New { .. } if !leaf && value_ops() => Rule::Call,
        Insn::Throw => Rule::Throw,
        _ => {
            if !generic_ok(&insn) {
                return Rule::Refuse(insn_name(&insn));
            }
            let mut wr = Vec::new();
            crate::opt::writes(&insn, &mut wr);
            if !wr.is_empty()
                || crate::codegen::target(&insn).is_some()
                || !crate::opt::falls_through(&insn)
            {
                return Rule::Refuse(insn_name(&insn));
            }
            Rule::Generic
        }
    }
}

/// Instructions an inlined body may leave to the VM (in the materialized
/// frames): they depend on nothing of the frame but its registers,
/// arguments, `this`, function and the function's environment, which the
/// materialized frame has as a call's frame would.
fn generic_ok(insn: &Insn) -> bool {
    matches!(
        insn,
        Insn::LdaConst(_)
            | Insn::LdaGlobalThis
            | Insn::CreateUnmappedArguments
            | Insn::GetArgKeyed { .. }
            | Insn::CallApplyArgs { .. }
            | Insn::CreateRest(_)
            | Insn::LdaEnv { .. }
            | Insn::StaEnv { .. }
            | Insn::LdaGlobal { .. }
            | Insn::LdaGlobalOrUndef { .. }
            | Insn::StaGlobal { .. }
            | Insn::ThrowIfHole(_)
            | Insn::ThrowIfNotHole
            | Insn::ThrowConstAssign(_)
            | Insn::CreateClosure(_)
            | Insn::SetFunctionName { .. }
            | Insn::CreateObject { .. }
            | Insn::CreateArray
            | Insn::ArrayPush(_)
            | Insn::ArrayHole(_)
            | Insn::ArraySpread(_)
            | Insn::DefineOwn { .. }
            | Insn::DefineNamed { .. }
            | Insn::DefineMethod { .. }
            | Insn::SetProtoLiteral { .. }
            | Insn::CopyDataProperties { .. }
            | Insn::GetTemplateObject(_)
            | Insn::CreateRegExp(_)
            | Insn::GetNamed { .. }
            | Insn::GetKeyed { .. }
            | Insn::SetNamed { .. }
            | Insn::SetKeyed { .. }
            | Insn::DeleteKeyed { .. }
            | Insn::GetMethod { .. }
            | Insn::Call { .. }
            | Insn::CallSpread { .. }
            | Insn::New { .. }
            | Insn::NewSpread { .. }
            | Insn::Binary { .. }
            | Insn::BinaryReg { .. }
            | Insn::BinaryInt { .. }
            | Insn::Unary(_)
            | Insn::ThrowIfNotObject(_)
            | Insn::RequireObjectCoercible
    )
}

/// The instruction's name (statistics of refusals).
fn insn_name(insn: &Insn) -> &'static str {
    match insn {
        Insn::PushEnv(_) | Insn::PopEnv | Insn::CopyEnv | Insn::PushWith => "environment",
        Insn::CreateMappedArguments(_) => "mapped arguments",
        Insn::CallEval { .. }
        | Insn::LdaName { .. }
        | Insn::LdaNameOrUndef { .. }
        | Insn::StaName { .. } => "dynamic scope",
        Insn::JumpIfObject(_) | Insn::JumpIfNotHole(_) | Insn::JumpIfIntEq { .. } => "jump kind",
        // "instruction <variant>" (statistics), interned as `vm_kind` does.
        _ => vm_kind(insn)
            .replacen("vm ", "instruction ", 1)
            .leak_interned(),
    }
}

/// What [`classify`] found.
pub(crate) struct Class {
    /// Whether `this` must be an object (a sloppy callee reading `this`).
    pub(crate) this_object: bool,
}

/// Whether `code` can be inlined (`soft`: without deopting field
/// operations), or why not.
/// `construct`: for a `new` (class constructors of base classes qualify).
/// `accessor`: a getter or setter (design-jsir.md §14.26).
pub(crate) fn classify(
    code: &CodeBlock,
    src: &Source,
    soft: bool,
    construct: bool,
    accessor: bool,
) -> Result<Class, &'static str> {
    let insns = &code.insns;
    let n = insns.len();
    if n == 0 {
        return Err("empty");
    }
    let leaf = !stage_c();
    if n > if leaf {
        LEAF_MAX_INSNS
    } else {
        INLINE_MAX_INSNS
    } {
        return Err("size");
    }
    if code.num_regs > if leaf { LEAF_MAX_REGS } else { INLINE_MAX_REGS } {
        return Err("registers");
    }
    if code.is_async || code.is_generator {
        return Err("generator or async");
    }
    if code.lazy.is_some() || code.has_fields {
        return Err("lazy or fields");
    }
    if !code.handlers.is_empty() {
        return Err("handlers");
    }
    let kind_ok = if construct {
        matches!(code.kind, CodeKind::Normal | CodeKind::ClassConstructor) && code.is_constructor
    } else if accessor {
        matches!(
            code.kind,
            CodeKind::Normal | CodeKind::Method | CodeKind::Getter | CodeKind::Setter
        )
    } else {
        matches!(code.kind, CodeKind::Normal | CodeKind::Method)
    };
    if !kind_ok {
        return Err("kind");
    }
    let nr = code.num_regs as usize;
    let mut uses_this = false;
    for (pc, insn) in insns.iter().enumerate() {
        match rule(src, pc, soft, leaf) {
            Rule::Refuse(why) => return Err(why),
            Rule::Generic | Rule::Call | Rule::Throw if leaf => return Err("not a leaf"),
            _ => {}
        }
        if matches!(insn, Insn::LdaThisArg) {
            uses_this = true;
        }
    }
    // Every register read or written is one of the callee's.
    let (mut rd, mut wr) = (Vec::new(), Vec::new());
    for insn in insns {
        crate::opt::reads(insn, &mut rd);
        crate::opt::writes(insn, &mut wr);
        if rd.iter().chain(&wr).any(|&r| r as usize >= nr) {
            return Err("registers");
        }
    }
    Ok(Class {
        this_object: uses_this && !code.strict && !construct,
    })
}

/// The deopts in inlined code after which a callee is no longer inlined
/// (`OXJS_IR_INLINE_DEOPTS`, default 2; the first one turns its deopting
/// field operations off).
pub(crate) fn max_inline_deopts() -> u32 {
    static N: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("OXJS_IR_INLINE_DEOPTS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(2)
    })
}

/// The inlining budget in bytecode instructions (`OXJS_IR_INLINE_MAX`):
/// for a function of `root` instructions.
pub(crate) fn total_budget(root: usize) -> usize {
    static N: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    let fixed = *N.get_or_init(|| {
        std::env::var("OXJS_IR_INLINE_MAX")
            .ok()
            .and_then(|v| v.trim().parse().ok())
    });
    fixed.unwrap_or_else(|| (2 * root).clamp(INLINE_SMALL_ROOT, INLINE_TOTAL_MAX))
}

/// The inlining depth (`OXJS_IR_INLINE_DEPTH`, 1 to [`INLINE_MAX_DEPTH`]):
/// 1 inlines only the compiled function's own calls.
pub(crate) fn max_depth() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("OXJS_IR_INLINE_DEPTH")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(INLINE_MAX_DEPTH)
            .clamp(1, INLINE_MAX_DEPTH)
    })
}

/// Instructions run by the VM that may run (not [`cold`]) a callee tree
/// may have to be inlined (`OXJS_IR_INLINE_GENERIC`, default 0: each costs
/// a frame materialization when it runs, more than the call it saves).
pub(crate) fn max_generic() -> usize {
    if let Some(n) = GENERIC_OVERRIDE.with(std::cell::Cell::get) {
        return n;
    }
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("OXJS_IR_INLINE_GENERIC")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0)
    })
}

thread_local! {
    /// A test's choice of [`max_generic`] for its thread.
    pub(crate) static GENERIC_OVERRIDE: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

thread_local! {
    /// A test's choice of [`stage_c`] for its thread.
    pub(crate) static STAGE_C_OVERRIDE: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

/// Calls out of inlined code with lazy inlined frames (`OXJS_IR_LAZY`,
/// design-jsir.md §14.25): a call of an inlined callee that is not inlined
/// itself, whose site's frame template names one callee, pushes the
/// callee's frame from the template and enters it directly; the inlined
/// frames are described (`Virtuals`) instead of pushed. Such calls no
/// longer count as instructions run by the VM ([`max_generic`]).
pub(crate) fn lazy_frames() -> bool {
    if let Some(on) = LAZY_OVERRIDE.with(std::cell::Cell::get) {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_IR_LAZY").map_or(true, |v| v.trim() != "0"))
}

thread_local! {
    /// A test's choice of [`lazy_frames`] for its thread.
    pub(crate) static LAZY_OVERRIDE: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

/// Frame templates per call out of inlined code with lazy frames
/// (`OXJS_IR_LAZY_WAYS`, 0 to `rt::LAZY_WAYS`, default 4; design-jsir.md
/// §14.26): each such call keeps templates of its own, one per callee
/// (`rt::LazySites`), so a call whose callee varies no longer goes through
/// the VM whenever the callee changes, and calls whose site saw several
/// callees qualify too. 0: the inlined callee's own call site's template
/// (design-jsir.md §14.25), monomorphic sites only.
pub(crate) fn lazy_ways() -> usize {
    if let Some(n) = WAYS_OVERRIDE.with(std::cell::Cell::get) {
        return n;
    }
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("OXJS_IR_LAZY_WAYS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(crate::rt::LAZY_WAYS)
            .min(crate::rt::LAZY_WAYS)
    })
}

thread_local! {
    /// A test's choice of [`lazy_ways`] for its thread.
    pub(crate) static WAYS_OVERRIDE: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

/// Frame templates waited for (`OXJS_IR_TEMPLATE_RETRY`, default on; it
/// was off for a day while it hung JetStream 2.2's WSL subtest, a lazy
/// inlined frames bug it exposed, design-jsir.md §14.32.1;
/// design-jsir.md §14.32): a JSIR request whose function (or an inlined
/// callee) has call sites that ran without a template because their
/// callee had no compiled code yet waits for those templates (at most
/// [`template_wait_ms`]) instead of refusing the calls for "no template",
/// and a compilation that still refused such calls is redone once their
/// templates exist. 0: the request takes whatever templates exist then.
pub(crate) fn template_wait() -> bool {
    if let Some(on) = TEMPLATE_OVERRIDE.with(std::cell::Cell::get) {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_IR_TEMPLATE_RETRY").map_or(true, |v| v.trim() != "0"))
}

thread_local! {
    /// A test's choice of [`template_wait`] for its thread.
    pub(crate) static TEMPLATE_OVERRIDE: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

thread_local! {
    /// A test's choice of [`template_wait_ms`] for its thread.
    pub(crate) static TEMPLATE_WAIT_OVERRIDE: std::cell::Cell<Option<u64>> =
        const { std::cell::Cell::new(None) };
}

/// The longest a JSIR request waits for frame templates
/// (`OXJS_IR_TEMPLATE_WAIT_MS`, default 20; [`template_wait`]).
pub(crate) fn template_wait_ms() -> u64 {
    if let Some(n) = TEMPLATE_WAIT_OVERRIDE.with(std::cell::Cell::get) {
        return n;
    }
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("OXJS_IR_TEMPLATE_WAIT_MS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(20)
    })
}

/// Calls out of inlined code through `Function.prototype.call` forwarded
/// to the function called (`OXJS_IR_LAZY_CALL`, design-jsir.md §14.26):
/// `f.call(x, a)` pushes `f`'s frame from a template of its own instead of
/// going through the VM every time. Needs [`lazy_ways`].
pub(crate) fn lazy_call_through() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_IR_LAZY_CALL").map_or(true, |v| v.trim() != "0"))
}

/// Getters and setters inlined into inlined callees (`OXJS_IR_ACCESSOR_INLINE`,
/// design-jsir.md §14.26): a `GetNamed` / `SetNamed` whose site resolves to
/// a prototype accessor runs the accessor's body inline behind a guard on
/// the function the holder has (read at run time), with the call with
/// lazy frames as the fallback. Needs [`lazy_accessors`].
pub(crate) fn inline_accessors() -> bool {
    if let Some(on) = ACCESSOR_INLINE_OVERRIDE.with(std::cell::Cell::get) {
        return on && lazy_accessors();
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_IR_ACCESSOR_INLINE").map_or(true, |v| v.trim() != "0"))
        && lazy_accessors()
}

thread_local! {
    /// A test's choice of [`inline_accessors`] for its thread.
    pub(crate) static ACCESSOR_INLINE_OVERRIDE: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

/// Functions called through `apply` and `call` from inlined code inlined in
/// turn (`OXJS_IR_APPLY_INLINE`, design-jsir.md §14.26): the callees the
/// call's frame templates recorded (`rt::LazySites`), up to four behind
/// guards on the function, the call with lazy frames as the fallback.
/// Needs [`lazy_ways`].
pub(crate) fn inline_forwarded() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_IR_APPLY_INLINE").map_or(true, |v| v.trim() != "0"))
        && lazy_ways() > 0
}

/// Stores of inlined callees whose fast path misses run with lazy frames
/// (`OXJS_IR_LAZY_STORES`, design-jsir.md §14.26): the site's head if it
/// applies, else `[[Set]]` by name with the frames described
/// (`rt::h_accessor_lazy`), instead of materializing the frames for the VM
/// (a store transitioning receivers of several shapes missed every time).
/// Needs [`lazy_accessors`].
pub(crate) fn lazy_stores() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_IR_LAZY_STORES").map_or(true, |v| v.trim() != "0"))
        && lazy_accessors()
}

/// Exits of inlined code through one shared helper (`OXJS_IR_MAT_STUB`,
/// design-jsir.md §14.26): an exit stores the inlined frames' values into
/// a buffer and calls `rt::h_materialize` with a descriptor of the frames
/// (made by the lowering), instead of pushing each frame and writing each
/// register in its own code.
pub(crate) fn mat_stub() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_IR_MAT_STUB").map_or(true, |v| v.trim() != "0"))
}

/// A descriptor's identity: per level the code block's address, pc,
/// construct flag, argument count and slot.
type VirtualKey = Vec<(usize, usize, bool, u32, u32)>;

/// The virtual-frames descriptors of calls out of inlined code (design-
/// jsir.md §14.25), shared by the backend and the VM's stack walks
/// (`JitBackend::virtual_frames`). Ids start at 1; identical descriptors
/// share one. Kept for the backend's life (compiled code embeds the ids).
#[derive(Default)]
pub(crate) struct Virtuals {
    list: std::cell::RefCell<Vec<std::rc::Rc<[oxide_js_vm::jit::VirtualFrame]>>>,
    index: std::cell::RefCell<std::collections::HashMap<VirtualKey, u32>>,
}

impl Virtuals {
    /// The id of the descriptor with `levels` (outermost first).
    pub(crate) fn register(&self, levels: Vec<oxide_js_vm::jit::VirtualFrame>) -> u32 {
        let key: VirtualKey = levels
            .iter()
            .map(|l| {
                (
                    std::rc::Rc::as_ptr(&l.code) as usize,
                    l.pc,
                    l.construct,
                    l.argc,
                    l.at,
                )
            })
            .collect();
        if let Some(&id) = self.index.borrow().get(&key) {
            return id;
        }
        let mut list = self.list.borrow_mut();
        list.push(levels.into());
        let id = list.len() as u32;
        self.index.borrow_mut().insert(key, id);
        id
    }

    /// Descriptor `id`.
    pub(crate) fn get(&self, id: u32) -> Option<std::rc::Rc<[oxide_js_vm::jit::VirtualFrame]>> {
        let i = (id as usize).checked_sub(1)?;
        self.list.borrow().get(i).cloned()
    }

    /// Descriptors registered (statistics).
    pub(crate) fn len(&self) -> usize {
        self.list.borrow().len()
    }
}

/// Callees of a polymorphic call site larger than this are not inlined
/// (design-jsir.md §5.3: code growth multiplies).
pub(crate) const INLINE_POLY_MAX_INSNS: usize = 60;

/// Polymorphic inlining (`OXJS_IR_POLY`, design-jsir.md §5.3, §14.25): a
/// call site whose templates named two to [`crate::rt::POLY_TARGETS`]
/// callees inlines those that qualify, each behind its own guard on the
/// function's code, the call as a call when none matches.
pub(crate) fn poly() -> bool {
    if let Some(on) = POLY_OVERRIDE.with(std::cell::Cell::get) {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_IR_POLY").map_or(true, |v| v.trim() != "0"))
}

thread_local! {
    /// A test's choice of [`poly`] for its thread.
    pub(crate) static POLY_OVERRIDE: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

/// Accessor sites of inlined callees with lazy inlined frames
/// (`OXJS_IR_ACCESSORS`, design-jsir.md §14.25): a `GetNamed` / `SetNamed`
/// whose site holds a getter or setter runs it as a nested call with the
/// inlined frames described (`rt::h_accessor_lazy`) instead of
/// materializing them; such sites no longer keep a callee from being
/// inlined. Needs [`lazy_frames`].
pub(crate) fn lazy_accessors() -> bool {
    if let Some(on) = ACCESSORS_OVERRIDE.with(std::cell::Cell::get) {
        return on && lazy_frames();
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_IR_ACCESSORS").map_or(true, |v| v.trim() != "0"))
        && lazy_frames()
}

thread_local! {
    /// A test's choice of [`lazy_accessors`] for its thread.
    pub(crate) static ACCESSORS_OVERRIDE: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

/// `f.apply(x, arguments)` in inlined callees with lazy inlined frames
/// (`OXJS_IR_APPLY`, design-jsir.md §14.25): `CallApplyArgs` calls `f`
/// with the inlined frame's arguments (SSA values) and the frames
/// described, when the `apply` it loaded is `Function.prototype.apply`; no
/// arguments object, no materialized frames. Needs [`lazy_frames`].
pub(crate) fn lazy_apply() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_IR_APPLY").map_or(true, |v| v.trim() != "0"))
        && lazy_frames()
}

/// Inlined instructions a process may add before [`budget_ratio`] applies.
pub(crate) const BUDGET_SLACK: usize = 3000;

/// The process-wide inlining budget (`OXJS_IR_INLINE_RATIO`, percent; 0:
/// none; design-jsir.md §14.25): once the instructions inlined by JSIR
/// compilations exceed this share of the compiled functions' own (after
/// [`BUDGET_SLACK`]), further compilations get half the instruction budget
/// and neither polymorphic arms nor calls with lazy frames. It bounds the
/// compile time and code growth inlining causes on large programs, where
/// the functions compiled late are the less hot ones.
pub(crate) fn budget_ratio() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("OXJS_IR_INLINE_RATIO")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(150)
    })
}

/// Inlining-driven compilations a process may make before
/// [`driven_share`] applies.
pub(crate) const DRIVEN_SLACK: usize = 16;

/// The share of JSIR compilations (percent) that may be inlining-driven
/// (`OXJS_IR_INLINE_DRIVEN`; 0: no limit; design-jsir.md §14.25): a
/// function whose plan is useful only through its inlined calls is not
/// compiled once such compilations exceed this share (after
/// [`DRIVEN_SLACK`]). Default 25: on Angular-Complex-DOM a hundred of 250
/// compilations were inlining-driven, doubling compile time and code for
/// no gain.
pub(crate) fn driven_share() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("OXJS_IR_INLINE_DRIVEN")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(25)
    })
}
