//! Inlining of small monomorphic callees in optimized code (see
//! `docs/design-optjit.md` §15 and `codegen::inline`).
//!
//! A `Call` whose site always called the same bytecode function (the
//! site's frame template, captured by the baseline's call path) is inlined
//! when the callee is a small straight-line function of instructions the
//! inline lowering knows: register moves, constants, arguments, `this`,
//! own / prototype data property loads, own data property stores, global
//! loads, arithmetic and comparisons on Numbers, forward jumps and
//! `Return`. The callee's registers are either *aliases* of the call's
//! values (`this`, the function, an argument: a register written once, in
//! the prologue, from `LdaThisArg` / `LdaFunc` / `LdaArg`) read straight
//! from the caller's registers, or *raw* registers in a stack slot of the
//! caller's machine frame (raw values: they own nothing, and the inlined
//! body reaches no safepoint, so primitive table entries they refer to
//! stay alive). The accumulator is the VM's.
//!
//! Every check of the inlined body that fails *bails out*: the callee's
//! frame is pushed as the call would have pushed it, the registers are
//! written into it and the interpreter continues the callee at the
//! instruction whose check failed (nothing of it ran yet); the caller's
//! optimized code then continues after the call as after any call. The
//! failure is recorded and the caller is recompiled without inlining that
//! call. Stack traces, `arguments`, `f.caller` and exceptions only ever
//! see real frames: the inlined body never calls into the VM.

use oxide_js_bytecode::code::{BinOp, CodeBlock, CodeKind, Insn, UnOp};
use oxide_js_vm::ic::kind;

use crate::codegen::{ConstKind, Source};

/// Callees larger than this are not inlined.
pub(crate) const INLINE_MAX_INSNS: usize = 32;
/// Callees with more registers than this are not inlined.
const INLINE_MAX_REGS: u32 = 16;

/// What a callee register is in the inlined body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InlReg {
    /// In the stack slot, at this index.
    Raw(u32),
    /// The call's `this`.
    This,
    /// The callee (the call's function value).
    Func,
    /// The call's argument `i` (`i < argc`).
    Arg(u32),
}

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
    pub(crate) regs: Vec<InlReg>,
    /// Raw registers (the stack slot's size in values).
    pub(crate) raw: u32,
    /// The alias table for the bail-out helper (`(register, what)` pairs,
    /// see `Vm::jit_push_inlined`), kept alive by the backend.
    pub(crate) aliases: (usize, u32),
}

impl std::fmt::Debug for InlineCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "inline({} insns, regs {:?})",
            self.src.insns.len(),
            self.regs
        )
    }
}

fn numeric_op(op: BinOp) -> bool {
    !matches!(
        op,
        BinOp::InstanceOf | BinOp::In | BinOp::Exp | BinOp::Rem | BinOp::UShr
    )
}

