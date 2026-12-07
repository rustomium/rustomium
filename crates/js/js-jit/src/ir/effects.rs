//! Static effect summaries of operations (design-jsir.md §3.2).
//!
//! Instructions in a block run in order; there are no effect edges. Each
//! operation has a summary: the abstract locations it reads and writes and
//! a few flags. Stage (a) runs no pass that moves instructions, so the
//! summaries are read by the verifier and the dump only; stage (b)'s facts
//! pass and LICM read them to decide what survives what.

use oxide_js_bytecode::code::Insn;

use super::graph::Op;

/// Abstract heap locations (a subset of §3.2's table: the ones stage (a)'s
/// operations touch).
pub(crate) mod loc {
    /// The frame's register slots, `Vm::acc`, the frame's environment.
    pub(crate) const FRAME: u16 = 1;
    /// Any object field, shape, elements, environment or global binding.
    pub(crate) const HEAP: u16 = 1 << 1;
    /// The VM's step budget (the context block).
    pub(crate) const BUDGET: u16 = 1 << 2;
}

/// Flags (design-jsir.md §3.2).
pub(crate) mod flag {
    /// May deoptimize eagerly.
    pub(crate) const DEOPT: u8 = 1;
    /// May throw (compiled code is left with `EXIT_THROW`).
    pub(crate) const THROW: u8 = 1 << 1;
    /// May allocate cells or grow buffers (not a safepoint).
    pub(crate) const ALLOC: u8 = 1 << 2;
    /// May run a collection or a primitive-table sweep.
    pub(crate) const SAFEPOINT: u8 = 1 << 3;
    /// May run arbitrary JavaScript.
    pub(crate) const RUNS_JS: u8 = 1 << 4;
}

/// What an operation reads, writes and may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Effects {
    pub(crate) reads: u16,
    pub(crate) writes: u16,
    pub(crate) flags: u8,
}

impl Effects {
    const PURE: Effects = Effects {
        reads: 0,
        writes: 0,
        flags: 0,
    };

    /// Everything: a call into the VM that may run JavaScript.
    const ALL: Effects = Effects {
        reads: u16::MAX,
        writes: u16::MAX,
        flags: flag::THROW | flag::ALLOC | flag::SAFEPOINT | flag::RUNS_JS,
    };
}

