//! Inlining of small monomorphic callees in optimized code (see
//! `docs/design-optjit.md` §15 and design-jsir.md §5.3; JSIR builds the
//! callee's body into the caller's graph, `ir::build`).
//!
//! A `Call` whose site always called the same bytecode function (the
//! site's frame template, captured by the baseline's call path) is inlined
//! when the callee is a small loop-free function of instructions JSIR's
//! inline builder knows: register moves, constants, arguments, `this`,
//! own / prototype data property loads, own data property stores, global
//! loads, arithmetic and comparisons on Numbers, forward jumps and
//! `Return`. A failed check of the inlined body leaves through an inlined
//! frame state: the callee's frame is pushed as the call would have
//! pushed it and the interpreter continues the callee there.

use oxide_js_bytecode::code::{BinOp, CodeBlock, CodeKind, Insn, UnOp};
use oxide_js_vm::ic::kind;

use crate::codegen::{ConstKind, Source};

/// Callees larger than this are not inlined.
pub(crate) const INLINE_MAX_INSNS: usize = 32;
/// Callees with more registers than this are not inlined.
const INLINE_MAX_REGS: u32 = 16;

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
}

impl std::fmt::Debug for InlineCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "inline({} insns, this object {})",
            self.src.insns.len(),
            self.this_object
        )
    }
}

fn numeric_op(op: BinOp) -> bool {
    !matches!(
        op,
        BinOp::InstanceOf | BinOp::In | BinOp::Exp | BinOp::Rem | BinOp::UShr
    )
}

/// Whether `code` can be inlined: `Some(this_object)` (whether `this` must
/// be an object: a sloppy callee reading `this`).
pub(crate) fn classify(code: &CodeBlock) -> Option<bool> {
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
    let mut target = vec![false; n + 1];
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
                true
            }
            _ => false,
        };
        if !ok {
            return None;
        }
    }
    // Every register read or written is one of the callee's.
    let (mut rd, mut wr) = (Vec::new(), Vec::new());
    for insn in insns {
        crate::opt::reads(insn, &mut rd);
        crate::opt::writes(insn, &mut wr);
        if rd.iter().chain(&wr).any(|&r| r as usize >= nr) {
            return None;
        }
    }
    Some(uses_this && !code.strict)
}
