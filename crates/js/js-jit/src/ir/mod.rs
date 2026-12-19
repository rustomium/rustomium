//! JSIR, the optimizing tier's JavaScript-aware SSA IR
//! (`docs/design-jsir.md`): built from bytecode and feedback, lowered to
//! Cranelift IR.
//!
//! The optimizing tier's only lowering since stage (a) (D-32: it replaced
//! opt1's). Which functions are compiled and what is speculated still come
//! from opt1's analysis ([`analysis`]); every instruction without a rule is
//! an [`graph::Op::Insn`] bridge to the baseline's emitter.
//!
//! Knobs (read once per process):
//!
//! * a function JSIR refuses keeps its baseline code (`OXJS_JIT_STATS`
//!   lists the refusals);
//! * `OXJS_IR_VERIFY=1`: the IR verifier also in release builds (it always
//!   runs in debug builds);
//! * `OXJS_IR_DUMP=<name>`: print the graph and the Cranelift IR of the
//!   functions of that name (`#<insns>` selects by size), compiled
//!   synchronously;
//! * `OXJS_IR_PASSES=<list>`: only these passes after building
//!   ([`passes`]);
//! * `OXJS_IR_OSR=all`: every loop header an entry ([`all_osr_entries`]);
//! * `OXJS_IR_INLINE=0`: leaf inlining instead of stage (c) inlining (the
//!   default, `crate::inline`; with `OXJS_IR_INLINE_DEPTH`,
//!   `OXJS_IR_INLINE_MAX`, `OXJS_IR_INLINE_GENERIC`, `OXJS_IR_INLINE_COLD`,
//!   `OXJS_IR_INLINE_DEOPTS`, `OXJS_IR_INLINE_OPS`), `OXJS_IR_MAX_INSTS`
//!   ([`max_ir_insts`]);
//! * `OXJS_IR_TAGGED_PHIS=0`, `OXJS_IR_PHI_REPS=0`, `OXJS_IR_HOMES=0`,
//!   `OXJS_IR_RANGES=0`, `OXJS_IR_GVN=0`: see [`tagged_phis`], [`phi_reps`],
//!   [`home_elision`], [`ranges`], [`passes::gvn`];
//! * measurement: `OXJS_IR_SRCLOC=op` (Cranelift source locations name
//!   the JSIR operation, `lower::op_class`), `OXJS_IR_COUNT=1|values`
//!   (executed instructions per operation class, [`count`]);
//! * test modes: `OXJS_IR_ROOT_CHECK=1` ([`root_check`]),
//!   `OXJS_IR_DEOPT=all|after-calls` with `OXJS_IR_DEOPT_AT=<n>`
//!   ([`deopt_mode`]).

pub(crate) mod analysis;
pub(crate) mod build;
pub(crate) mod count;
pub(crate) mod effects;
pub(crate) mod graph;
pub(crate) mod lower;
pub(crate) mod passes;
pub(crate) mod reps;
pub(crate) mod state;
pub(crate) mod text;
pub(crate) mod types;
pub(crate) mod verify;

pub(crate) use graph::StoreSite;

use cranelift_codegen::ir::Function;
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use cranelift_frontend::FunctionBuilderContext;

use self::analysis::Plan;
use crate::codegen::{Data, Source};
use crate::rt::Helpers;

/// The phases of a JSIR compilation timed for `OXJS_JIT_STATS`
/// (design-jsir.md §8.2's per-pass fields).
pub(crate) const PHASES: [&str; 12] = [
    "build",
    "reps",
    "phis",
    "licm",
    "facts",
    "roots",
    "verify",
    "lower",
    "clif-verify",
    "ranges",
    "gvn",
    "budget",
];

/// Nanoseconds spent in each of [`PHASES`] by this process's JSIR
/// compilations (all threads), counted while `OXJS_JIT_STATS` is on.
pub(crate) static PHASE_NS: [std::sync::atomic::AtomicU64; 12] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 12];

/// Runs `f` as phase `i` of [`PHASES`] (timed with `OXJS_JIT_STATS`).
pub(crate) fn timed<T>(i: usize, f: impl FnOnce() -> T) -> T {
    if !crate::stats_enabled() {
        return f();
    }
    let t = std::time::Instant::now();
    let r = f();
    PHASE_NS[i].fetch_add(
        t.elapsed().as_nanos() as u64,
        std::sync::atomic::Ordering::Relaxed,
    );
    r
}

/// The per-phase totals as a statistics line's text.
pub(crate) fn phase_summary() -> String {
    let mut s = String::new();
    for (i, n) in PHASES.iter().enumerate() {
        let us = PHASE_NS[i].load(std::sync::atomic::Ordering::Relaxed) / 1000;
        if !s.is_empty() {
            s.push_str(", ");
        }
        s.push_str(&format!("{n} {us}"));
    }
    s
}

