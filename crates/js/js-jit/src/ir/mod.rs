//! JSIR, the optimizing tier's JavaScript-aware SSA IR
//! (`docs/design-jsir.md`): built from bytecode and feedback, lowered to
//! Cranelift IR.
//!
//! Stage (a) (this code) is parity with opt1: the same functions, the same
//! speculation (opt1's analysis decides it), every instruction without a
//! rule an [`graph::Op::Insn`] bridge to the baseline's emitter. It runs
//! instead of opt1's lowering with `OXJS_JSIR=1`; off by default.
//!
//! Knobs (read once per process):
//!
//! * `OXJS_JSIR=1`: JSIR compiles what the optimizing tier compiles; a
//!   function it refuses is compiled by opt1;
//! * `OXJS_IR_FALLBACK=0`: no fallback to opt1 (the function stays in the
//!   baseline, so refusals show in test runs);
//! * `OXJS_IR_VERIFY=1`: the IR verifier also in release builds (it always
//!   runs in debug builds);
//! * `OXJS_IR_DUMP=<name>`: print the graph and the Cranelift IR of the
//!   functions of that name (`#<insns>` selects by size), compiled
//!   synchronously.

pub(crate) mod analysis;
pub(crate) mod build;
pub(crate) mod effects;
pub(crate) mod graph;
pub(crate) mod lower;
pub(crate) mod reps;
pub(crate) mod state;
pub(crate) mod text;
pub(crate) mod types;
pub(crate) mod verify;

use cranelift_codegen::ir::Function;
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use cranelift_frontend::FunctionBuilderContext;

use self::analysis::Plan;
use crate::codegen::{Data, Source};
use crate::rt::Helpers;

fn env_flag(name: &str) -> Option<bool> {
    std::env::var(name).ok().map(|v| {
        !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "off" | "false" | "no"
        )
    })
}

/// `OXJS_JSIR=1`: the optimizing tier compiles with JSIR.
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env_flag("OXJS_JSIR").unwrap_or(false))
}

/// Whether a function JSIR refuses is compiled by opt1 (`OXJS_IR_FALLBACK`).
pub(crate) fn fallback() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env_flag("OXJS_IR_FALLBACK").unwrap_or(true))
}

/// Whether the IR verifier runs (`OXJS_IR_VERIFY`, always in debug builds).
pub(crate) fn verify_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env_flag("OXJS_IR_VERIFY").unwrap_or(cfg!(debug_assertions)))
}

/// Whether to dump the functions named `name` of `insns` instructions
/// (`OXJS_IR_DUMP=<name>` or `#<insns>`).
pub(crate) fn dump_requested(name: &str, insns: usize) -> bool {
    static NAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    NAME.get_or_init(|| std::env::var("OXJS_IR_DUMP").ok())
        .as_deref()
        .is_some_and(|n| n == name || n == format!("#{insns}"))
}

/// Builds `code` as JSIR with opt1's `plan`, verifies it and lowers it into
/// `func`. `Err`: refused (nothing was emitted; the caller may use opt1).
/// With `dump`, prints the graph (with that title).
#[allow(clippy::too_many_arguments)]
pub(crate) fn translate(
    func: &mut Function,
    fctx: &mut FunctionBuilderContext,
    code: &Source,
    data: Data,
    helpers: &Helpers,
    cc: CallConv,
    config: TargetFrontendConfig,
    plan: &Plan,
    dump: Option<&str>,
) -> Result<usize, String> {
    if !code.compilable() {
        return Err("not compilable".into());
    }
    let mut g = build::build(code, plan, data.obj.is_some())?;
    if phi_reps() {
        let entry_ok = |r: u32| !plan.entry_failed.get(r as usize).copied().unwrap_or(true);
        let n = reps::select(&mut g, &entry_ok);
        if let Some(name) = dump {
            eprintln!("; oxide-js-jsir: {name}: {n} parameters unboxed by phi selection");
        }
    }
    if let Some(name) = dump {
        eprintln!("; oxide-js-jsir: {name} (graph)\n{}", text::write(&g, code));
    }
    if verify_enabled() {
        verify::verify(&g).map_err(|e| format!("verifier: {e}"))?;
    }
    lower::lower(&g, func, fctx, code, data, helpers, cc, config);
    if verify_enabled() {
        // Cranelift's own verifier (on in debug builds' compilations, off in
        // release ones): invalid CLIF is a refusal here rather than a panic
        // in register allocation.
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = cranelift_codegen::verify_function(func, &flags) {
            let mut m = format!("cranelift verifier: {e}");
            m.truncate(400);
            return Err(m);
        }
    }
    Ok(g.size())
}

/// Whether tagged registers are SSA values across joins
/// (`OXJS_IR_TAGGED_PHIS=0`: they are reloaded from their home slot in each
/// block instead).
pub(crate) fn tagged_phis() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env_flag("OXJS_IR_TAGGED_PHIS").unwrap_or(true))
}

/// Whether phi representations are selected per value (`reps`;
/// `OXJS_IR_PHI_REPS=0`: the plan's per-register ones only).
pub(crate) fn phi_reps() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env_flag("OXJS_IR_PHI_REPS").unwrap_or(true))
}

/// `OXJS_IR_ROOT_CHECK=1` (design-jsir.md §9.4): the VM runs in GC stress
/// mode (a collection at every safepoint) and JSIR code checks, after every
/// safepoint (back-edge budget checks and bridges), every tagged value it
/// still holds in a machine register (`rt::h_check_root`).
pub(crate) fn root_check() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env_flag("OXJS_IR_ROOT_CHECK").unwrap_or(false))
}

/// The deopt-everywhere test mode (design-jsir.md §9.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeoptMode {
    /// Every check takes its exit at every `n`-th check executed.
    All,
    /// Every bridge (a call into the VM) leaves after its instruction at
    /// every `n`-th bridge executed.
    AfterCalls,
}

/// `OXJS_IR_DEOPT=all|after-calls` with `OXJS_IR_DEOPT_AT=<n>` (default
/// 97): forced exits, which record no deopt reason and keep the code.
pub(crate) fn deopt_mode() -> Option<(DeoptMode, i64)> {
    static MODE: std::sync::OnceLock<Option<(DeoptMode, i64)>> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        let m = match std::env::var("OXJS_IR_DEOPT").ok()?.trim() {
            "all" => DeoptMode::All,
            "after-calls" => DeoptMode::AfterCalls,
            _ => return None,
        };
        let n = std::env::var("OXJS_IR_DEOPT_AT")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .filter(|&n: &i64| n > 0)
            .unwrap_or(97);
        Some((m, n))
    })
}