/// The register classes of `code` (called with `argc` arguments) if it
/// can be inlined.
pub(crate) fn classify(code: &CodeBlock, argc: u32) -> Option<(Vec<InlReg>, bool)> {
    let insns = &code.insns;
    let n = insns.len();
    if n == 0
        || n > INLINE_MAX_INSNS
        || code.num_regs > INLINE_MAX_REGS
        || code.is_async
        || code.is_generator
        || code.lazy.is_some()
        || code.has_fields
        || !code.handlers.is_empty()
        || !matches!(code.kind, CodeKind::Normal | CodeKind::Method)
    {
        return None;
    }
    let src = Source::new(code);
    let nr = code.num_regs as usize;
    // Jump targets and the end of the prologue (the first branch).
    let mut target = vec![false; n + 1];
    let mut first_branch = n;
    let mut uses_this = false;
    for (pc, insn) in insns.iter().enumerate() {
        let ok = match *insn {
            Insn::LdaUndefined
            | Insn::LdaNull
            | Insn::LdaTrue
            | Insn::LdaFalse
            | Insn::LdaInt(_)
            | Insn::LdaFunc
            | Insn::LdaArg(_)
            | Insn::Ldar(_)
            | Insn::Star(_)
            | Insn::Mov { .. }
            | Insn::Return => true,
            Insn::LdaThisArg => {
                uses_this = true;
                true
            }
            Insn::LdaConst(c) => matches!(
                src.consts.get(c as usize),
                Some(ConstKind::Number(_) | ConstKind::String)
            ),
            Insn::GetNamed { ic, .. } => match src.ic_kind(ic) {
                kind::OWN_DATA => true,
                kind::PROTO_DATA => (1..=4).contains(&oxide_js_vm::ic::head_depth(src.ic_head(ic))),
                _ => false,
            },
            Insn::SetNamed { ic, .. } => src.ic_kind(ic) == kind::OWN_DATA,
            Insn::LdaGlobal { ic, .. } => matches!(
                src.ic_kind(ic),
                kind::GLOBAL_LEX | kind::GLOBAL_SHAPED | kind::GLOBAL_DICT
            ),
            Insn::Binary { op, .. } | Insn::BinaryReg { op, .. } | Insn::BinaryInt { op, .. } => {
                numeric_op(op)
            }
            Insn::Unary(op) => matches!(op, UnOp::Inc | UnOp::Dec | UnOp::Neg | UnOp::Not),
            Insn::Jump(t)
            | Insn::JumpIfTrue(t)
            | Insn::JumpIfFalse(t)
            | Insn::JumpIfNullish(t)
            | Insn::JumpIfNotNullish(t)
            | Insn::JumpIfUndefined(t)
            | Insn::JumpIfNotUndefined(t) => {
                // Forward only: no loops in inlined code.
                if (t as usize) <= pc || t as usize > n {
                    return None;
                }
                target[t as usize] = true;
                first_branch = first_branch.min(pc);
                true
            }
            _ => false,
        };
        if !ok {
            return None;
        }
    }
    // Registers: aliases are written once, in the prologue, right after
    // the load of the value they alias, and read only after that.
    let mut defs = vec![0u32; nr];
    let mut alias: Vec<Option<(usize, InlReg)>> = vec![None; nr];
    let mut first_read = vec![usize::MAX; nr];
    let mut rd = Vec::new();
    for (pc, insn) in insns.iter().enumerate() {
        crate::opt::reads(insn, &mut rd);
        for &r in &rd {
            let r = r as usize;
            if r >= nr {
                return None;
            }
            first_read[r] = first_read[r].min(pc);
        }
        let w = match *insn {
            Insn::Star(r) | Insn::Mov { dst: r, .. } => r as usize,
            _ => continue,
        };
        if w >= nr {
            return None;
        }
        defs[w] += 1;
        if let Insn::Star(_) = insn
            && pc > 0
            && pc < first_branch
            && !target[pc]
        {
            alias[w] = match insns[pc - 1] {
                Insn::LdaThisArg => Some((pc, InlReg::This)),
                Insn::LdaFunc => Some((pc, InlReg::Func)),
                Insn::LdaArg(i) if i < argc => Some((pc, InlReg::Arg(i))),
                _ => None,
            };
        }
    }
    let mut raw = 0;
    let regs = (0..nr)
        .map(|r| match alias[r] {
            Some((pc, a)) if defs[r] == 1 && first_read[r] > pc => a,
            _ => {
                raw += 1;
                InlReg::Raw(raw - 1)
            }
        })
        .collect();
    Some((regs, uses_this && !code.strict))
}

/// The alias table of `regs` for the bail-out helper.
pub(crate) fn alias_table(regs: &[InlReg]) -> Box<[u32]> {
    let mut v = Vec::new();
    for (r, c) in regs.iter().enumerate() {
        let what = match *c {
            InlReg::Raw(_) => continue,
            InlReg::This => 0,
            InlReg::Func => 1,
            InlReg::Arg(i) => 2 + i,
        };
        v.extend([r as u32, what]);
    }
    v.into_boxed_slice()
}