/// The Cranelift settings JSIR code is compiled with (`OXJS_IR_BACKEND`,
/// design-multitier.md §5.1, measurement step 1b).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Backend {
    /// `opt`: `opt_level = speed` (the e-graph pass) and the backtracking
    /// register allocator.
    Opt,
    /// `fast`: `opt_level = none` (no e-graph pass) and regalloc2's
    /// single-pass allocator.
    Fast,
    /// `none`: `opt_level = none` with the default allocator
    /// (`OXJS_JIT_REGALLOC`). It compiles about 30 % faster than `opt` with
    /// code of the same speed on object code (design-multitier.md §10), but
    /// numeric loops lose up to a fifth.
    None,
    /// `auto` (the default): `opt` for the functions where the e-graph
    /// pays (see [`analysis::Plan::prefers_opt`]), `none` for the others.
    Auto,
}

/// The JSIR backend named by `OXJS_IR_BACKEND=auto|opt|fast|none`
/// (default `auto`).
pub(crate) fn backend() -> Backend {
    static B: std::sync::OnceLock<Backend> = std::sync::OnceLock::new();
    *B.get_or_init(|| {
        match std::env::var("OXJS_IR_BACKEND")
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref()
        {
            Ok("fast") => Backend::Fast,
            Ok("opt") => Backend::Opt,
            Ok("none") => Backend::None,
            _ => Backend::Auto,
        }
    })
}

/// Whether a JSIR compilation of `plan` uses Cranelift's optimization
/// passes (the `opt` backend) under [`backend`]. `deopts`: the function's
/// earlier JSIR code was invalidated that many times; under `auto`, from
/// the [`deopt_none_after`]-th invalidation on the function is recompiled
/// with `none` (design-multitier.md §13: functions that keep deopting tend
/// to deopt again, and `opt` costs about 40 % more worker time; numeric
/// kernels often deopt once early and keep `opt` for that recompilation).
pub(crate) fn wants_opt(plan: &analysis::Plan, code: &crate::codegen::Source, deopts: u32) -> bool {
    match backend() {
        Backend::Opt => true,
        Backend::Fast | Backend::None => false,
        Backend::Auto => deopts < deopt_none_after() && plan.prefers_opt(code),
    }
}

/// `OXJS_IR_DEOPT_NONE_AFTER=<n>` (default [`DEOPT_NONE_AFTER`]; 0: never):
/// under `auto`, recompilations after `n` or more invalidations use `none`
/// (see [`wants_opt`]).
fn deopt_none_after() -> u32 {
    static N: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        match std::env::var("OXJS_IR_DEOPT_NONE_AFTER")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(DEOPT_NONE_AFTER)
        {
            0 => u32::MAX,
            n => n,
        }
    })
}

/// See [`deopt_none_after`].
const DEOPT_NONE_AFTER: u32 = 2;

/// The parameters of `auto`'s rule ([`analysis::Plan::prefers_opt`]):
/// functions of at most `small` bytecode instructions, and functions whose
/// loops have at least `min` unboxed arithmetic instructions making at
/// least one in `ratio` of the loops' weight, compile with `opt`.
/// `OXJS_IR_AUTO=<small>,<min>,<ratio>` overrides them.
pub(crate) fn auto_params() -> (usize, usize, usize) {
    static P: std::sync::OnceLock<(usize, usize, usize)> = std::sync::OnceLock::new();
    *P.get_or_init(|| {
        let mut p = [AUTO_SMALL, AUTO_LOOP_MIN, AUTO_LOOP_RATIO];
        if let Ok(v) = std::env::var("OXJS_IR_AUTO") {
            for (x, s) in p.iter_mut().zip(v.split(',')) {
                if let Ok(n) = s.trim().parse() {
                    *x = n;
                }
            }
        }
        (p[0], p[1], p[2])
    })
}

/// See [`auto_params`].
const AUTO_SMALL: usize = 0;
const AUTO_LOOP_MIN: usize = 4;
const AUTO_LOOP_RATIO: usize = 3;

/// `OXJS_IR_PROFILE=mid` (design-multitier.md §4, approximated for the
/// measurement step): no inlining, no escape analysis, no range analysis
/// (stage (e) off) and a single LICM / facts round. Default `full`.
pub(crate) fn mid_profile() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("OXJS_IR_PROFILE").is_ok_and(|v| v.trim().eq_ignore_ascii_case("mid"))
    })
}