/// The summary of `op`; `insn` is the bytecode instruction of an
/// [`Op::Insn`] bridge.
pub(crate) fn of(op: Op, insn: Option<&Insn>) -> Effects {
    let deopt = Effects {
        flags: flag::DEOPT,
        ..Effects::PURE
    };
    match op {
        Op::FrameLoad(_) | Op::TruthyAcc => Effects {
            reads: loc::FRAME,
            ..Effects::PURE
        },
        Op::FrameStore(_) => Effects {
            writes: loc::FRAME,
            ..Effects::PURE
        },
        Op::Charge(_) => Effects {
            reads: loc::BUDGET,
            writes: loc::BUDGET,
            ..Effects::PURE
        },
        // A collection does not change shapes or fields; an interrupt
        // throws.
        Op::Safepoint(_) => Effects {
            reads: loc::BUDGET,
            writes: loc::BUDGET,
            flags: flag::SAFEPOINT | flag::ALLOC | flag::THROW,
        },
        Op::Insn(_) => match insn {
            Some(i) if crate::codegen::light(i) => Effects {
                reads: loc::FRAME | loc::HEAP,
                writes: loc::FRAME | loc::HEAP,
                flags: flag::ALLOC | flag::THROW,
            },
            _ => Effects::ALL,
        },
        // The built-ins' direct helpers allocate (a pushed element, a
        // primitive-table entry) but reach no safepoint.
        Op::ArrayPush { .. } => Effects {
            reads: loc::HEAP,
            writes: loc::HEAP,
            flags: flag::DEOPT | flag::ALLOC,
        },
        Op::FromCharCode { .. } => Effects {
            reads: loc::HEAP,
            writes: loc::FRAME,
            flags: flag::DEOPT | flag::ALLOC,
        },
        Op::StoreNamedOwnNum { .. } | Op::StoreDenseElement { .. } => Effects {
            reads: loc::HEAP | loc::FRAME,
            writes: loc::HEAP,
            flags: 0,
        },
        // The write barrier's helper allocates nothing and reaches no
        // safepoint.
        Op::StoreField { .. } => Effects {
            reads: loc::HEAP,
            writes: loc::HEAP,
            flags: flag::DEOPT,
        },
        Op::StoreFieldNum { .. } => Effects {
            reads: loc::HEAP,
            writes: loc::HEAP,
            flags: flag::DEOPT,
        },
        Op::LoadGlobalSite { .. } => Effects {
            reads: loc::HEAP | loc::FRAME,
            flags: flag::DEOPT,
            ..Effects::PURE
        },
        Op::ExecInlined { .. } | Op::CallLazy { .. } => Effects::ALL,
        Op::InlineGuard { .. } | Op::InlineGuardV { .. } | Op::IsBuiltin { .. } | Op::PoolWord(_) => Effects {
            reads: loc::HEAP | loc::FRAME,
            ..Effects::PURE
        },
        Op::LoadNamedSiteOrHole { .. } | Op::LoadNamedSoft { .. } | Op::AccessorFn { .. } => Effects {
            reads: loc::HEAP,
            ..Effects::PURE
        },
        Op::LoadDenseElement { .. } => Effects {
            reads: loc::HEAP | loc::FRAME,
            ..Effects::PURE
        },
        // Strings are compared by `h_strict_eq`, environment slots read by
        // `h_value_op`: neither reaches a safepoint.
        Op::EqWords { .. } | Op::LoadElementV { .. } | Op::EnvLoad { .. } | Op::NamedGetV { .. } | Op::NoFields => Effects {
            reads: loc::HEAP,
            ..Effects::PURE
        },
        Op::StoreElementV | Op::EnvStore { .. } => Effects {
            reads: loc::HEAP,
            writes: loc::HEAP,
            flags: 0,
        },
        // A cached transition changes a shape and may grow the slots.
        Op::NamedSetV { .. } => Effects {
            reads: loc::HEAP,
            writes: loc::HEAP,
            flags: flag::ALLOC,
        },
        // Allocation never collects (design-jsir.md §5.4).
        Op::ClosureV { .. } | Op::NewThis => Effects {
            reads: loc::HEAP,
            flags: flag::ALLOC,
            ..Effects::PURE
        },
        Op::TypedStore { .. } => Effects {
            reads: loc::HEAP | loc::FRAME,
            writes: loc::HEAP,
            flags: flag::DEOPT,
        },
        Op::TypedStoreAt { .. } => Effects {
            reads: loc::HEAP,
            writes: loc::HEAP,
            flags: flag::DEOPT,
        },
        Op::TypedView | Op::TypedLoadAt { .. } => Effects {
            reads: loc::HEAP,
            flags: flag::DEOPT,
            ..Effects::PURE
        },
        Op::TypedLength | Op::TypedKind => Effects {
            reads: loc::HEAP,
            ..Effects::PURE
        },
        Op::MathCall { .. }
        | Op::MathCallV { .. }
        | Op::TypedLoad { .. }
        | Op::CharCodeAt { .. }
        | Op::ArrayLength(_)
        | Op::StrLength(_)
        | Op::CheckShape { .. }
        | Op::LoadField { .. }
        | Op::LoadFieldPoly { .. } => Effects {
            reads: loc::HEAP | loc::FRAME,
            flags: flag::DEOPT,
            ..Effects::PURE
        },
        // `h_to_int32` and `h_fmod` reach no safepoint.
        _ if op.deopts() => deopt,
        _ => Effects::PURE,
    }
}

/// Whether `op` may run JavaScript (design-jsir.md §3.2's `RUNS_JS`): a
/// bridge (light ones included, to be safe), a call or anything else the
/// summary marks so. Only JavaScript can detach, resize or transfer an
/// `ArrayBuffer`, so a typed array's view ([`Op::TypedView`]) stays valid
/// between two such operations.
pub(crate) fn may_run_js(op: Op) -> bool {
    matches!(op, Op::Insn(_)) || of(op, None).flags & flag::RUNS_JS != 0
}

/// The flags of `e` as text (`OXJS_IR_DUMP`).
pub(crate) fn describe(e: Effects) -> String {
    let mut s = String::new();
    for (f, n) in [
        (flag::DEOPT, "deopt"),
        (flag::THROW, "throw"),
        (flag::ALLOC, "alloc"),
        (flag::SAFEPOINT, "safepoint"),
        (flag::RUNS_JS, "runs-js"),
    ] {
        if e.flags & f != 0 {
            if !s.is_empty() {
                s.push(',');
            }
            s.push_str(n);
        }
    }
    s
}