pub(crate) fn env_flag(name: &str) -> Option<bool> {
    std::env::var(name).ok().map(|v| {
        !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "off" | "false" | "no"
        )
    })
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
/// `func`. `Err`: refused (the function keeps its baseline code).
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
    // The size budget is in IR instructions after inlining (design-jsir.md
    // §8): a graph over it is built again without the inlined calls, and
    // refused if it is still over.
    let objects = data.obj.is_some();
    let mut g = timed(0, || build::build(code, plan, objects, true))?;
    if g.insts.len() > max_ir_insts() && plan.inline.iter().any(Option::is_some) {
        INLINE_OVER_BUDGET.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        g = timed(0, || build::build(code, plan, objects, false))?;
    }
    if g.insts.len() > max_ir_insts() {
        return Err(format!("IR budget ({} instructions)", g.insts.len()));
    }
    if phi_reps() {
        let entry_ok = |r: u32| !plan.entry_failed.get(r as usize).copied().unwrap_or(true);
        let n = timed(1, || reps::select(&mut g, &entry_ok));
        if let Some(name) = dump {
            eprintln!("; oxide-js-jsir: {name}: {n} parameters unboxed by phi selection");
        }
    }
    g.lazy_states = data.deps != 0 || matches!(deopt_mode(), Some((DeoptMode::AfterCalls, _)));
    let summary = passes::run(&mut g);
    g.roots = timed(5, || passes::roots::compute(&g, &code.insns));
    if let Some(name) = dump {
        eprintln!(
            "; oxide-js-jsir: {name}: {summary}; roots: {} slots, {} safepoints",
            g.roots.slots,
            g.roots.at.len() + g.roots.at_term.len()
        );
    }
    if let Some(name) = dump {
        eprintln!("; oxide-js-jsir: {name} (graph)\n{}", text::write(&g, code));
    }
    if verify_enabled() {
        timed(6, || {
            verify::verify(&g)?;
            passes::roots::check(&g, &code.insns, &g.roots)
        })
        .map_err(|e| format!("verifier: {e}"))?;
    }
    timed(7, || {
        lower::lower(&g, func, fctx, code, data, helpers, cc, config)
    });
    if verify_enabled() {
        // Cranelift's own verifier (on in debug builds' compilations, off in
        // release ones): invalid CLIF is a refusal here rather than a panic
        // in register allocation.
        let flags = cranelift_codegen::settings::Flags::new(cranelift_codegen::settings::builder());
        if let Err(e) = timed(8, || cranelift_codegen::verify_function(func, &flags)) {
            let mut m = format!("cranelift verifier: {e}");
            m.truncate(400);
            return Err(m);
        }
    }
    Ok(g.size())
}

/// The IR size budget of one compilation, in instructions after inlining
/// (`OXJS_IR_MAX_INSTS`, design-jsir.md §8.2's `IR_MAX_INSTS`).
pub(crate) fn max_ir_insts() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("OXJS_IR_MAX_INSTS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(60_000)
    })
}

/// Compilations built again without their inlined calls (over the IR
/// budget with them), for `OXJS_JIT_STATS`.
pub(crate) static INLINE_OVER_BUDGET: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// `OXJS_IR_OSR=all`: every loop header is an entry of the compiled code
/// (stage (a)); by default only the loop whose back-edge asked for the
/// compilation is (design-jsir.md §7.3).
pub(crate) fn all_osr_entries() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("OXJS_IR_OSR").is_ok_and(|v| v.trim().eq_ignore_ascii_case("all"))
    })
}

/// Whether tagged registers are SSA values across joins
/// (`OXJS_IR_TAGGED_PHIS=0`: they are reloaded from their home slot in each
/// block instead).
pub(crate) fn tagged_phis() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env_flag("OXJS_IR_TAGGED_PHIS").unwrap_or(true))
}

/// Home-slot store elision (design-jsir.md §6.2, stage (b)): a tagged
/// register's value is stored to its frame slot only where the slot is read
/// (bridges, native operations that read registers from the frame) or at
/// the exits that need it, not at every write. `OXJS_IR_HOMES=0` (and
/// `OXJS_IR_TAGGED_PHIS=0`, whose per-block reloads read the slots) stores
/// at every write as stage (a) did.
pub(crate) fn home_elision() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| tagged_phis() && env_flag("OXJS_IR_HOMES").unwrap_or(true))
}

/// Stage (e) (design-jsir.md §5.5, §5.6, §14.29): typed-array views,
/// range analysis, overflow-check removal and bounds-check elimination and
/// hoisting ([`passes::ranges`], [`passes::bounds`]). `OXJS_IR_RANGES=0`
/// turns all of it off: the builder emits the typed-array operations of
/// stage (d) and the passes do not run.
pub(crate) fn ranges() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env_flag("OXJS_IR_RANGES").unwrap_or(true) && !mid_profile())
}

/// Typed-array elements read in machine code by inlined callees' keyed
/// loads whose site saw a typed array (`OXJS_IR_INLINE_TYPED=0`: the
/// frame-free helper per load, design-jsir.md §14.28, §14.32).
pub(crate) fn inline_typed_loads() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| env_flag("OXJS_IR_INLINE_TYPED").unwrap_or(true))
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
