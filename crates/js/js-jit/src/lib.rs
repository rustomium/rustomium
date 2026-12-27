//! oxide-js: Cranelift baseline JIT (decision D-07).
//!
//! A [`Jit`] implements the VM's [`JitBackend`] hook: install it with
//! [`install`] (or [`Vm::set_jit`]) and the interpreter compiles hot code
//! blocks (after a number of calls plus loop iterations) to machine code
//! and runs them there. The design is a *baseline* tier:
//!
//! * **1:1 translation.** Each bytecode instruction becomes a few Cranelift
//!   blocks (the `codegen` module has the details). Compiled code keeps the
//!   interpreter's frame layout: registers and arguments stay in the VM's
//!   value stack and the accumulator in the VM, so the garbage collector
//!   sees every value and leaving compiled code at any instruction is
//!   trivial.
//! * **Inline fast paths, VM fallback.** Register moves, constants, Number
//!   arithmetic and comparisons (fused with the following conditional
//!   jump), equality of any two values, `typeof`, truthiness, int32 bitwise
//!   operators and jumps run inline. Every other instruction, and every
//!   failed type guard, calls back into the VM to execute that one
//!   instruction with the interpreter's semantics.
//! * **Objects in place.** The VM describes where objects live in its GC
//!   heap ([`oxide_js_vm::jit::JitLayout`]); [`install`] checks that
//!   description against a live object. Compiled code then runs the
//!   common inline-cache cases in machine code: monomorphic own and
//!   prototype data properties (shape guards on the receiver and each
//!   prototype level against the instruction's site), global variables
//!   (lexical bindings, the global object's slots and dictionary entries,
//!   guarded by the site's realm, shape or dictionary epoch), closure
//!   variables (environment chain walk), dense elements and typed array
//!   elements; small helpers read polymorphic sites and Array `length` the
//!   same way; only misses enter the VM, which refills the sites.
//! * **Calls.** A `Call` between compiled functions stays in machine code:
//!   the call site keeps a template of the callee's frame record, and
//!   compiled code guards the callee (same code and realm), pushes the
//!   frame from the template, calls the callee's compiled entry directly
//!   and pops the frame when it returns (the `codegen::calls` module).
//!   Other calls, and other instructions that push a frame (`new`, a
//!   getter or setter) whose code is compiled, run the callee's compiled
//!   code directly too, through the VM's frame push (nested on the native
//!   stack, with the caller's context block); a callee's `Return` hands
//!   the result back without leaving compiled code.
//!   Everything unusual falls back to the interpreter, whose loop does not
//!   recurse: an uncompiled callee, native stack use past 512 KiB (or a
//!   quarter of the VM's stack limit), a callee that leaves compiled code,
//!   a throw. The interpreter then performs the frame change or the
//!   unwinding and re-enters compiled code (of the callee, the caller or
//!   the handler) at the right pc.
//! * **Background compilation.** With [`Jit::set_background`] (what
//!   [`install`] does for a non-zero threshold), a hot code block is
//!   copied into a `Send` snapshot and translated and compiled on worker
//!   threads shared by the process (the `worker` module); the interpreter
//!   keeps running it until [`JitBackend::ready`] says the machine code is
//!   installed. Calls from compiled code to code that is not compiled run
//!   in a nested interpreter loop, so the caller stays compiled.
//! * **Safepoints and steps.** Compiled code charges the step budget for
//!   every instruction it runs (once per straight-line run), the budget is
//!   shared by all compiled activations, and when it runs out at a loop
//!   back-edge or a call compiled code calls the VM's safepoint (garbage
//!   collection, interrupts such as the browser's slow-script stop, the
//!   step limit).
//!
//! All `unsafe` code of the engine's JIT is in one private module (`rt`):
//! the entry trampoline, the helpers compiled code calls, and freeing the
//! executable memory. The VM crate stays free of `unsafe`; besides the JIT,
//! this crate holds the engine's other `unsafe` code: WebAssembly guard
//! memories (`wasm`) and shared memory ([`shared_memory`]).
//!
//! Supported targets: x86-64 and AArch64 (where Cranelift has native
//! backends); elsewhere [`Jit::new`] returns `None` and the interpreter is
//! used.

#![deny(unsafe_code)]

mod codegen;
mod inline;
mod ir;
mod jitmap;
// opt1 reads its analysis from JSIR's module (`ir::analysis`) until it is deleted.
use ir::analysis as opt;
mod rt;
mod shared_mem;
mod tpl;
#[cfg(feature = "wasm")]
pub mod wasm;
mod worker;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::isa::{CallConv, OwnedTargetIsa};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::FunctionBuilderContext;
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Module};
use oxide_js_bytecode::code::CodeBlock;
use oxide_js_vm::Vm;
pub use oxide_js_vm::jit::{DEFAULT_THRESHOLD, JitBackend};
pub use shared_mem::shared_memory;

/// See [`set_idle_hook`].
static IDLE_HOOK: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Sets what a background compile thread calls when it has freed its
/// buffers and is about to sleep. An allocator that returns a thread's free
/// memory to the OS only while that thread allocates or frees needs to be
/// told then. The first hook set stays.
pub fn set_idle_hook(hook: fn()) {
    let _ = IDLE_HOOK.set(hook);
}

/// The code generator of a [`Jit`] and its calling convention.
struct Module_ {
    module: JITModule,
    call_conv: CallConv,
}

/// The next backend id (0 and `u32::MAX` are reserved).
static NEXT_ID: AtomicU32 = AtomicU32::new(1);

/// Dependency records, boxed: compiled code holds their addresses.
#[allow(clippy::vec_box)]
type DepRecords = RefCell<Vec<Box<rt::Deps>>>;

/// A Cranelift baseline JIT for one VM.
///
/// It owns the executable memory of everything it compiled; the memory is
/// released when the JIT (that is, the VM holding it) is dropped.
pub struct Jit {
    id: u32,
    inner: RefCell<Option<Inner>>,
    /// The dependency records of optimized code on stable shapes
    /// (design-jsir.md §7.4), kept as long as the JIT (compiled code holds
    /// their addresses).
    deps: DepRecords,
    /// Activations of [`rt::run`] on the stack: replaced optimized code is
    /// freed only when none is (see `Inner::sweep`).
    pub(crate) running: std::cell::Cell<u32>,
    /// The virtual-frames descriptors of calls out of inlined code
    /// (design-jsir.md §14.25), shared with `Inner`.
    virtuals: Rc<inline::Virtuals>,
    /// Whether the template baseline is on (`tpl::State::on`, kept here
    /// for [`JitBackend::tier_up_threshold`], which the interpreter calls
    /// often).
    tpl_on: std::cell::Cell<bool>,
    /// The frame templates of getters ([`rt::getter_sites`]).
    getters: Box<[rt::CallSite]>,
    /// The frame templates call sites of many callees share
    /// ([`rt::callee_sites`]), made when the first site needs them.
    callees: std::cell::OnceCell<Box<[rt::CallSite]>>,
}

struct Inner {
    /// The JIT's id (`OXJS_JIT_MAP` lines).
    jit_id: u32,
    /// The code generator and executable memory, created by the first
    /// compilation (most runtimes never compile anything); `Err` if that
    /// failed (the process may not run generated code).
    module: Option<Result<Module_, ()>>,
    ctx: cranelift_codegen::Context,
    fctx: FunctionBuilderContext,
    helpers: rt::Helpers,
    /// Entry points of the compiled functions (null while a function is
    /// being compiled in the background, or if that failed).
    funcs: Vec<*const u8>,
    /// Module ids of the functions (to define background results).
    ids: Vec<FuncId>,
    /// Compile in the background (see [`Jit::set_background`]).
    background: bool,
    /// Functions submitted to the background compiler and not back yet.
    pending: usize,
    /// Functions whose background compilation failed.
    failed: Vec<bool>,
    /// Results of background compilations.
    done_tx: mpsc::Sender<worker::Done>,
    done_rx: mpsc::Receiver<worker::Done>,
    /// How compiled code reads objects in place (see [`rt::probe`]).
    layout: Option<Box<rt::ObjLayout>>,
    /// Constant pools of the compiled functions (compiled code embeds
    /// their addresses).
    pools: Vec<Box<[oxide_js_vm::value::RawValue]>>,
    /// Call sites of the compiled functions (likewise).
    calls: Vec<Box<[rt::CallSite]>>,
    /// Instructions compiled so far (statistics).
    insns: usize,
    /// Per-function statistics, kept with `OXJS_JIT_STATS=1` (printed to
    /// stderr when the JIT is dropped).
    stats: Option<Vec<FuncStats>>,
    /// The optimizing tier's state per function (see `rt::OptSlot`);
    /// compiled code embeds their addresses.
    #[allow(clippy::vec_box)] // stable addresses: compiled code embeds them
    slots: Vec<Box<rt::OptSlot>>,
    /// The optimizing tier's tier-up threshold (`None`: tier off).
    opt_threshold: Option<u32>,
    /// Instructions per unit of that threshold (`opt::size_threshold`).
    opt_size_step: usize,
    /// Optimized compilations so far.
    opt_compiles: usize,
    /// Calls inlined by the optimized compilations so far.
    opt_inlined: usize,
    /// Bytecode instructions of the functions JSIR compilations inlined into
    /// so far, and the instructions they inlined (`inline::budget_ratio`).
    inline_root: usize,
    inline_spent: usize,
    /// Compilations whose inlining the ratio budget restricted (statistics).
    inline_throttled: usize,
    /// Tier-up attempts deferred for frame templates (design-jsir.md
    /// §14.32; statistics).
    template_polls: usize,
    /// Functions whose compilation is to be redone for templates that
    /// arrived (design-jsir.md §14.32), and the redos so far.
    template_due: Vec<u32>,
    template_redone: usize,
    /// JSIR compilations useful only through their inlined calls, and those
    /// refused by `inline::driven_share`.
    inline_driven: usize,
    inline_driven_refused: usize,
    /// Optimized compilations in the background: baseline function index
    /// -> module id and entry points.
    /// The name and size of the function go with it for statistics.
    /// The background optimized compilations by function: module id,
    /// entry points, statistics, the address of their [`rt::Deps`] (0:
    /// none).
    opt_pending: std::collections::HashMap<u32, OptPending>,
    /// Cleared when the JIT is dropped: its queued jobs are skipped
    /// (`worker::queue_policy`).
    alive: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// When `cancel_unwanted` last looked at `opt_pending`.
    scanned: std::time::Instant,
    /// Code blocks of inlined callees (optimized code embeds the addresses
    /// of their inline-cache sites).
    inlined: Vec<Rc<CodeBlock>>,
    /// Call sites made for `New` instructions that optimized code runs
    /// inline (`ConstructKnown`, design-jsir.md §14.24), by function index
    /// and pc: their operands, for materialized construct frames
    /// (optimized code embeds their addresses; kept for the backend's
    /// life).
    new_sites: RefCell<std::collections::HashMap<(u32, u32), Box<rt::CallSite>>>,
    /// The frame templates of calls out of inlined code with lazy frames
    /// (design-jsir.md §14.26, `inline::lazy_ways`), by the inlined
    /// callee's function index and pc (shared by every compilation that
    /// inlines the callee; kept for the backend's life).
    lazy_sites: RefCell<std::collections::HashMap<(u32, u32), Box<rt::LazySites>>>,
    /// The WebAssembly functions optimized code calls directly
    /// (`ir::Op::CallWasm`), by the callee's word (optimized code embeds
    /// their addresses; kept for the backend's life).
    #[cfg(feature = "wasm")]
    wasm_direct: RefCell<std::collections::HashMap<u64, Box<wasm::jscall::WasmDirect>>>,
    /// The constructor (handle bits) of the `new` whose callee
    /// `Inner::inline_code` inlines next (`Inner::inline_new` sets it, the
    /// callee takes it): its receivers' methods are the likely targets of
    /// `this.m.apply(this, arguments)` (design-jsir.md §14.26).
    ctor_hint: std::cell::Cell<Option<u64>>,
    /// The materialization descriptors of installed JSIR code (design-
    /// jsir.md §14.26; compiled code embeds their addresses).
    mat_descs: rt::MatDescs,
    /// JSIR compilations: compiled, and refused with their reasons
    /// (statistics).
    jsir: JsirStats,
    /// Where baseline compilation time goes (`OXJS_JIT_STATS`).
    phases: Phases,
    /// When each baseline function was submitted to the background
    /// compiler (statistics: how long the interpreter waits for it).
    submitted: Vec<Option<std::time::Instant>>,
    /// Executable memory counters (shared with the module's provider).
    mem: std::sync::Arc<rt::CodeMemStats>,
    /// The module's executable memory, if it is our arena (see
    /// `rt::code_memory`): replaced optimized code is freed through it.
    arena: Option<rt::ArenaHandle>,
    /// Installed optimized code: function index, entry, bytes. Code whose
    /// slot no longer holds its entry is freed by `sweep`.
    opt_code: Vec<(u32, *const u8, usize)>,
    /// [`opt_retired_count`] when `sweep` last scanned `opt_code`.
    swept: u64,
    /// Whether `install_stubs` ran.
    stubs_tried: bool,
    /// The virtual-frames descriptors (shared with [`Jit`]).
    virtuals: Rc<inline::Virtuals>,
    /// The template baseline (`tpl`, design-template-baseline.md S2).
    tpl: tpl::State,
}

/// Baseline compilation time by phase (`OXJS_JIT_STATS`, design-template-
/// baseline.md §11 S0): the JavaScript thread's part (copying the code
/// block, the constant pool, the call sites, declaring the function), the
/// worker's part (translation to Cranelift IR, Cranelift's compilation)
/// and the installation (copying into executable memory, finalizing).
#[derive(Default)]
struct Phases {
    source: std::time::Duration,
    pool: std::time::Duration,
    calls: std::time::Duration,
    declare: std::time::Duration,
    translate: std::time::Duration,
    compile: std::time::Duration,
    /// `define_function_bytes` of baseline results.
    define: std::time::Duration,
    /// `finalize_definitions` calls, their time and the functions
    /// (baseline and optimized) they made executable.
    finalize: std::time::Duration,
    finalizes: usize,
    finalized: usize,
    /// Submission-to-install latency of background baseline compilations.
    wait: std::time::Duration,
    wait_max: std::time::Duration,
    waited: usize,
    /// Baseline functions and instructions these times cover.
    funcs: usize,
    insns: usize,
}

impl Phases {
    fn print(&self, mem: &rt::CodeMemStats) {
        if self.funcs == 0 {
            return;
        }
        let per = |d: std::time::Duration| d.as_secs_f64() * 1e6 / self.insns.max(1) as f64;
        stats_line(&format!(
            "oxjs-jit-stats: baseline phases (us per insn, {} functions, {} insns): source {:.2}, pool {:.2}, call sites {:.2}, declare {:.2}, translate {:.2}, cranelift {:.2}, define {:.2}, finalize {:.2}",
            self.funcs,
            self.insns,
            per(self.source),
            per(self.pool),
            per(self.calls),
            per(self.declare),
            per(self.translate),
            per(self.compile),
            per(self.define),
            per(self.finalize),
        ));
        stats_line(&format!(
            "oxjs-jit-stats: install: {} finalizes for {} functions, {:.1} us per finalize; waiting for background code: {} functions, mean {:.2} ms, max {:.2} ms",
            self.finalizes,
            self.finalized,
            self.finalize.as_secs_f64() * 1e6 / self.finalizes.max(1) as f64,
            self.waited,
            self.wait.as_secs_f64() * 1e3 / self.waited.max(1) as f64,
            self.wait_max.as_secs_f64() * 1e3,
        ));
        stats_line(&format!("oxjs-jit-stats: code memory: {}", mem.summary()));
    }
}

/// What JSIR did so far (`OXJS_JIT_STATS`).
#[derive(Default)]
struct JsirStats {
    compiled: usize,
    /// IR instructions of the compiled functions.
    ir: usize,
    /// Bytecode instructions of the compiled functions.
    insns: usize,
    refused: usize,
    /// Refusal reasons (truncated) and how often.
    reasons: std::collections::HashMap<String, usize>,
}

impl JsirStats {
    /// Records the outcome of compiling `name` (`insns` instructions).
    fn record(&mut self, outcome: &worker::JsirOutcome, name: &str, insns: usize) {
        match outcome {
            Ok(n) => {
                self.compiled += 1;
                self.ir += n;
                self.insns += insns;
            }
            Err(e) => {
                self.refused += 1;
                let mut key: String = e.chars().take(80).collect();
                if let Some(i) = key.find(" at ") {
                    key.truncate(i);
                }
                *self.reasons.entry(key).or_default() += 1;
                if stats_enabled() {
                    stats_line(&format!(
                        "oxjs-jit-stats: jsir refused {name} ({insns} insns): {e}"
                    ));
                }
            }
        }
    }

    fn print(&self) {
        if self.compiled + self.refused == 0 {
            return;
        }
        stats_line(&format!(
            "oxjs-jit-stats: jsir {} compiled ({} insns, {} IR instructions), {} refused",
            self.compiled, self.insns, self.ir, self.refused
        ));
        stats_line(&format!(
            "oxjs-jit-stats: jsir phases (process, us): {}",
            ir::phase_summary()
        ));
        let ld = |a: &std::sync::atomic::AtomicU64| a.load(std::sync::atomic::Ordering::Relaxed);
        stats_line(&format!(
            "oxjs-jit-stats: jsir inlining (process): {} instructions run by the VM in inlined frames ({}), {} inlined frames pushed, {} compilations over the IR budget with their inlined calls; {} calls with lazy inlined frames ({} finished by the VM, {} through the VM), {} accessors with lazy frames",
            ld(&rt::EXEC_INLINED),
            rt::exec_kinds(),
            ld(&rt::FRAMES_MATERIALIZED),
            ld(&ir::INLINE_OVER_BUDGET),
            ld(&rt::LAZY_CALLS),
            ld(&rt::LAZY_FINISHED),
            ld(&rt::LAZY_SLOW),
            ld(&rt::LAZY_ACCESSORS)
        ));
        stats_line(&format!(
            "oxjs-jit-stats: jsir escape (process): {} allocations sunk, {} escaped, {} slow paths deopt, {} objects materialized",
            ld(&ir::passes::escape::SUNK),
            ld(&ir::passes::escape::ESCAPED),
            ld(&ir::passes::escape::ARMS),
            ld(&rt::MATERIALIZED)
        ));
        let mut r: Vec<_> = self.reasons.iter().collect();
        r.sort_by_key(|(_, n)| std::cmp::Reverse(**n));
        for (k, n) in r.iter().take(10) {
            stats_line(&format!("oxjs-jit-stats:   jsir refused {n}x: {k}"));
        }
    }
}

thread_local! {
    /// Deoptimizations on this thread (statistics).
    pub(crate) static OPT_DEOPTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Optimized entries taken out of their slots on this thread, by any
    /// JIT (see [`opt_retired`]): `Inner::sweep` scans its installed code
    /// only when this moved since its last scan.
    static OPT_RETIRED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Notes that an optimized entry left its slot (invalidated, dropped for a
/// recompilation or replaced): the next `Inner::sweep` looks for code to
/// free. Every write that takes an entry out of an `OptSlot` calls it.
pub(crate) fn opt_retired() {
    OPT_RETIRED.with(|c| c.set(c.get().wrapping_add(1)));
}

/// The value of [`OPT_RETIRED`] on this thread.
fn opt_retired_count() -> u64 {
    OPT_RETIRED.with(std::cell::Cell::get)
}

/// A function's name and instruction count (statistics).
type NameAndSize = (String, usize);

/// A background optimized compilation (`Inner::opt_pending`): module id,
/// entry points, statistics, the address of its [`rt::Deps`] (0: none),
/// and what the queue policy needs (design-jsir.md §14.27).
struct OptPending {
    id: FuncId,
    entries: Vec<bool>,
    info: Option<NameAndSize>,
    deps: usize,
    ticket: std::sync::Arc<worker::Ticket>,
    /// The function's code block: a request whose block is gone is
    /// cancelled.
    code: std::rc::Weak<CodeBlock>,
    /// When it was submitted.
    requested: std::time::Instant,
    /// When the function last asked for its code (`requested` at first).
    asked: std::time::Instant,
    /// The realm of the frame that asked: a request from a realm the host
    /// detached since is cancelled.
    realm: u32,
    /// Why it was cancelled (statistics), if it was.
    cancelled: Option<&'static str>,
}

/// `OXJS_IR_QUEUE_COLD_MS` (design-jsir.md §14.27, default 100; 0: never):
/// a queued optimized compilation whose function did not ask for its code
/// within this many milliseconds (fewer than `OPT_POLL` baseline calls and
/// loop iterations since the request or its previous asking) is
/// cancelled; the function asks again if it gets hot again.
fn queue_cold_ms() -> u64 {
    static V: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("OXJS_IR_QUEUE_COLD_MS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(100)
    })
}

/// What `OXJS_JIT_STATS=1` records about one compiled function.
struct FuncStats {
    name: String,
    insns: usize,
    /// Compiled without optimization passes ([`LARGE_FUNCTION`]).
    fast: bool,
    time: std::time::Duration,
    /// Machine code bytes.
    bytes: usize,
    /// Cranelift IR instructions of the translation.
    clif: usize,
}

/// Whether to print the IR and machine code of a function compiled under
/// this name (`OXJS_JIT_DUMP=<name>`, with `OXJS_JIT_SYNC=1`: background
/// compilations are not dumped).
fn dump_requested(name: &str) -> bool {
    static NAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    NAME.get_or_init(|| std::env::var("OXJS_JIT_DUMP").ok())
        .as_deref()
        .is_some_and(|n| n == name)
}

/// `OXJS_OPT_INLINE=0`: the optimizing tier inlines no calls.
/// Whether optimized code may assume stable shapes (design-jsir.md §7.4;
/// `OXJS_IR_STABLE=0`: never, every prototype-chain level is checked).
fn stable_shapes_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_IR_STABLE").map_or(true, |v| v.trim() != "0"))
}

/// The shapes of the prototype-chain objects of `src`'s named loads that
/// can be marked stable (the object has the shape the site recorded and no
/// transition leaves the shape): JSIR omits their checks.
fn stable_candidates(src: &codegen::Source, vm: &Vm) -> Vec<u32> {
    let mut out = Vec::new();
    for insn in &src.insns {
        let oxide_js_bytecode::code::Insn::GetNamed { ic, .. } = *insn else {
            continue;
        };
        for (obj, shape) in src.proto_chain(ic).unwrap_or_default() {
            if !out.contains(&shape) && vm.jit_mark_stable(obj, shape) {
                out.push(shape);
            }
        }
    }
    out
}

/// Whether JSIR's own-data field operations accept any shape of the
/// layouts their sites saw (design-jsir.md §14.17; `OXJS_IR_LAYOUT=0`: the
/// shapes only).
fn layout_checks_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_IR_LAYOUT").map_or(true, |v| v.trim() != "0"))
}

/// The layouts of the shapes `src`'s own-data sites hold (shape, layout).
fn layout_candidates(src: &codegen::Source, vm: &Vm) -> Vec<(u32, u32)> {
    use oxide_js_bytecode::code::Insn;
    let mut out: Vec<(u32, u32)> = Vec::new();
    for insn in &src.insns {
        let (Insn::GetNamed { ic, .. } | Insn::SetNamed { ic, .. }) = *insn else {
            continue;
        };
        for (s, _) in src.own_data_cases(ic) {
            if !out.iter().any(|c| c.0 == s)
                && let Some(l) = vm.jit_shape_layout(s)
            {
                out.push((s, l));
            }
        }
    }
    out
}

/// Adds the stable shapes inlined callees assume (their prototype-chain
/// loads, marked when the calls were chosen) to `out`: the compiled code
/// depends on them.
fn inline_stable(c: &inline::InlineCall, out: &mut Vec<u32>) {
    for &s in &c.src.stable {
        if !out.contains(&s) {
            out.push(s);
        }
    }
    for n in &c.nested {
        inline_stable(&n.2, out);
    }
}

/// Why calls were not inlined, for `OXJS_JIT_STATS`.
#[derive(Default)]
struct InlineRefusals {
    counts: Vec<(&'static str, usize)>,
}

impl InlineRefusals {
    fn add(&mut self, why: &'static str) {
        match self.counts.iter_mut().find(|c| c.0 == why) {
            Some(c) => c.1 += 1,
            None => self.counts.push((why, 1)),
        }
    }

    fn describe(&self) -> String {
        self.counts
            .iter()
            .map(|(w, n)| format!("{w} {n}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn inline_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("OXJS_OPT_INLINE").map_or(true, |v| v != "0") && !ir::mid_profile()
    })
}

/// `OXJS_OPT_DUMP=<name>`: dump the optimizing tier's plan, IR and machine
/// code of functions with this name.
fn opt_dump_requested(name: &str) -> bool {
    static NAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    NAME.get_or_init(|| std::env::var("OXJS_OPT_DUMP").ok())
        .as_deref()
        .is_some_and(|n| n == name)
}

/// The optimizing tier's threshold from the environment: `OXJS_OPT=0`
/// turns it off, `OXJS_OPT_THRESHOLD=<n>` sets it (default
/// [`DEFAULT_OPT_THRESHOLD`]).
pub fn opt_threshold_from_env() -> Option<u32> {
    let off = std::env::var("OXJS_OPT").is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        )
    });
    if off {
        return None;
    }
    Some(
        std::env::var("OXJS_OPT_THRESHOLD")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(DEFAULT_OPT_THRESHOLD),
    )
}

/// Tier-up counter while an optimized compilation runs in the
/// background (how often the baseline asks whether it finished).
const OPT_POLL: i64 = 200;

/// Baseline calls plus loop iterations before a function is optimized.
pub const DEFAULT_OPT_THRESHOLD: u32 = 1000;

/// Recompilations of one function for another OSR entry (see
/// `Jit::tier_up`).
const MAX_OSR_RECOMPILES: u32 = 4;

/// Compilations redone for frame templates (design-jsir.md §14.32): at
/// most this percentage of the JSIR compilations, past the first
/// [`TEMPLATE_REDO_SLACK`].
const TEMPLATE_REDO_SHARE: usize = 25;
const TEMPLATE_REDO_SLACK: usize = 4;

/// Code blocks of at least this many instructions get a baseline
/// compilation without optimization passes (`OXJS_JIT_LARGE=<n>`, default
/// [`LARGE_FUNCTION`]).
fn large_function() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("OXJS_JIT_LARGE")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(LARGE_FUNCTION)
    })
}

/// `OXJS_JIT_STATS=1`: statistics on stderr; `OXJS_JIT_STATS=<file>`:
/// appended to that file instead (`{pid}` in the name is replaced by the
/// process id), plus one line per compilation as it finishes and one per
/// installation of background code (for processes whose stderr is not
/// kept, such as the bench's web view, and that may exit without dropping
/// their VMs).
pub(crate) fn stats_enabled() -> bool {
    stats_target().is_some()
}

/// Where statistics go: `None` (off), `Some(None)` (stderr) or the file.
fn stats_target() -> Option<&'static Option<std::sync::Mutex<std::fs::File>>> {
    static TARGET: std::sync::OnceLock<Option<Option<std::sync::Mutex<std::fs::File>>>> =
        std::sync::OnceLock::new();
    TARGET
        .get_or_init(|| {
            let v = std::env::var_os("OXJS_JIT_STATS")?;
            if v == "0" || v.is_empty() {
                return None;
            }
            if v == "1" {
                return Some(None);
            }
            let f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(stats_path(&v.to_string_lossy()))
                .ok()?;
            Some(Some(std::sync::Mutex::new(f)))
        })
        .as_ref()
}

/// The statistics file name for `OXJS_JIT_STATS=<v>`: `{pid}` becomes the
/// process id (one file per renderer process).
fn stats_path(v: &str) -> String {
    v.replace("{pid}", &std::process::id().to_string())
}

/// Milliseconds since the Unix epoch (time stamps of statistics lines,
/// comparable across threads and with `performance.timeOrigin`).
fn unix_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

/// Logs the installation of background baseline code to a statistics file
/// (`oxjs-jit-install`, tab-separated: Unix time in ms, bytecode
/// instructions, translation µs, compilation µs including translation,
/// submission-to-install µs).
fn stats_installed(
    insns: usize,
    translate: std::time::Duration,
    time: std::time::Duration,
    wait: std::time::Duration,
) {
    if matches!(stats_target(), Some(Some(_))) {
        stats_line(&format!(
            "oxjs-jit-install\t{}\t{insns}\t{}\t{}\t{}",
            unix_ms(),
            translate.as_micros(),
            time.as_micros(),
            wait.as_micros()
        ));
    }
}

/// Writes a statistics line (see [`stats_enabled`]).
pub(crate) fn stats_line(line: &str) {
    use std::io::Write as _;
    match stats_target() {
        Some(Some(f)) => {
            if let Ok(mut f) = f.lock() {
                let _ = writeln!(f, "{line}");
            }
        }
        Some(None) => eprintln!("{line}"),
        None => {}
    }
}

/// Logs one finished compilation to a statistics file (not to stderr:
/// one line per function would drown it): tier (`base`, `base-fast`,
/// `jsir`), bytecode instructions, microseconds, machine code bytes (0:
/// failed), Cranelift IR instructions of the translation (0: not
/// recorded) and the function's name, tab-separated; JSIR lines end with
/// the Cranelift backend (`opt` or `none`, see [`ir::wants_opt`]).
/// A deopt reason as text for `OXJS_JIT_STATS`: `entry`, `inline:<insn>`,
/// `hoisted:<insn>`, `packed:<insn>`, `dense:<insn>`, `sink:<insn>` or the
/// variant of the instruction at its pc.
fn deopt_kind(code: &CodeBlock, r: u32) -> String {
    use opt::{REASON_DENSE, REASON_ENTRY, REASON_HOISTED, REASON_INLINE, REASON_PACKED};
    if r & REASON_ENTRY != 0 {
        return "entry".into();
    }
    let pc = (r & 0xff_ffff) as usize;
    let name = code.insns.get(pc).map_or_else(
        || "?".to_string(),
        |i| {
            let d = format!("{i:?}");
            d.split([' ', '{', '(']).next().unwrap_or("?").to_string()
        },
    );
    if r & opt::REASON_SINK != 0 {
        format!("sink:{name}")
    } else if r & REASON_INLINE != 0 && r & opt::REASON_WASM != 0 {
        format!("wasm:{name}")
    } else if r & REASON_INLINE != 0 {
        format!("inline:{name}")
    } else if r & REASON_HOISTED != 0 && r & REASON_PACKED != 0 {
        format!("packed:{name}")
    } else if r & REASON_HOISTED != 0 {
        format!("hoisted:{name}")
    } else if r & REASON_DENSE != 0 {
        format!("dense:{name}")
    } else if let (Some(oxide_js_bytecode::code::Insn::Star(_)), Some(prev)) = (
        code.insns.get(pc),
        pc.checked_sub(1).and_then(|p| code.insns.get(p)),
    ) {
        // The value's origin says what the Number guard met.
        let d = format!("{prev:?}");
        format!("Star<{}", d.split([' ', '{', '(']).next().unwrap_or("?"))
    } else {
        name
    }
}

fn stats_compiled(
    tier: &str,
    insns: usize,
    time: std::time::Duration,
    bytes: usize,
    clif: usize,
    name: &str,
) {
    if matches!(stats_target(), Some(Some(_))) {
        stats_line(&format!(
            "oxjs-jit-compile\t{tier}\t{insns}\t{}\t{bytes}\t{clif}\t{name}",
            time.as_micros()
        ));
    }
}

impl std::fmt::Debug for Jit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.inner.borrow();
        f.debug_struct("Jit")
            .field("id", &self.id)
            .field("functions", &inner.as_ref().map_or(0, |i| i.funcs.len()))
            .finish()
    }
}

/// Statistics of a [`Jit`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitStats {
    /// Code blocks compiled.
    pub functions: usize,
    /// Bytecode instructions compiled.
    pub instructions: usize,
    /// Code blocks whose machine code is installed (fewer than
    /// `functions` while background compilations are outstanding or if
    /// some failed).
    pub ready: usize,
}

/// Code blocks with at least this many instructions are compiled without
/// Cranelift's optimization passes (`opt_level = "none"`): all of them.
/// Translation is about 30–60 Cranelift instructions per bytecode
/// instruction, and every instruction is an entry point (the interpreter
/// can resume compiled code anywhere), so the e-graph pass finds little
/// to improve in a baseline translation while costing a sixth of the
/// compile time (React-Stockcharts-SVG: 2.9 s of compiler-thread time for
/// 10 iterations, 2.45 s without it). Small numeric loops once gained a
/// few percent from it; they now reach the optimizing tier. Overridden by
/// `OXJS_JIT_LARGE=<n>` (e.g. 256 for the earlier behaviour).
pub const LARGE_FUNCTION: usize = 0;

/// The register allocator named by `OXJS_JIT_REGALLOC` (`backtracking`,
/// the default, or `single_pass`), if set to one of them.
fn regalloc_override() -> Option<&'static str> {
    match std::env::var("OXJS_JIT_REGALLOC").ok()?.trim() {
        "single_pass" => Some("single_pass"),
        "backtracking" => Some("backtracking"),
        _ => None,
    }
}

fn host_isa() -> Option<OwnedTargetIsa> {
    host_isa_with(false)
}

/// The host ISA; `fast`: without optimization passes (see
/// [`LARGE_FUNCTION`]).
fn host_isa_with(fast: bool) -> Option<OwnedTargetIsa> {
    host_isa_for(fast, regalloc_override(), false)
}

/// The host ISA for WebAssembly modules with tail calls: Cranelift's tail
/// calls need frame pointers (`fast`: as for [`host_isa_baseline`]).
#[cfg(feature = "wasm")]
fn host_isa_tail(fast: bool) -> Option<OwnedTargetIsa> {
    if fast {
        host_isa_for(true, Some("single_pass"), true)
    } else {
        host_isa_for(false, regalloc_override(), true)
    }
}

/// The host ISA for code compiled as fast as possible and replaced later
/// (WebAssembly's baseline code, see `wasm::lazy`): no optimization passes
/// and regalloc2's single-pass allocator.
#[cfg(feature = "wasm")]
fn host_isa_baseline() -> Option<OwnedTargetIsa> {
    host_isa_for(true, Some("single_pass"), false)
}

/// The host ISA for JSIR code under `OXJS_IR_BACKEND` (design-multitier.md
/// §5.1) compiled without the `opt` backend (see [`ir::wants_opt`]), or
/// `None` under `opt` (the module's own ISA, the same as [`host_isa`]).
/// `none` and the default, `auto`, use `opt_level = none` with the default
/// allocator.
pub(crate) fn host_isa_ir() -> Option<&'static OwnedTargetIsa> {
    static ISA: std::sync::OnceLock<Option<OwnedTargetIsa>> = std::sync::OnceLock::new();
    ISA.get_or_init(|| match ir::backend() {
        ir::Backend::Opt => None,
        ir::Backend::Fast => host_isa_for(true, Some("single_pass"), false),
        ir::Backend::None | ir::Backend::Auto => host_isa_for(true, regalloc_override(), false),
    })
    .as_ref()
}

fn host_isa_for(
    fast: bool,
    regalloc: Option<&str>,
    frame_pointers: bool,
) -> Option<OwnedTargetIsa> {
    if !cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
        return None;
    }
    let mut flags = settings::builder();
    flags
        .set("opt_level", if fast { "none" } else { "speed" })
        .ok()?;
    flags.set("use_colocated_libcalls", "false").ok()?;
    flags.set("is_pic", "false").ok()?;
    if frame_pointers {
        flags.set("preserve_frame_pointers", "true").ok()?;
    }
    // Stack probes: a frame larger than a page must touch its pages in
    // order, or the prologue moves the stack pointer past the guard page
    // (Windows grows the stack one guard page at a time) and the first
    // store faults. Inline probes cost nothing in frames of a page or
    // less. Frames are small with the backtracking allocator today, but
    // nothing bounds them: regalloc2's single-pass allocator gives a
    // 1 600-instruction baseline function a frame of many pages
    // (`docs/design-optjit.md` §20.9).
    flags.set("enable_probestack", "true").ok()?;
    flags.set("probestack_strategy", "inline").ok()?;
    // `OXJS_JIT_REGALLOC=single_pass` (diagnostic): regalloc2's
    // single-pass allocator instead of the default backtracking one.
    if let Some(alg) = regalloc {
        flags.set("regalloc_algorithm", alg).ok()?;
    }
    flags
        .set(
            "enable_verifier",
            if cfg!(debug_assertions) {
                "true"
            } else {
                "false"
            },
        )
        .ok()?;
    let isa = cranelift_native::builder().ok()?;
    isa.finish(settings::Flags::new(flags)).ok()
}

/// Whether this process may create and run machine code (checked once by
/// compiling and running a tiny function). A sandbox or code-signing
/// policy can forbid executable memory (Windows "arbitrary code guard",
/// macOS hardened runtime without the JIT entitlement, SELinux
/// `execmem`); the engine then interprets.
fn exec_memory_works() -> bool {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OK.get_or_init(|| {
        std::panic::catch_unwind(probe_exec_memory)
            .ok()
            .flatten()
            .unwrap_or(false)
    })
}

fn probe_exec_memory() -> Option<bool> {
    use cranelift_codegen::ir::{AbiParam, InstBuilder, Signature, types};
    let isa = host_isa()?;
    let mut sig = Signature::new(isa.default_call_conv());
    sig.returns.push(AbiParam::new(types::I64));
    let mut module = JITModule::new(JITBuilder::with_isa(
        isa,
        cranelift_module::default_libcall_names(),
    ));
    let id = module.declare_anonymous_function(&sig).ok()?;
    let mut ctx = module.make_context();
    ctx.func.signature = sig;
    let config = module.target_config();
    let mut fctx = FunctionBuilderContext::new();
    let mut b = cranelift_frontend::FunctionBuilder::new(&mut ctx.func, &mut fctx);
    let block = b.create_block();
    b.switch_to_block(block);
    b.seal_block(block);
    let v = b.ins().iconst(types::I64, 42);
    b.ins().return_(&[v]);
    b.finalize(config);
    let defined =
        module.define_function(id, &mut ctx).is_ok() && module.finalize_definitions().is_ok();
    let ok = defined && rt::run_probe(module.get_finalized_function(id)) == 42;
    rt::free(module);
    Some(ok)
}

impl Jit {
    /// A JIT for the host machine, or `None` if the host is not supported
    /// (or the process may not run generated code).
    pub fn new() -> Option<Jit> {
        if !cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) || !rt::layout_ok() {
            return None;
        }
        let (done_tx, done_rx) = mpsc::channel();
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let virtuals = Rc::new(inline::Virtuals::default());
        Some(Jit {
            id,
            deps: RefCell::new(Vec::new()),
            running: std::cell::Cell::new(0),
            virtuals: virtuals.clone(),
            tpl_on: std::cell::Cell::new(cfg!(target_arch = "x86_64") && tpl::enabled()),
            getters: rt::getter_sites(),
            callees: std::cell::OnceCell::new(),
            inner: RefCell::new(Some(Inner {
                jit_id: id,
                module: None,
                ctx: cranelift_codegen::Context::new(),
                fctx: FunctionBuilderContext::new(),
                helpers: rt::Helpers::new(),
                funcs: Vec::new(),
                ids: Vec::new(),
                background: false,
                pending: 0,
                failed: Vec::new(),
                done_tx,
                done_rx,
                pools: Vec::new(),
                calls: Vec::new(),
                layout: None,
                insns: 0,
                stats: stats_enabled().then(Vec::new),
                slots: Vec::new(),
                opt_threshold: None,
                opt_size_step: opt::size_step(),
                opt_compiles: 0,
                opt_inlined: 0,
                inline_root: 0,
                inline_spent: 0,
                inline_throttled: 0,
                template_polls: 0,
                template_due: Vec::new(),
                template_redone: 0,
                inline_driven: 0,
                inline_driven_refused: 0,
                opt_pending: std::collections::HashMap::new(),
                alive: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
                scanned: std::time::Instant::now(),
                inlined: Vec::new(),
                new_sites: RefCell::new(std::collections::HashMap::new()),
                lazy_sites: RefCell::new(std::collections::HashMap::new()),
                #[cfg(feature = "wasm")]
                wasm_direct: RefCell::new(std::collections::HashMap::new()),
                ctor_hint: std::cell::Cell::new(None),
                mat_descs: Vec::new(),
                jsir: JsirStats::default(),
                phases: Phases::default(),
                submitted: Vec::new(),
                mem: std::sync::Arc::new(rt::CodeMemStats::default()),
                arena: None,
                opt_code: Vec::new(),
                swept: 0,
                stubs_tried: false,
                virtuals,
                tpl: tpl::State::new(),
            })),
        })
    }

    /// Lets compiled code read `vm`'s objects in place (property and
    /// element fast paths) if the layout checks pass ([`install`] does
    /// this). Returns whether they did.
    pub fn enable_inline_objects(&self, vm: &Vm) -> bool {
        let mut inner = self.inner.borrow_mut();
        let Some(i) = inner.as_mut() else {
            return false;
        };
        // Compiled code embeds the layout's address: it is set only once.
        if i.layout.is_none() {
            i.layout = rt::probe(vm).map(Box::new);
            if let Some(o) = i.layout.as_deref()
                && (codegen::stubs::enabled() || i.tpl.stubs_on())
            {
                codegen::stubs::prebuild(o);
            }
        }
        i.layout.is_some()
    }

    /// Whether hot code is compiled on a background thread (the default of
    /// [`install`] with a non-zero threshold): the interpreter keeps
    /// running the code until its machine code is ready, so compilation
    /// never stalls the thread running JavaScript. Off by default for a
    /// [`Jit::new`] (code runs compiled as soon as it is hot, as tests
    /// expect).
    pub fn set_background(&self, on: bool) {
        if let Some(i) = self.inner.borrow_mut().as_mut() {
            i.background = on;
        }
    }

    /// Overrides `OXJS_TPL` (the template baseline, `Some(on)`) and
    /// `OXJS_JIT_STUBS` for its helper table (`stubs`) for this JIT.
    pub fn set_template(&self, on: Option<bool>, stubs: Option<bool>) {
        self.set_template_sync_max(on, stubs, None);
    }

    /// [`Jit::set_template`] with the size above which functions are
    /// compiled on a worker (`OXJS_TPL_SYNC_MAX`; the JIT compiles in the
    /// background only after [`Jit::set_background`]).
    #[doc(hidden)]
    pub fn set_template_sync_max(
        &self,
        on: Option<bool>,
        stubs: Option<bool>,
        sync_max: Option<usize>,
    ) {
        if let Some(i) = self.inner.borrow_mut().as_mut() {
            i.tpl.forced = on;
            i.tpl.forced_stubs = stubs;
            i.tpl.forced_sync_max = sync_max;
            self.tpl_on.set(i.tpl.on());
        }
    }

    /// Turns the optimizing tier on (`Some(threshold)`: baseline calls plus
    /// loop iterations before a function is optimized; 0: on its first
    /// baseline entry) or off. Applies to functions compiled from now on.
    pub fn set_opt(&self, threshold: Option<u32>) {
        if let Some(i) = self.inner.borrow_mut().as_mut() {
            i.opt_threshold = threshold;
        }
    }

    /// Sets the instructions per unit of the optimizing tier's threshold
    /// (`opt::size_threshold`; 0: one threshold for every size). Applies to
    /// functions compiled from now on.
    pub fn set_opt_size_step(&self, step: usize) {
        if let Some(i) = self.inner.borrow_mut().as_mut() {
            i.opt_size_step = step;
        }
    }

    /// Optimized compilations and deoptimizations (on this thread) so far.
    pub fn opt_stats(&self) -> (usize, u64) {
        let c = self.inner.borrow().as_ref().map_or(0, |i| i.opt_compiles);
        (c, OPT_DEOPTS.with(std::cell::Cell::get))
    }

    /// Tier-up attempts deferred for frame templates and compilations
    /// redone for them so far (design-jsir.md §14.32).
    pub fn template_stats(&self) -> (usize, usize) {
        self.inner
            .borrow()
            .as_ref()
            .map_or((0, 0), |i| (i.template_polls, i.template_redone))
    }

    /// Calls the optimized compilations inlined so far.
    pub fn opt_inlined(&self) -> usize {
        self.inner.borrow().as_ref().map_or(0, |i| i.opt_inlined)
    }

    /// Functions JSIR compiled and refused so far.
    pub fn jsir_stats(&self) -> (usize, usize) {
        self.inner
            .borrow()
            .as_ref()
            .map_or((0, 0), |i| (i.jsir.compiled, i.jsir.refused))
    }

    /// See `rt::h_revalidate`: processes the stable shapes that broke since
    /// the last call for every dependency record.
    fn revalidate(&self, vm: &Vm) {
        // The records are only borrowed mutably by compilations, which run
        // no JavaScript.
        let d = self.deps.borrow();
        let broken = vm.jit_take_broken();
        rt::Deps::revalidate_all(&d, &broken, vm.jit_stable_epoch());
    }

    /// See `rt::h_tier_up`: whether the baseline code of `slot`'s function
    /// (the top frame's) continues in optimized code at `pc`.
    fn tier_up(&self, slot: &rt::OptSlot, vm: &Vm, pc: u32) -> bool {
        // Redos for templates whose first code was still compiling.
        self.template_retries(vm);
        match slot.state.get() {
            rt::OPT_INSTALLED => {
                if slot.entry_at(pc).is_some() {
                    slot.counter.set(1);
                    return true;
                }
                // A loop without an entry in the installed code (it has one
                // OSR entry): if it is still hot after another threshold,
                // the code is recompiled with its entry there (the retry
                // rule of design-jsir.md §2.3, at most `MAX_OSR_RECOMPILES`
                // times per function).
                if pc == 0 || slot.osr_recompiles.get() >= MAX_OSR_RECOMPILES {
                    slot.counter.set(i64::MAX / 2);
                    return false;
                }
                if slot.osr_miss.get() != pc + 1 {
                    slot.osr_miss.set(pc + 1);
                    let t = self
                        .inner
                        .borrow()
                        .as_ref()
                        .and_then(|i| i.opt_threshold)
                        .unwrap_or(DEFAULT_OPT_THRESHOLD);
                    slot.counter.set(i64::from(t).max(1));
                    return false;
                }
                slot.osr_miss.set(0);
                slot.osr_recompiles.set(slot.osr_recompiles.get() + 1);
                slot.entry.set(std::ptr::null());
                opt_retired();
                slot.state.set(rt::OPT_IDLE);
            }
            rt::OPT_DISABLED => {
                slot.counter.set(i64::MAX / 2);
                return false;
            }
            rt::OPT_COMPILING => {
                if let Some(i) = self.inner.borrow_mut().as_mut() {
                    if let Some(p) = i.opt_pending.get_mut(&slot.func) {
                        p.ticket.heat.fetch_add(1, Ordering::Relaxed);
                        p.asked = std::time::Instant::now();
                    }
                    i.cancel_unwanted(Some(vm));
                    i.poll();
                }
                if slot.state.get() == rt::OPT_COMPILING {
                    slot.counter.set(OPT_POLL);
                    return false;
                }
                return self.tier_up(slot, vm, pc);
            }
            _ => {}
        }
        let r = vm.jit_top_code().and_then(|code| {
            let mut inner = self.inner.borrow_mut();
            inner
                .as_mut()
                .and_then(|i| i.compile_opt(slot, &code, vm, pc, &self.deps))
        });
        if r == Some(false) {
            // Deferred (`compile_opt` set the counter).
            return false;
        }
        if r.is_none() {
            slot.state.set(rt::OPT_DISABLED);
            slot.counter.set(i64::MAX / 2);
            return false;
        }
        if slot.state.get() == rt::OPT_COMPILING {
            slot.counter.set(OPT_POLL);
            return false;
        }
        slot.state.set(rt::OPT_INSTALLED);
        let go = slot.entry_at(pc).is_some();
        slot.counter.set(if go { 1 } else { i64::MAX / 2 });
        go
    }

    /// Notes that a call site a compilation of function `func` refused
    /// for "no template" got its template (design-jsir.md §14.32).
    pub(crate) fn template_due(&self, func: u32) {
        if let Ok(mut g) = self.inner.try_borrow_mut()
            && let Some(i) = g.as_mut()
            && !i.template_due.contains(&func)
        {
            i.template_due.push(func);
        }
    }

    /// Redoes the compilations [`Jit::template_due`] noted whose code is
    /// installed (those still compiling wait for their code; the others
    /// are dropped: a later compilation sees the templates anyway).
    pub(crate) fn template_retries(&self, vm: &Vm) {
        let Ok(mut g) = self.inner.try_borrow_mut() else {
            return;
        };
        let Some(i) = g.as_mut() else {
            return;
        };
        if i.template_due.is_empty() {
            return;
        }
        let due = std::mem::take(&mut i.template_due);
        for f in due {
            let Some(s) = i.slots.get(f as usize) else {
                continue;
            };
            let slot = rt::slot_unbound(s);
            match slot.state.get() {
                rt::OPT_COMPILING => {
                    i.template_due.push(f);
                    continue;
                }
                rt::OPT_INSTALLED if slot.template_retry.get() == rt::TEMPLATE_ARMED => {}
                _ => {
                    slot.template_retry.set(rt::TEMPLATE_DONE);
                    continue;
                }
            }
            slot.template_retry.set(rt::TEMPLATE_DONE);
            let Some(code) = slot.template_code.replace(std::rc::Weak::new()).upgrade() else {
                continue;
            };
            i.template_redone += 1;
            if stats_enabled() {
                stats_line(&format!("oxjs-jit-stats: template redo {}", code.name));
            }
            // The installed code stays until the new code replaces it.
            let _ = i.compile_opt(slot, &code, vm, slot.template_osr.get(), &self.deps);
        }
    }

    /// The optimized entry of function `func` at `pc`, if it has one.
    fn opt_entry(&self, func: u32, pc: u32) -> Option<*const u8> {
        self.inner
            .borrow()
            .as_ref()
            .and_then(|i| i.slots.get(func as usize))
            .and_then(|s| s.entry_at(pc))
    }

    /// The frame templates call sites of many callees share.
    fn callee_sites(&self) -> &[rt::CallSite] {
        self.callees.get_or_init(rt::callee_sites)
    }

    /// The address of the optimized entry of function `func` in its slot
    /// (null while none is installed), if the tier may optimize it.
    fn opt_entry_addr(&self, func: u32) -> Option<usize> {
        self.inner
            .borrow()
            .as_ref()
            .and_then(|i| i.slots.get(func as usize))
            .filter(|s| s.state.get() != rt::OPT_DISABLED)
            .map(|s| std::ptr::from_ref(&s.entry) as usize)
    }

    /// The entry point of compiled function `func`.
    fn entry(&self, func: u32) -> Option<*const u8> {
        self.inner
            .borrow()
            .as_ref()
            .and_then(|i| i.funcs.get(func as usize).copied())
            .filter(|p| !p.is_null())
    }

    /// The checked object layout, if compiled code reads objects in place.
    fn layout(&self) -> Option<rt::ObjLayout> {
        self.inner
            .borrow()
            .as_ref()
            .and_then(|i| i.layout.as_deref().copied())
    }

    /// What this JIT compiled so far.
    pub fn stats(&self) -> JitStats {
        self.inner
            .borrow()
            .as_ref()
            .map_or_else(JitStats::default, |i| JitStats {
                functions: i.funcs.len(),
                instructions: i.insns,
                ready: i.funcs.iter().filter(|p| !p.is_null()).count(),
            })
    }
}

impl Inner {
    /// The code generator, created on first use.
    fn module(&mut self) -> Option<&mut Module_> {
        if self.module.is_none() {
            self.module = Some((|| {
                if !exec_memory_works() {
                    return Err(());
                }
                let isa = host_isa().ok_or(())?;
                let call_conv = isa.default_call_conv();
                let mut builder =
                    JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
                let (memory, arena) = rt::code_memory(self.mem.clone());
                builder.memory_provider(memory);
                self.arena = arena;
                let module = JITModule::new(builder);
                Ok(Module_ { module, call_conv })
            })());
        }
        self.module.as_mut().and_then(|m| m.as_mut().ok())
    }

    /// Makes pending writes to executable memory executable again after an
    /// installation that failed before `finalize_definitions` (see
    /// `rt::Arena`).
    fn seal(&self) {
        if let Some(a) = &self.arena {
            a.seal();
        }
    }

    /// Frees optimized code that was replaced or invalidated (its slot no
    /// longer holds its entry). Only when no compiled code of this JIT is
    /// on the stack (`running` is 0): an activation of replaced code may
    /// still be running below a helper. Nothing else holds the address
    /// (call sites and baseline code read the slot's entry when they call).
    ///
    /// Called before every compilation and readiness check, so it scans
    /// `opt_code` only after an entry left its slot ([`opt_retired`]):
    /// a scan per call cost 15 % of TodoMVC-Vue's time once a page
    /// had ~800 functions in optimized code.
    fn sweep(&mut self, running: u32) {
        let Some(arena) = &self.arena else {
            return;
        };
        if running != 0 || self.opt_code.is_empty() {
            return;
        }
        let retired = opt_retired_count();
        if retired == self.swept {
            return;
        }
        self.swept = retired;
        let slots = &self.slots;
        let jit_id = self.jit_id;
        self.opt_code.retain(|&(i, entry, len)| {
            let live = slots
                .get(i as usize)
                .is_some_and(|s| s.entry.get() == entry);
            if !live && arena.release(entry) {
                jitmap::line(format_args!(
                    "drop\t{jit_id}\t{i}\tjsir\t{:x}\t{len}",
                    entry as usize
                ));
            }
            live
        });
    }

    /// Copies the process's shared stubs into this JIT's executable memory
    /// (once, with `OXJS_JIT_STUBS=1` or the template baseline's table, and
    /// objects read in place) and points the helper table at them: with
    /// the template baseline, the functions too large for it get the
    /// Cranelift baseline with stubs (S1's configuration).
    fn install_stubs(&mut self) {
        if self.stubs_tried || !(codegen::stubs::enabled() || self.tpl.stubs_on()) {
            return;
        }
        // Still being built: this compilation goes without them (its
        // code calls the helpers), a later one installs them.
        if codegen::stubs::building() {
            return;
        }
        self.stubs_tried = true;
        if let Some(s) = self.tpl.stubs() {
            self.helpers.stubs = s;
            return;
        }
        let Some(o) = self.layout.as_deref().copied() else {
            return;
        };
        let Some(set) = codegen::stubs::stubs(&o) else {
            return;
        };
        let jit_id = self.jit_id;
        let Some(m) = self.module() else {
            return;
        };
        let cc = m.call_conv;
        let mut ids = Vec::new();
        for (k, bytes, align) in &set.code {
            let Ok(id) = m.module.declare_anonymous_function(&k.signature(cc)) else {
                return;
            };
            if m.module
                .define_function_bytes(id, *align, bytes, &[])
                .is_err()
            {
                return;
            }
            ids.push((*k, id, bytes.len()));
        }
        if m.module.finalize_definitions().is_err() {
            return;
        }
        let mut table = codegen::stubs::StubTable {
            vector_saved: set.vector_saved,
            ..Default::default()
        };
        for (k, id, len) in ids {
            let entry = m.module.get_finalized_function(id);
            table.set(k, entry as i64);
            if jitmap::enabled() {
                jitmap::line(format_args!(
                    "stub\t{jit_id}\t{}\t{:x}\t{len}",
                    k.name(),
                    entry as usize
                ));
            }
        }
        self.helpers.stubs = table;
    }

    fn compile(&mut self, vm: &mut Vm, code: &CodeBlock) -> Option<u32> {
        self.install_stubs();
        let t0 = std::time::Instant::now();
        let mut src = codegen::Source::new(code);
        src.compact = vm.jit_compact_objects();
        src.follow_forwarded = vm.jit_compact_forwarded();
        if !src.compilable() {
            return None;
        }
        let t1 = std::time::Instant::now();
        let m = self.module()?;
        let call_conv = m.call_conv;
        let sig = codegen::entry_signature(call_conv);
        let id = m.module.declare_anonymous_function(&sig).ok()?;
        let config = m.module.target_config();
        let t2 = std::time::Instant::now();
        let pool = codegen::pool(vm, code);
        let t3 = std::time::Instant::now();
        let calls = codegen::call_sites(code);
        let t4 = std::time::Instant::now();
        self.phases.source += t1 - t0;
        self.phases.declare += t2 - t1;
        self.phases.pool += t3 - t2;
        self.phases.calls += t4 - t3;
        self.phases.funcs += 1;
        self.phases.insns += code.insns.len();
        let index = u32::try_from(self.funcs.len()).ok()?;
        // Every function index has a slot (the optimizing tier's state).
        while self.slots.len() <= index as usize {
            let i = self.slots.len() as u32;
            let t = self.opt_threshold.unwrap_or(0);
            self.slots.push(Box::new(rt::OptSlot::new(i, t)));
        }
        let slot = &mut self.slots[index as usize];
        let opt = self.opt_threshold.is_some() && opt::eligible(code);
        if jitmap::enabled() {
            jitmap::line(format_args!(
                "func\t{}\t{index}\t{}\t{}",
                self.jit_id,
                code.insns.len(),
                jitmap::clean(&code.name.to_rust_string())
            ));
            let reason = if self.opt_threshold.is_none() {
                Some("tier-off")
            } else {
                opt::ineligible_reason(code)
            };
            if let Some(r) = reason {
                jitmap::line(format_args!("noopt\t{}\t{index}\t{r}", self.jit_id));
            }
        }
        if opt {
            // Larger functions need more heat before their first
            // compilation (`opt::size_threshold`), not after a deopt.
            let base = self.opt_threshold.unwrap_or(0);
            let t = opt::size_threshold(base, code.insns.len(), self.opt_size_step);
            **slot = rt::OptSlot::new(index, t);
            if !opt::size_retry() {
                slot.retry = rt::OptSlot::new(index, base).retry;
            }
            slot.max_recompiles = opt::max_recompiles(code.insns.len());
        } else {
            slot.state.set(rt::OPT_DISABLED);
        }
        let slot = &self.slots[index as usize];
        let data = codegen::Data {
            pool: pool.as_ptr() as usize,
            calls: calls.as_ptr() as usize,
            obj: self
                .layout
                .as_deref()
                .map(|o| (*o, std::ptr::from_ref(o) as usize)),
            slot: if opt {
                std::ptr::from_ref::<rt::OptSlot>(slot) as usize
            } else {
                0
            },
            deps: 0,
        };
        if let Some(st) = &mut self.stats {
            st.push(FuncStats {
                name: code.name.to_rust_string(),
                insns: code.insns.len(),
                fast: code.insns.len() >= large_function(),
                time: std::time::Duration::ZERO,
                bytes: 0,
                clif: 0,
            });
        }
        if self.tpl.wanted(code.insns.len()) {
            return self.compile_tpl(code, src, index, id, pool, calls, data);
        }
        let mut job = Box::new(worker::Job {
            src,
            sig,
            data,
            helpers: self.helpers,
            fast: code.insns.len() >= large_function(),
            call_conv,
            config,
            index,
            jit: self.jit_id,
            reply: self.done_tx.clone(),
            plan: None,
            ir_opt: false,
            submitted: std::time::Instant::now(),
            owner: self.alive.clone(),
            ticket: None,
            tpl: None,
        });
        if self.background {
            // Translation and Cranelift's compilation run on a worker
            // thread; the result is installed by `poll`.
            match worker::submit(job) {
                Ok(_) => {
                    self.funcs.push(std::ptr::null());
                    if self.stats.is_some() {
                        let i = index as usize;
                        self.submitted.resize(i + 1, None);
                        self.submitted[i] = Some(std::time::Instant::now());
                    }
                    self.ids.push(id);
                    self.failed.push(false);
                    self.pools.push(pool);
                    self.calls.push(calls);
                    self.pending += 1;
                    self.insns += code.insns.len();
                    return Some(index);
                }
                Err(j) => {
                    // No worker thread: compile here from now on.
                    self.background = false;
                    job = j;
                }
            }
        }
        let start = std::time::Instant::now();
        let func = job.translate(&mut self.fctx).0?;
        self.phases.translate += start.elapsed();
        let t_compile = std::time::Instant::now();
        let clif = worker::ir_size(&func);
        self.ctx.func = func;
        let dump = dump_requested(&code.name.to_rust_string());
        if dump {
            eprintln!("; oxide-js-jit: {} (bytecode)", code.name);
            for (pc, i) in code.insns.iter().enumerate() {
                eprintln!("{pc:5} {i:?}");
            }
            eprintln!(
                "; oxide-js-jit: {} (CLIF)\n{}",
                code.name,
                self.ctx.func.display()
            );
            self.ctx.set_disasm(true);
        }
        let Some(Ok(m)) = self.module.as_mut() else {
            return None;
        };
        let ok = m.module.define_function(id, &mut self.ctx).is_ok();
        if dump {
            if let Some(v) = self.ctx.compiled_code().and_then(|c| c.vcode.as_ref()) {
                eprintln!("; oxide-js-jit: {} (machine code)\n{v}", code.name);
            }
            self.ctx.set_disasm(false);
        }
        let bytes = self
            .ctx
            .compiled_code()
            .map_or(0, |c| c.code_buffer().len());
        m.module.clear_context(&mut self.ctx);
        self.phases.compile += t_compile.elapsed();
        if !ok {
            self.seal();
            return None;
        }
        let t_fin = std::time::Instant::now();
        if m.module.finalize_definitions().is_err() {
            self.seal();
            return None;
        }
        self.phases.finalize += t_fin.elapsed();
        self.phases.finalizes += 1;
        self.phases.finalized += 1;
        if let Some(f) = self.stats.as_mut().and_then(|s| s.last_mut()) {
            f.time = start.elapsed();
            f.bytes = bytes;
            f.clif = clif;
            let tier = if f.fast { "base-fast" } else { "base" };
            stats_compiled(tier, f.insns, f.time, f.bytes, f.clif, &f.name);
        }
        let entry = m.module.get_finalized_function(id);
        jitmap::code(self.jit_id, index, "base", entry, bytes);
        self.funcs.push(entry);
        self.ids.push(id);
        self.failed.push(false);
        self.pools.push(pool);
        self.calls.push(calls);
        self.insns += code.insns.len();
        Some(index)
    }

    /// The `Math` calls of function `func` (code `src`) the optimizing tier
    /// runs inline: those whose baseline call site called one `Math`
    /// built-in only, recognized by identity (`var sin = Math.sin;
    /// sin(x)`), then those whose callee was loaded by a `Math` method's
    /// name. Compiled code checks the callee's identity either way.
    fn math_calls(
        &self,
        func: usize,
        src: &codegen::Source,
        vm: &Vm,
    ) -> Vec<(usize, opt::MathCall)> {
        let builtins: Vec<opt::MathCall> = opt::MathOp::ALL
            .iter()
            .filter_map(|&op| {
                vm.jit_builtin("Math", op.name())
                    .map(|(f, off)| (op, f, off))
            })
            .collect();
        let mut out: Vec<(usize, opt::MathCall)> = Vec::new();
        for s in self.calls.get(func).map_or(&[][..], |c| &c[..]) {
            let Some(f) = s.native_callee() else {
                continue;
            };
            let pc = s.op.pc as usize;
            let Some(&oxide_js_bytecode::code::Insn::Call { argc, .. }) = src.insns.get(pc) else {
                continue;
            };
            if let Some(&c) = builtins.iter().find(|c| c.1 == f && c.0.arity() == argc) {
                out.push((pc, c));
            }
        }
        for (pc, op) in opt::math_candidates(src) {
            if out.iter().any(|&(p, _)| p == pc) {
                continue;
            }
            if let Some(&c) = builtins.iter().find(|c| c.0 == op) {
                out.push((pc, c));
            }
        }
        out.sort_by_key(|&(pc, _)| pc);
        out
    }

    /// Compiles the optimized code of `slot`'s function from `code` (its
    /// code block) and installs it in the slot.
    /// `osr`: the loop header whose back-edge asked (0: the function entry);
    /// the code gets an OSR entry there only (design-jsir.md §7.3).
    fn compile_opt(
        &mut self,
        slot: &rt::OptSlot,
        code_rc: &Rc<CodeBlock>,
        vm: &Vm,
        osr: u32,
        deps: &DepRecords,
    ) -> Option<bool> {
        if !oxide_js_vm::evlog::enabled() {
            return self.compile_opt_now(slot, code_rc, vm, osr, deps);
        }
        let start = std::time::Instant::now();
        let r = self.compile_opt_now(slot, code_rc, vm, osr, deps);
        let outcome = match r {
            None => "refused",
            Some(false) => "deferred",
            Some(true) if slot.state.get() == rt::OPT_COMPILING => "queued",
            Some(true) => "compiled",
        };
        oxide_js_vm::evlog::event(
            "opt_request",
            format_args!(
                "jit={}\tindex={}\tinsns={}\toutcome={outcome}\tosr={osr}\tinvalidations={}\tms={:.3}\tkinds={}\tfn={}",
                self.jit_id,
                slot.func,
                code_rc.insns.len(),
                slot.invalidations.get(),
                oxide_js_vm::evlog::ms(start.elapsed()),
                slot.failed
                    .borrow()
                    .iter()
                    .map(|&r| deopt_kind(code_rc, r))
                    .collect::<Vec<_>>()
                    .join(","),
                jitmap::clean(&code_rc.name.to_rust_string())
            ),
        );
        r
    }

    /// See [`Self::compile_opt`].
    fn compile_opt_now(
        &mut self,
        slot: &rt::OptSlot,
        code_rc: &Rc<CodeBlock>,
        vm: &Vm,
        osr: u32,
        deps: &DepRecords,
    ) -> Option<bool> {
        let code: &CodeBlock = code_rc;
        let i = slot.func as usize;
        if !opt::eligible(code) || self.funcs.get(i).is_none_or(|p| p.is_null()) {
            return None;
        }
        // Getters are called through their stub.
        self.install_stubs();
        let analysis_start = std::time::Instant::now();
        let mut src = codegen::Source::new(code);
        src.compact = vm.jit_compact_objects();
        src.follow_forwarded = vm.jit_compact_forwarded();
        // The arguments of the call that asks, when its frame is on top
        // (not when a compilation is redone for a template): an argument
        // that is no Number now would fail the Number guard of its register
        // at the code's first run (most of the code pages threw away after
        // one deopt was lost this way).
        if opt::arg_hints()
            && vm
                .jit_top_code()
                .is_some_and(|top| Rc::ptr_eq(&top, code_rc))
        {
            slot.args_not_numbers
                .set(slot.args_not_numbers.get() | vm.jit_top_args_not_numbers());
        }
        src.args_not_numbers = slot.args_not_numbers.get();
        let failed = slot.failed.borrow().clone();
        let inline = self.layout.as_deref().is_some_and(|o| o.ic.is_some());
        let math = self.math_calls(i, &src, vm);
        // Recompiling without any speculation on unknown types was tried
        // and lost the numeric kernels' gains; deopts turn off their kind
        // of speculation instead (see `opt::analyze`).
        let conservative = false;
        let strs: Vec<(usize, opt::StrCall)> = opt::str_candidates(&src)
            .into_iter()
            .filter_map(|(pc, op)| {
                let (holder, name) = op.builtin();
                vm.jit_builtin(holder, name)
                    .map(|(f, off)| (pc, (op, f, off)))
            })
            .collect();
        // Frame templates on their way (design-jsir.md §14.32): wait for
        // them a little, then compile and redo the compilation once they
        // exist.
        if inline
            && inline_enabled()
            && inline::stage_c()
            && inline::template_wait()
            && self.opt_threshold != Some(0)
            && slot.template_retry.get() != rt::TEMPLATE_DONE
        {
            if self.pending > 0 {
                // Baseline code that finished: its callers capture next.
                self.poll();
            }
            let mut waiting = Vec::new();
            self.waiting_templates(i, 1, &mut Vec::new(), &mut waiting);
            let now = std::time::Instant::now();
            let since = slot.template_since.get();
            let window = std::time::Duration::from_millis(inline::template_wait_ms());
            if !waiting.is_empty() && !window.is_zero() && since.is_none_or(|t| now - t < window) {
                if since.is_none() {
                    slot.template_since.set(Some(now));
                }
                slot.template_polls.set(slot.template_polls.get() + 1);
                self.template_polls += 1;
                slot.counter.set(OPT_POLL);
                return Some(false);
            }
            if stats_enabled()
                && let Some(t) = since
                && slot.template_polls.get() > 0
            {
                stats_line(&format!(
                    "oxjs-jit-stats: template wait {}: {} polls, {:.2} ms, {} sites still waiting",
                    code.name,
                    slot.template_polls.get(),
                    (now - t).as_secs_f64() * 1e3,
                    waiting.len()
                ));
            }
            slot.template_polls.set(0);
            // Still waiting: redo the compilation when one of them gets its
            // template, once per function, within the share of redos.
            if !waiting.is_empty()
                && slot.template_retry.get() == rt::TEMPLATE_NONE
                && (self.template_redone < TEMPLATE_REDO_SLACK
                    || self.template_redone * 100 < TEMPLATE_REDO_SHARE * self.opt_compiles.max(1))
            {
                slot.template_retry.set(rt::TEMPLATE_ARMED);
                slot.template_code.replace(Rc::downgrade(code_rc));
                slot.template_osr.set(osr);
                for w in waiting {
                    rt::want_template(w, slot);
                }
            }
        }
        let inlines = if inline && inline_enabled() {
            self.inline_candidates(i, code, vm, &failed)
        } else {
            Vec::new()
        };
        let analyze = |soft| {
            let mut plan = opt::analyze(
                &src,
                &failed,
                inline,
                &math,
                &strs,
                conservative,
                &inlines,
                soft,
            )?;
            if !ir::all_osr_entries() {
                // pc 0, the handler targets and the loop that asked.
                for (pc, e) in plan.code_entry.iter_mut().enumerate() {
                    *e = *e
                        && (pc == 0
                            || pc == osr as usize
                            || code.handlers.iter().any(|h| h.target as usize == pc));
                }
            }
            Some(plan)
        };
        let Some(mut plan) = analyze(opt::Soft::None) else {
            jitmap::line(format_args!("optfail\t{}\t{i}", self.jit_id));
            return None;
        };
        // Forced (threshold 0, for conformance runs): everything that
        // unboxes anything, profitable or not.
        let forced = self.opt_threshold == Some(0);
        let mut useful = if forced {
            plan.unboxes()
        } else {
            plan.useful(&src)
        };
        // Under the template baseline, small functions made of operators
        // pay in JSIR even without unboxing: T1' calls a stub for each
        // operator where T1 had inline paths (design-template-baseline.md
        // §15.11).
        if !useful && !forced && self.tpl.on() && plan.template_ops_pay(&src) {
            useful = true;
            if stats_enabled() {
                stats_line(&format!(
                    "oxjs-jit-stats: admitted for the template baseline's operators {} ({} insns)",
                    code.name,
                    code.insns.len()
                ));
            }
        }
        // A compilation useful only through its inlined calls is
        // "inlining-driven" (design-jsir.md §14.25): their share of the
        // JSIR compilations is bounded (`inline::driven_share`).
        if useful && !forced && inline::stage_c() && plan.inline.iter().any(Option::is_some) {
            let inl = std::mem::take(&mut plan.inline);
            plan.inline = vec![None; inl.len()];
            let bare = plan.useful(&src);
            plan.inline = inl;
            if !bare {
                let share = inline::driven_share();
                if share > 0
                    && self.inline_driven >= inline::DRIVEN_SLACK
                    && self.inline_driven * 100 >= share * self.opt_compiles.max(1)
                {
                    useful = false;
                    self.inline_driven_refused += 1;
                } else {
                    self.inline_driven += 1;
                }
            }
        }
        if !useful {
            jitmap::line(format_args!("useless\t{}\t{i}", self.jit_id));
            if stats_enabled() {
                stats_line(&format!(
                    "oxjs-jit-stats: not optimized {} ({} insns, weights {:?}, {} calls inline of {})",
                    code.name,
                    code.insns.len(),
                    plan.weight_profile(&src),
                    plan.inline.iter().filter(|c| c.is_some()).count(),
                    inlines.len()
                ));
            }
            return None;
        }
        // Generic code waits for more heat first (`OXJS_IR_GENERIC_HEAT`,
        // design-jsir.md §14.22): functions that are only lukewarm cost a
        // compilation for little.
        let heat = opt::generic_heat();
        if heat > 1 && !forced && !slot.waited.get() && plan.generic(&src) {
            slot.waited.set(true);
            let t = i64::from(self.opt_threshold.unwrap_or(DEFAULT_OPT_THRESHOLD)).max(1);
            slot.counter.set(t * i64::from(heat - 1));
            return Some(false);
        }
        // Generic code may compile its named loads without deopts and
        // without Number speculation on register moves (design-jsir.md
        // §14.22): analysed again for that.
        let soft = plan.soft(&src);
        if soft != opt::Soft::None {
            let Some(p) = analyze(soft) else {
                jitmap::line(format_args!("optfail\t{}\t{i}", self.jit_id));
                return None;
            };
            plan = p;
        }
        self.opt_inlined += plan
            .inline
            .iter()
            .flatten()
            .map(|c| c.count())
            .sum::<usize>();
        let name = code.name.to_rust_string();
        let (weights, loop_numeric) = if stats_enabled() {
            (plan.weight_profile(&src), plan.loop_numeric(&src))
        } else {
            ([0; 4], (0, 0))
        };
        // Anonymous functions are selected by size: `OXJS_OPT_DUMP=#<insns>`.
        let dump =
            opt_dump_requested(&name) || opt_dump_requested(&format!("#{}", code.insns.len()));
        if dump {
            eprintln!(
                "; oxide-js-opt: {name} (plan, deopts {failed:?})\n{}",
                plan.dump(&src)
            );
        }
        let start = std::time::Instant::now();
        let m = self.module()?;
        let call_conv = m.call_conv;
        let sig = codegen::entry_signature(call_conv);
        let id = m.module.declare_anonymous_function(&sig).ok()?;
        let config = m.module.target_config();
        let data = codegen::Data {
            pool: self.pools[i].as_ptr() as usize,
            calls: self.calls[i].as_ptr() as usize,
            obj: self
                .layout
                .as_deref()
                .map(|o| (*o, std::ptr::from_ref(o) as usize)),
            slot: std::ptr::from_ref(slot) as usize,
            deps: 0,
        };
        let ir_dump = ir::dump_requested(&name, code.insns.len());
        // Stable shapes (design-jsir.md §7.4): the prototype-chain objects
        // of the sites JSIR loads through, whose shapes may be assumed
        // without a check while they stay stable; the code depends on them.
        let mut data = data;
        if inline && stable_shapes_enabled() {
            let mut stable = stable_candidates(&src, vm);
            for c in plan.inline.iter().flatten() {
                inline_stable(c, &mut stable);
            }
            src.stable = stable;
            if !src.stable.is_empty() {
                let rec = Box::new(rt::Deps::new(
                    src.stable.clone(),
                    slot,
                    vm.jit_stable_epoch(),
                ));
                data.deps = std::ptr::from_ref::<rt::Deps>(&rec) as usize;
                deps.borrow_mut().push(rec);
            }
        }
        if inline && layout_checks_enabled() {
            src.layouts = layout_candidates(&src, vm);
        }
        let ir_opt = ir::wants_opt(&plan, &src, slot.invalidations.get());
        if self.background && !dump && !ir_dump {
            self.cancel_unwanted(Some(vm));
            let entries = plan.code_entry.clone();
            let ninline = plan.inline.iter().filter(|c| c.is_some()).count();
            let ticket = std::sync::Arc::new(worker::Ticket::default());
            let job = Box::new(worker::Job {
                src,
                sig,
                data,
                helpers: self.helpers,
                fast: false,
                call_conv,
                config,
                index: slot.func,
                jit: self.jit_id,
                reply: self.done_tx.clone(),
                plan: Some(Box::new(plan)),
                ir_opt,
                submitted: std::time::Instant::now(),
                owner: self.alive.clone(),
                ticket: Some(ticket.clone()),
                tpl: None,
            });
            if stats_enabled() {
                stats_line(&format!(
                    "oxjs-jit-stats: queued optimized {name} ({} insns, weights {:?}, {} calls inline, analysis {:.2} ms, deopts {failed:?}, kinds [{}], soft {soft:?}, loop numeric {loop_numeric:?}, backend {})",
                    code.insns.len(),
                    weights,
                    ninline,
                    analysis_start.elapsed().as_secs_f64() * 1e3,
                    failed
                        .iter()
                        .map(|&r| deopt_kind(code, r))
                        .collect::<Vec<_>>()
                        .join(" "),
                    if ir_opt { "opt" } else { "none" }
                ));
            }
            if let Ok((base_q, opt_q)) = worker::submit(job) {
                jitmap::line(format_args!("queued\t{}\t{i}", self.jit_id));
                let info = stats_enabled().then(|| (name.clone(), code.insns.len()));
                if matches!(stats_target(), Some(Some(_))) {
                    stats_line(&format!(
                        "oxjs-jit-optq\t{}\t{base_q}\t{opt_q}\t{}\t{name}",
                        unix_ms(),
                        code.insns.len()
                    ));
                }
                self.opt_pending.insert(
                    slot.func,
                    OptPending {
                        id,
                        entries,
                        info,
                        deps: data.deps,
                        ticket,
                        code: Rc::downgrade(code_rc),
                        requested: std::time::Instant::now(),
                        asked: std::time::Instant::now(),
                        realm: vm.jit_top_realm(),
                        cancelled: None,
                    },
                );
                self.pending += 1;
                slot.state.set(rt::OPT_COMPILING);
                return Some(true);
            }
            return None;
        }
        let mut func = cranelift_codegen::ir::Function::with_name_signature(
            cranelift_codegen::ir::UserFuncName::default(),
            sig.clone(),
        );
        let tier = "jsir";
        let title = ir_dump.then_some(name.as_str());
        let r = worker::jsir_translate(&mut func, &mut self.fctx, |func, fctx| {
            ir::translate(
                func,
                fctx,
                &src,
                data,
                &self.helpers,
                call_conv,
                config,
                &plan,
                title,
            )
        });
        self.jsir.record(&r, &name, code.insns.len());
        let mats = rt::take_mat_descs();
        r.ok()?;
        let clif = worker::ir_size(&func);
        self.ctx.func = func;
        let counters =
            (ir_dump && ir::count::enabled()).then(|| ir::count::instrument(&mut self.ctx.func));
        if dump || ir_dump {
            eprintln!(
                "; oxide-js-{tier}: {name} (CLIF)\n{}",
                self.ctx.func.display()
            );
            self.ctx.set_disasm(true);
        }
        let Some(Ok(m)) = self.module.as_mut() else {
            return None;
        };
        // Without the `opt` backend (`ir::wants_opt`): compiled with the
        // JSIR ISA here, its machine code defined as bytes (no relocations,
        // as on a worker).
        let defined = if let Some(isa) = host_isa_ir().filter(|_| !ir_opt) {
            match self.ctx.compile(&**isa, &mut ControlPlane::default()) {
                Ok(cc) if cc.buffer.relocs().is_empty() => {
                    let align = u64::from(cc.buffer.min_alignment);
                    let bytes = cc.code_buffer().to_vec();
                    m.module
                        .define_function_bytes(id, align, &bytes, &[])
                        .map_err(|e| format!("{e:?}"))
                }
                Ok(_) => Err("relocations".to_owned()),
                Err(e) => Err(format!("cranelift: {:?}", e.inner)),
            }
        } else {
            m.module
                .define_function(id, &mut self.ctx)
                .map_err(|e| format!("{e:?}"))
        };
        if (dump || ir_dump)
            && let Some(v) = self.ctx.compiled_code().and_then(|c| c.vcode.as_ref())
        {
            eprintln!("; oxide-js-{tier}: {name} (machine code)\n{v}");
        }
        self.ctx.set_disasm(false);
        if let Some(c) = counters {
            ir::count::register(&name, c);
        }
        let bytes = self
            .ctx
            .compiled_code()
            .map_or(0, |c| c.code_buffer().len());
        m.module.clear_context(&mut self.ctx);
        if let Err(e) = defined {
            if tier == "jsir" && stats_enabled() {
                let mut m = e;
                m.truncate(400);
                stats_line(&format!("oxjs-jit-stats: jsir code of {name} failed: {m}"));
            }
            jitmap::line(format_args!("optfail\t{}\t{i}", self.jit_id));
            self.seal();
            return None;
        }
        if m.module.finalize_definitions().is_err() {
            self.seal();
            return None;
        }
        let entry = m.module.get_finalized_function(id);
        self.mat_descs.extend(mats);
        self.opt_code.push((slot.func, entry, bytes));
        jitmap::code(self.jit_id, slot.func, tier, entry, bytes);
        slot.entries.replace(plan.code_entry.clone());
        if !slot.entry.get().is_null() {
            opt_retired();
        }
        slot.entry.set(entry);
        rt::Deps::installed(data.deps, entry);
        self.opt_compiles += 1;
        if stats_enabled() {
            stats_line(&format!(
                "oxjs-jit-stats: optimized {name} ({} insns, {:.2} ms, deopts {failed:?}, {tier})",
                code.insns.len(),
                start.elapsed().as_secs_f64() * 1e3
            ));
            let name = format!("{name}\t{}", if ir_opt { "opt" } else { "none" });
            stats_compiled(tier, code.insns.len(), start.elapsed(), bytes, clif, &name);
        }
        Some(true)
    }

    /// The calls of function `i` (code `code`) to inline (see
    /// [`inline`], design-jsir.md §5.3): monomorphic sites whose callee
    /// qualifies, within the budgets (callees in loops first), each with
    /// the callee's own calls inlined in turn.
    fn inline_candidates(
        &mut self,
        i: usize,
        code: &CodeBlock,
        vm: &Vm,
        failed: &[u32],
    ) -> Vec<(usize, std::sync::Arc<inline::InlineCall>)> {
        use oxide_js_bytecode::code::Insn;
        let Some(o) = self.layout.as_deref().copied() else {
            return Vec::new();
        };
        let stage_c = inline::stage_c();
        // Leaf inlining: after a bail-out, nothing is inlined (neighbouring
        // calls usually see the same receivers; one recompilation per call
        // otherwise). Stage (c) remembers the deopts per callee instead.
        if !stage_c && failed.iter().any(|f| f & opt::REASON_INLINE != 0) {
            return Vec::new();
        }
        // The calls, those in loops first (design-jsir.md §5.3's budget
        // order), each with its call site index.
        let n = code.insns.len();
        let mut in_loop = vec![false; n];
        for (pc, insn) in code.insns.iter().enumerate() {
            if let Some(t) = codegen::target(insn)
                && (t as usize) <= pc
            {
                for l in &mut in_loop[t as usize..=pc] {
                    *l = true;
                }
            }
        }
        let mut calls: Vec<(usize, usize)> = Vec::new();
        let mut k = 0;
        for (pc, insn) in code.insns.iter().enumerate() {
            if matches!(*insn, Insn::Call { .. }) {
                calls.push((pc, k));
                k += 1;
            } else if matches!(*insn, Insn::New { .. }) && stage_c && inline::value_ops() {
                calls.push((pc, usize::MAX));
            }
        }
        calls.sort_by_key(|&(pc, _)| !in_loop[pc]);
        // The process-wide budget (design-jsir.md §14.25): once inlining has
        // added more than the ratio of the inlined-into functions' own
        // instructions, further compilations inline half as much, without
        // polymorphic arms or calls with lazy frames.
        let ratio = inline::budget_ratio();
        let throttled = stage_c
            && ratio > 0
            && self.inline_spent > inline::BUDGET_SLACK
            && self.inline_spent * 100 > ratio * self.inline_root;
        let mut budget = if throttled {
            inline::total_budget(n) / 2
        } else {
            inline::total_budget(n)
        };
        let saved = (
            inline::POLY_OVERRIDE.with(std::cell::Cell::get),
            inline::LAZY_OVERRIDE.with(std::cell::Cell::get),
        );
        if throttled {
            self.inline_throttled += 1;
            inline::POLY_OVERRIDE.with(|o| o.set(Some(false)));
            inline::LAZY_OVERRIDE.with(|o| o.set(Some(false)));
        }
        let mut chain = vec![std::ptr::from_ref(code)];
        let mut keep = Vec::new();
        let mut why = InlineRefusals::default();
        let mut out = Vec::new();
        for (pc, k) in calls {
            // Direct WebAssembly calls under this call deoptimized before:
            // none is made there again.
            inline::WASM_OFF.with(|w| {
                w.set(failed.contains(&(opt::REASON_INLINE | opt::REASON_WASM | pc as u32)));
            });
            let c = if k == usize::MAX {
                self.inline_new(
                    code,
                    i,
                    pc,
                    &o,
                    vm,
                    1,
                    &mut chain,
                    &mut budget,
                    &mut keep,
                    &mut why,
                )
            } else {
                let site = self.calls.get(i).and_then(|c| c.get(k));
                self.inline_one(
                    site,
                    &o,
                    vm,
                    1,
                    &mut chain,
                    &mut budget,
                    &mut keep,
                    &mut why,
                )
            };
            if let Some(c) = c {
                out.push((pc, c));
            }
        }
        inline::WASM_OFF.with(|w| w.set(false));
        if throttled {
            inline::POLY_OVERRIDE.with(|o| o.set(saved.0));
            inline::LAZY_OVERRIDE.with(|o| o.set(saved.1));
        }
        out.sort_by_key(|c| c.0);
        if stage_c {
            self.inline_root += n;
            self.inline_spent += out.iter().map(|c| c.1.size()).sum::<usize>();
        }
        // The virtual-frames descriptors of the calls out of inlined code
        // (design-jsir.md §14.25), now that the trees are final.
        for (pc, c) in &out {
            self.register_lazy(c, call_argc(&code.insns[*pc]), &mut Vec::new(), &keep);
        }
        if stats_enabled() && (!out.is_empty() || !why.counts.is_empty()) {
            let calls: usize = out.iter().map(|c| c.1.count()).sum();
            let size: usize = out.iter().map(|c| c.1.size()).sum();
            let generic: usize = out.iter().map(|c| c.1.generic()).sum();
            stats_line(&format!(
                "oxjs-jit-stats: inline {}: {calls} calls ({} at the top), {size} insns, {generic} run by the VM; not inlined: {}; so far {} instructions run by the VM in inlined frames, {} inlined frames pushed ({}); {} calls with lazy frames ({} finished by the VM), {} descriptors; ratio budget {}/{} insns, {} compilations throttled; {} compilations driven by inlining, {} refused",
                code.name,
                out.len(),
                why.describe(),
                rt::EXEC_INLINED.load(std::sync::atomic::Ordering::Relaxed),
                rt::FRAMES_MATERIALIZED.load(std::sync::atomic::Ordering::Relaxed),
                rt::exec_kinds(),
                rt::LAZY_CALLS.load(std::sync::atomic::Ordering::Relaxed),
                rt::LAZY_FINISHED.load(std::sync::atomic::Ordering::Relaxed),
                self.virtuals.len(),
                self.inline_spent,
                self.inline_root,
                self.inline_throttled,
                self.inline_driven,
                self.inline_driven_refused
            ));
        }
        self.inlined.extend(keep);
        out
    }

    /// Collects into `out` the call sites of function `func` that ran
    /// without a frame template while their callee had no compiled code
    /// (`rt::CallSite::waiting`, design-jsir.md §14.32), and those of the
    /// callees its sites with templates would inline, to
    /// `inline::max_depth`; `seen`: the functions looked at already.
    /// Clears the marks: a site counts again only if it runs without a
    /// template again.
    fn waiting_templates(
        &self,
        func: usize,
        depth: usize,
        seen: &mut Vec<usize>,
        out: &mut Vec<*const rt::CallSite>,
    ) {
        let Some(sites) = self.calls.get(func) else {
            return;
        };
        if seen.contains(&func) {
            return;
        }
        seen.push(func);
        for s in sites.iter() {
            if !s.is_ready() {
                if s.waiting.replace(0) > 0 {
                    out.push(std::ptr::from_ref(s));
                }
            } else if depth < inline::max_depth() {
                if s.captures.get() == 1 {
                    self.waiting_templates(s.func.get() as usize, depth + 1, seen, out);
                } else {
                    let funcs: Vec<u32> = s.targets.borrow().iter().map(|t| t.func).collect();
                    for f in funcs {
                        self.waiting_templates(f as usize, depth + 1, seen, out);
                    }
                }
            }
        }
    }

    /// Registers the virtual-frames descriptors of the calls out of inlined
    /// tree `c` with lazy frames (design-jsir.md §14.25): `path` holds the
    /// frames of the inlined calls around it (outermost first), `argc` is
    /// the argument count of the call of `c`, `keep` the inlined code
    /// blocks.
    fn register_lazy(
        &self,
        c: &inline::InlineCall,
        argc: u32,
        path: &mut Vec<oxide_js_vm::jit::VirtualFrame>,
        keep: &[Rc<CodeBlock>],
    ) {
        let Some(code) = keep
            .iter()
            .find(|k| Rc::as_ptr(k) as usize == c.code_addr)
            .cloned()
        else {
            return;
        };
        let at = path.last().map_or(0, |l| l.at + 1 + l.argc);
        let level = |pc: usize| oxide_js_vm::jit::VirtualFrame {
            code: code.clone(),
            pc: pc + 1,
            construct: c.new_site != 0,
            argc,
            at,
        };
        for l in &c.lazy {
            let mut levels = path.clone();
            levels.push(level(l.pc));
            let id = self.virtuals.register(levels);
            l.desc.store(id, std::sync::atomic::Ordering::Relaxed);
        }
        for (p, _, nc) in &c.nested {
            path.push(level(*p));
            let n = match nc.via {
                inline::Via::Call => call_argc(&c.src.insns[*p]),
                inline::Via::Getter { .. } => 0,
                inline::Via::Setter { .. } => 1,
                inline::Via::Apply => argc,
                inline::Via::CallFn => call_argc(&c.src.insns[*p]).saturating_sub(1),
            };
            self.register_lazy(nc, n, path, keep);
            path.pop();
        }
        for a in &c.alts {
            self.register_lazy(a, argc, path, keep);
        }
    }

    /// The call through call site `site` inlined at `depth` (1: a call of
    /// the compiled function), with its callee's calls in turn, if the
    /// callee qualifies and fits `budget`; `chain` holds the code blocks
    /// of the calls around it (no recursion), `keep` receives the callee
    /// code blocks (compiled code embeds their addresses), `why` the
    /// reasons of refusals.
    #[allow(clippy::too_many_arguments)]
    fn inline_one(
        &self,
        site: Option<&rt::CallSite>,
        o: &rt::ObjLayout,
        vm: &Vm,
        depth: usize,
        chain: &mut Vec<*const CodeBlock>,
        budget: &mut usize,
        keep: &mut Vec<Rc<CodeBlock>>,
        why: &mut InlineRefusals,
    ) -> Option<std::sync::Arc<inline::InlineCall>> {
        let site = site?;
        if !site.is_ready() {
            why.add("no template");
            if site.waited.get() && stats_enabled() {
                // It ran without one while its callee had no code yet.
                why.add("no template: waited");
            }
            return None;
        }
        if site.captures.get() != 1 {
            return self.inline_poly(site, o, vm, depth, chain, budget, keep, why);
        }
        let callee = site.callee.borrow().clone()?;
        let func = site.func.get() as usize;
        let code_word = site.template_word(o.f.frame_code / 8);
        self.inline_code(
            callee,
            func,
            code_word,
            0,
            o,
            vm,
            depth,
            chain,
            budget,
            keep,
            why,
            inline::Via::Call,
        )
    }

    /// A polymorphic call site's callees inlined at `depth` (design-jsir.md
    /// §5.3, [`inline::poly`]): those of its recorded targets that qualify
    /// (at most [`inline::INLINE_POLY_MAX_INSNS`] instructions each), the
    /// most frequent first, the others as its `alts`; see
    /// [`Inner::inline_one`].
    #[allow(clippy::too_many_arguments)]
    fn inline_poly(
        &self,
        site: &rt::CallSite,
        o: &rt::ObjLayout,
        vm: &Vm,
        depth: usize,
        chain: &mut Vec<*const CodeBlock>,
        budget: &mut usize,
        keep: &mut Vec<Rc<CodeBlock>>,
        why: &mut InlineRefusals,
    ) -> Option<std::sync::Arc<inline::InlineCall>> {
        let mut targets = site.targets.borrow().clone();
        if !(inline::stage_c() && inline::poly()) || site.poly_overflow.get() || targets.len() < 2 {
            why.add("polymorphic");
            return None;
        }
        targets.sort_by_key(|t| std::cmp::Reverse(t.count));
        let mut arms = Vec::new();
        for t in targets {
            if t.code.insns.len() > inline::INLINE_POLY_MAX_INSNS {
                why.add("polymorphic: size");
                continue;
            }
            if let Some(c) = self.inline_code(
                t.code,
                t.func as usize,
                t.code_word,
                0,
                o,
                vm,
                depth,
                chain,
                budget,
                keep,
                why,
                inline::Via::Call,
            ) {
                arms.push(c);
            }
        }
        let mut arms = arms.into_iter();
        let first = arms.next()?;
        // A tree just made: its only reference.
        let mut first = std::sync::Arc::try_unwrap(first).ok()?;
        first.alts = arms.collect();
        if stats_enabled() {
            why.add(if first.alts.is_empty() {
                "polymorphic: one arm inlined"
            } else {
                "polymorphic: arms inlined"
            });
        }
        Some(std::sync::Arc::new(first))
    }

    /// The `New` at `pc` of `code` (function index `func`) run inline at
    /// `depth` (`ConstructKnown`, design-jsir.md §14.24), if the code's
    /// feedback recorded one constructor that qualifies; see
    /// [`Inner::inline_one`].
    #[allow(clippy::too_many_arguments)]
    fn inline_new(
        &self,
        code: &CodeBlock,
        func: usize,
        pc: usize,
        o: &rt::ObjLayout,
        vm: &Vm,
        depth: usize,
        chain: &mut Vec<*const CodeBlock>,
        budget: &mut usize,
        keep: &mut Vec<Rc<CodeBlock>>,
        why: &mut InlineRefusals,
    ) -> Option<std::sync::Arc<inline::InlineCall>> {
        use oxide_js_bytecode::code::{Insn, JitInfo};
        let Insn::New { callee, args, argc } = code.insns[pc] else {
            return None;
        };
        let bits = match code.jit.new_target(pc) {
            None => {
                why.add("new: no target");
                return None;
            }
            Some(JitInfo::NEW_POLY) => {
                why.add("new: polymorphic");
                return None;
            }
            Some(b) => b,
        };
        let Some(ctor) = vm.jit_new_target_code(bits) else {
            why.add("new: not a constructor");
            return None;
        };
        let state = ctor.jit.state.get();
        if state == 0 || state == JitInfo::FAILED || (state >> 32) as u32 != self.jit_id {
            why.add("no template");
            return None;
        }
        let code_word = rt::code_word(&ctor);
        let site = {
            let mut m = self.new_sites.borrow_mut();
            let s = m.entry((func as u32, pc as u32)).or_insert_with(|| {
                Box::new(rt::CallSite::new(oxide_js_vm::jit::JitCallOp {
                    pc: pc as u32,
                    callee,
                    this: callee,
                    args,
                    argc,
                }))
            });
            std::ptr::from_ref::<rt::CallSite>(s) as i64
        };
        self.ctor_hint.set(Some(bits));
        self.inline_code(
            ctor,
            state as u32 as usize,
            code_word,
            site,
            o,
            vm,
            depth,
            chain,
            budget,
            keep,
            why,
            inline::Via::Call,
        )
    }

    /// The functions the call out of inlined code at pc `pc` of function
    /// `func` forwarded to through `apply` or `call` (design-jsir.md
    /// §14.26): those its frame templates recorded (`rt::LazySites`), those
    /// the inlined callee's own call site `site` captured (`call`) and
    /// those the interpreter recorded (`apply`: handle bits), merged by
    /// code; and whether there were more than [`rt::POLY_TARGETS`].
    fn forward_targets(
        &self,
        func: usize,
        pc: usize,
        site: Option<&rt::CallSite>,
        recorded: Option<(Vec<u64>, bool)>,
        vm: &Vm,
    ) -> (Vec<rt::CallTarget>, bool) {
        use oxide_js_bytecode::code::JitInfo;
        let (mut out, mut overflow) = self
            .lazy_sites
            .borrow()
            .get(&(func as u32, pc as u32))
            .map_or((Vec::new(), false), |g| g.targets());
        let mut add =
            |t: rt::CallTarget| match out.iter_mut().find(|e| Rc::ptr_eq(&e.code, &t.code)) {
                Some(e) => e.count = e.count.saturating_add(t.count),
                None => out.push(t),
            };
        if let Some(s) = site {
            overflow |= s.poly_overflow.get();
            for t in s.targets.borrow().iter() {
                add(t.clone());
            }
        }
        if let Some((bits, more)) = recorded {
            overflow |= more;
            for b in bits {
                let Some(code) = vm.jit_function_code(b) else {
                    continue;
                };
                let state = code.jit.state.get();
                if state == 0 || state == JitInfo::FAILED || (state >> 32) as u32 != self.jit_id {
                    continue;
                }
                let code_word = rt::code_word(&code);
                add(rt::CallTarget {
                    code,
                    code_word,
                    func: state as u32,
                    count: 1,
                });
            }
        }
        overflow |= out.len() > rt::POLY_TARGETS;
        (out, overflow)
    }

    /// The function register `f` holds at the `CallApplyArgs` at pc `pc` of
    /// `code` (function `func`) when it was loaded as `this.<name>` just
    /// before (`LdaThisArg`, `Star`, `GetNamed`, `Star`) and the code runs
    /// for `new ctor(...)` (`ctor`: handle bits): `ctor.prototype`'s `name`
    /// (design-jsir.md §14.26), as a call target.
    fn method_of_receivers(
        &self,
        code: &CodeBlock,
        func: usize,
        pc: usize,
        f: u32,
        ctor: u64,
        vm: &Vm,
    ) -> Option<rt::CallTarget> {
        use oxide_js_bytecode::code::{Insn, JitInfo};
        // The last write of `f` before `pc`: `GetNamed { obj, name }; Star f`.
        let w = (0..pc).rev().find(|&q| {
            let mut wr = Vec::new();
            opt::writes(&code.insns[q], &mut wr);
            wr.contains(&f)
        })?;
        if code.insns[w] != Insn::Star(f) || w == 0 {
            return None;
        }
        let Insn::GetNamed { obj, name, .. } = code.insns[w - 1] else {
            return None;
        };
        // `obj` holds `this`: its last write before is `LdaThisArg; Star obj`.
        let d = (0..w - 1).rev().find(|&q| {
            let mut wr = Vec::new();
            opt::writes(&code.insns[q], &mut wr);
            wr.contains(&obj)
        })?;
        if code.insns[d] != Insn::Star(obj) || d == 0 || code.insns[d - 1] != Insn::LdaThisArg {
            return None;
        }
        // No jump between the loads and the call.
        if code.insns[d..pc]
            .iter()
            .any(|i| codegen::target(i).is_some())
        {
            return None;
        }
        let name_word = *self.pools.get(func)?.get(name as usize)?;
        let fb = vm.jit_proto_method(ctor, name_word)?;
        let target = vm.jit_function_code(fb)?;
        let state = target.jit.state.get();
        if state == 0 || state == JitInfo::FAILED || (state >> 32) as u32 != self.jit_id {
            return None;
        }
        let code_word = rt::code_word(&target);
        Some(rt::CallTarget {
            code: target,
            code_word,
            func: state as u32,
            count: 1,
        })
    }

    /// The functions a call out of inlined code forwarded to through
    /// `apply` or `call` (`via`, [`Inner::forward_targets`]), inlined at
    /// `depth` behind guards (design-jsir.md §14.26): the most frequent
    /// first, the others as its `alts` (at most
    /// [`inline::INLINE_POLY_MAX_INSNS`] instructions each when there are
    /// several); see [`Inner::inline_one`].
    #[allow(clippy::too_many_arguments)]
    fn inline_forward(
        &self,
        (mut targets, overflow): (Vec<rt::CallTarget>, bool),
        via: inline::Via,
        o: &rt::ObjLayout,
        vm: &Vm,
        depth: usize,
        chain: &mut Vec<*const CodeBlock>,
        budget: &mut usize,
        keep: &mut Vec<Rc<CodeBlock>>,
        why: &mut InlineRefusals,
    ) -> Option<std::sync::Arc<inline::InlineCall>> {
        if overflow || targets.is_empty() {
            why.add("forwarded: no targets or more than four");
            return None;
        }
        targets.sort_by_key(|t| std::cmp::Reverse(t.count));
        let poly = targets.len() > 1;
        let mut arms = Vec::new();
        for t in targets {
            if poly && t.code.insns.len() > inline::INLINE_POLY_MAX_INSNS {
                why.add("forwarded: size");
                continue;
            }
            if let Some(c) = self.inline_code(
                t.code,
                t.func as usize,
                t.code_word,
                0,
                o,
                vm,
                depth,
                chain,
                budget,
                keep,
                why,
                via,
            ) {
                arms.push(c);
            }
        }
        let mut arms = arms.into_iter();
        let first = arms.next()?;
        let mut first = std::sync::Arc::try_unwrap(first).ok()?;
        first.alts = arms.collect();
        if stats_enabled() {
            why.add(if via == inline::Via::Apply {
                "apply target inlined"
            } else {
                "call target inlined"
            });
        }
        Some(std::sync::Arc::new(first))
    }

    /// The getter (`setter`: the setter) of the plain site `cache` at
    /// address `site`, inlined at `depth` (design-jsir.md §14.26), if the
    /// site resolves to a prototype accessor that is a bytecode function
    /// compiled by this backend and qualifies; see [`Inner::inline_one`].
    #[allow(clippy::too_many_arguments)]
    fn inline_accessor(
        &self,
        cache: &oxide_js_bytecode::code::InlineCache,
        site: i64,
        setter: bool,
        o: &rt::ObjLayout,
        vm: &Vm,
        depth: usize,
        chain: &mut Vec<*const CodeBlock>,
        budget: &mut usize,
        keep: &mut Vec<Rc<CodeBlock>>,
        why: &mut InlineRefusals,
    ) -> Option<std::sync::Arc<inline::InlineCall>> {
        use oxide_js_bytecode::code::JitInfo;
        let Some(code) = vm.jit_site_accessor(cache, setter) else {
            why.add("accessor: not a prototype bytecode accessor");
            return None;
        };
        let state = code.jit.state.get();
        if state == 0 || state == JitInfo::FAILED || (state >> 32) as u32 != self.jit_id {
            why.add("accessor: no baseline code");
            return None;
        }
        let d = oxide_js_vm::ic::head_depth(cache.0[0].get()) as u8;
        let via = if setter {
            inline::Via::Setter { site, depth: d }
        } else {
            inline::Via::Getter { site, depth: d }
        };
        let code_word = rt::code_word(&code);
        let r = self.inline_code(
            code,
            state as u32 as usize,
            code_word,
            0,
            o,
            vm,
            depth,
            chain,
            budget,
            keep,
            why,
            via,
        );
        if r.is_some() && stats_enabled() {
            why.add(if setter {
                "setter inlined"
            } else {
                "getter inlined"
            });
        }
        r
    }

    /// Callee `callee` (backend function index `func`, code pointer
    /// `code_word`; `new_site`: the `New`'s site of a `new`, 0 for a call)
    /// inlined at `depth` with its own calls in turn; see
    /// [`Inner::inline_one`].
    #[allow(clippy::too_many_arguments)]
    fn inline_code(
        &self,
        callee: Rc<CodeBlock>,
        func: usize,
        code_word: u64,
        new_site: i64,
        o: &rt::ObjLayout,
        vm: &Vm,
        depth: usize,
        chain: &mut Vec<*const CodeBlock>,
        budget: &mut usize,
        keep: &mut Vec<Rc<CodeBlock>>,
        why: &mut InlineRefusals,
        via: inline::Via,
    ) -> Option<std::sync::Arc<inline::InlineCall>> {
        use oxide_js_bytecode::code::Insn;
        let ctor_hint = self.ctor_hint.take();
        let (Some(pool), Some(slot)) = (self.pools.get(func), self.slots.get(func)) else {
            why.add("no slot");
            return None;
        };
        let stage_c = inline::stage_c();
        let deopts = if stage_c { slot.inline_deopts.get() } else { 0 };
        if deopts >= inline::max_inline_deopts() {
            why.add("deopted");
            return None;
        }
        if chain.contains(&Rc::as_ptr(&callee)) {
            why.add("recursive");
            return None;
        }
        let soft = deopts > 0;
        let mut src = codegen::Source::new(&callee);
        src.compact = vm.jit_compact_objects();
        src.follow_forwarded = vm.jit_compact_forwarded();
        if layout_checks_enabled() {
            src.layouts = layout_candidates(&src, vm);
        }
        let class = match inline::classify(
            &callee,
            &src,
            soft,
            new_site != 0,
            matches!(via, inline::Via::Getter { .. } | inline::Via::Setter { .. }),
        ) {
            Ok(c) => c,
            Err(w) => {
                why.add(w);
                return None;
            }
        };
        let size = callee.insns.len();
        if size > *budget {
            why.add("budget");
            return None;
        }
        *budget -= size;
        if stable_shapes_enabled() && !soft {
            src.stable = stable_candidates(&src, vm);
        }
        let mut nested = Vec::new();
        let mut lazy = Vec::new();
        let deeper = depth < inline::max_depth();
        if stage_c && (deeper || inline::lazy_frames()) {
            chain.push(Rc::as_ptr(&callee));
            let sites = self.calls.get(func);
            let mut k = 0;
            for (p, insn) in callee.insns.iter().enumerate() {
                if matches!(*insn, Insn::New { .. }) && inline::value_ops() {
                    if deeper
                        && let Some(nc) = self.inline_new(
                            &callee,
                            func,
                            p,
                            o,
                            vm,
                            depth + 1,
                            chain,
                            budget,
                            keep,
                            why,
                        )
                    {
                        nested.push((p, nc.new_site, nc));
                    }
                    continue;
                }
                if !matches!(*insn, Insn::Call { .. }) {
                    continue;
                }
                let s = sites.and_then(|c| c.get(k));
                k += 1;
                let Some(s) = s else {
                    continue;
                };
                // A site that calls through `call` names the function called,
                // not the callee register's: forwarded below instead.
                let inlined = if deeper
                    && !s.through.get()
                    && let Some(nc) =
                        self.inline_one(Some(s), o, vm, depth + 1, chain, budget, keep, why)
                {
                    nested.push((p, std::ptr::from_ref(s) as i64, nc));
                    true
                } else {
                    false
                };
                // An inlined call's guard failing also calls with lazy frames.
                let ways = inline::lazy_ways();
                if inline::lazy_frames()
                    && s.is_ready()
                    && (inlined || ways > 0 || s.captures.get() == 1)
                {
                    // Not inlined: called with lazy inlined frames, from
                    // the site's frame template (design-jsir.md §14.25) or
                    // from templates of its own (§14.26).
                    let (site, group_through) = if ways > 0 {
                        self.lazy_group(func, p)
                    } else {
                        (std::ptr::from_ref(s) as i64, false)
                    };
                    // `f.call(x, ...)`: forwarded to `f` (design-jsir.md
                    // §14.26), the callee's frame from a template of its own.
                    let through = s.through.get() || group_through;
                    let call_fn = if through
                        && ways > 0
                        && inline::lazy_call_through()
                        && call_argc(insn) > 0
                    {
                        vm.jit_builtin("Function.prototype", "call")
                    } else {
                        None
                    };
                    if call_fn.is_some()
                        && deeper
                        && inline::inline_forwarded()
                        && let Some(nc) = self.inline_forward(
                            self.forward_targets(func, p, Some(s), None, vm),
                            inline::Via::CallFn,
                            o,
                            vm,
                            depth + 1,
                            chain,
                            budget,
                            keep,
                            why,
                        )
                    {
                        nested.push((p, 0, nc));
                    }
                    let wasm = self.lazy_wasm(func, p, ways, Some(s), None, vm);
                    lazy.push(inline::LazyCall {
                        pc: p,
                        site,
                        desc: std::sync::atomic::AtomicU32::new(0),
                        ways: ways as u8,
                        call_fn,
                        wasm,
                    });
                }
            }
            chain.pop();
        }
        if stage_c && inline::lazy_accessors() {
            // Accessor sites: the accessor runs with lazy inlined frames.
            chain.push(Rc::as_ptr(&callee));
            for (p, insn) in callee.insns.iter().enumerate() {
                let (Insn::GetNamed { ic, .. } | Insn::SetNamed { ic, .. }) = *insn else {
                    continue;
                };
                // Every load (a miss of its value operation does `[[Get]]` with
                // the frames described); stores only at accessor sites.
                let accessor = inline::rule(&src, p, soft, false) == inline::Rule::Generic
                    && inline::accessor_kind(src.ic_kind(ic));
                // A prototype getter or setter: its body inline behind a
                // guard on the function (design-jsir.md §14.26).
                if accessor
                    && deeper
                    && inline::inline_accessors()
                    && let (Some(site), Some(cache)) =
                        (src.ic_addr(ic), callee.ics.get(ic as usize))
                {
                    let setter = matches!(*insn, Insn::SetNamed { .. });
                    if let Some(nc) = self.inline_accessor(
                        cache,
                        site,
                        setter,
                        o,
                        vm,
                        depth + 1,
                        chain,
                        budget,
                        keep,
                        why,
                    ) {
                        nested.push((p, 0, nc));
                    }
                }
                // Every load (a miss does `[[Get]]` with the frames
                // described) and store (`[[Set]]`, design-jsir.md §14.26).
                if (accessor || inline::lazy_stores() || matches!(*insn, Insn::GetNamed { .. }))
                    && let Some(site) = src.ic_addr(ic)
                {
                    lazy.push(inline::LazyCall {
                        pc: p,
                        site,
                        desc: std::sync::atomic::AtomicU32::new(0),
                        ways: 0,
                        call_fn: None,
                        wasm: None,
                    });
                }
            }
            chain.pop();
        }
        // `f.apply(x, arguments)`: a call of `f` with the inlined frame's
        // arguments and lazy frames, through a call site of its own.
        let apply_fn = if stage_c && inline::lazy_apply() {
            vm.jit_builtin("Function.prototype", "apply")
        } else {
            None
        };
        if apply_fn.is_some() {
            for (p, insn) in callee.insns.iter().enumerate() {
                let Insn::CallApplyArgs {
                    callee: cr,
                    this,
                    args,
                    ..
                } = *insn
                else {
                    continue;
                };
                let ways = inline::lazy_ways();
                let site = if ways > 0 {
                    self.lazy_group(func, p).0
                } else {
                    let mut m = self.new_sites.borrow_mut();
                    let s = m.entry((func as u32, p as u32)).or_insert_with(|| {
                        Box::new(rt::CallSite::new(oxide_js_vm::jit::JitCallOp {
                            pc: p as u32,
                            callee: cr,
                            this,
                            args,
                            argc: 0,
                        }))
                    });
                    std::ptr::from_ref::<rt::CallSite>(s) as i64
                };
                if deeper && inline::inline_forwarded() {
                    chain.push(Rc::as_ptr(&callee));
                    let mut targets =
                        self.forward_targets(func, p, None, callee.jit.apply_targets(p), vm);
                    if (targets.1 || targets.0.is_empty())
                        && let Some(bits) = ctor_hint
                        && let Some(t) = self.method_of_receivers(&callee, func, p, this, bits, vm)
                    {
                        // A constructor run inline: `this.m.apply(this,
                        // arguments)` most likely calls its prototype's `m`.
                        targets = (vec![t], false);
                    }
                    if let Some(nc) = self.inline_forward(
                        targets,
                        inline::Via::Apply,
                        o,
                        vm,
                        depth + 1,
                        chain,
                        budget,
                        keep,
                        why,
                    ) {
                        nested.push((p, 0, nc));
                    }
                    chain.pop();
                }
                // A `CallApplyArgs` that forwarded to JavaScript functions
                // keeps the generic path.
                let apply = callee
                    .jit
                    .apply_targets(p)
                    .is_none_or(|t| t.0.is_empty() && !t.1)
                    .then(|| callee.jit.apply_native(p))
                    .flatten();
                let wasm = self.lazy_wasm(func, p, ways, None, apply, vm);
                lazy.push(inline::LazyCall {
                    pc: p,
                    site,
                    desc: std::sync::atomic::AtomicU32::new(0),
                    ways: ways as u8,
                    call_fn: None,
                    wasm,
                });
            }
        }
        let math: Vec<(usize, opt::MathCall)> = self
            .math_calls(func, &src, vm)
            .into_iter()
            .filter(|&(p, _)| !nested.iter().any(|n| n.0 == p))
            .collect();
        let ic = inline::InlineCall {
            src,
            code_word,
            new_site,
            pool: pool.as_ptr() as i64,
            this_object: class.this_object,
            slot: std::ptr::from_ref::<rt::OptSlot>(slot) as i64,
            soft,
            math,
            leaf: !stage_c,
            nested,
            lazy,
            code_addr: Rc::as_ptr(&callee) as usize,
            alts: Vec::new(),
            apply_fn,
            via,
            recv: ctor_hint
                .filter(|_| new_site != 0)
                .and_then(|b| vm.jit_receiver_shape(b)),
        };
        if ic.generic() > inline::max_generic() {
            why.add("run by the VM");
            if stats_enabled() {
                let mut kinds = Vec::new();
                ic.generic_kinds(&mut kinds);
                for k in kinds {
                    why.add(k);
                }
            }
            *budget += ic.size();
            return None;
        }
        keep.push(callee);
        Some(std::sync::Arc::new(ic))
    }

    /// The address of the frame templates of the call out of inlined code
    /// at pc `pc` of function `func` (`rt::LazySites`, design-jsir.md
    /// §14.26), made on first use, and whether it called through another
    /// function (`rt::CallSite::through`).
    /// The WebAssembly function the call out of inlined code at pc `pc` of
    /// function `func` calls directly (`ir::Op::CallWasm`), if any: the
    /// site made for it (the first way of its `rt::LazySites` with `ways`
    /// templates, else the site made for a `CallApplyArgs`), the callee's
    /// own baseline site `baseline` (a `Call`) or the built-in its
    /// `CallApplyArgs` forwarded to (`apply`, a raw word) saw one whose
    /// signature the direct path handles, no frame template of a JavaScript
    /// callee was captured there, and no direct call there deoptimized
    /// before (`inline::WASM_OFF`).
    fn lazy_wasm(
        &self,
        func: usize,
        pc: usize,
        ways: usize,
        baseline: Option<&rt::CallSite>,
        apply: Option<u64>,
        vm: &Vm,
    ) -> Option<inline::WasmTarget> {
        #[cfg(feature = "wasm")]
        {
            if !inline::wasm_calls() || inline::WASM_OFF.with(std::cell::Cell::get) {
                return None;
            }
            if baseline.is_some_and(rt::CallSite::is_ready) {
                return None;
            }
            let key = (func as u32, pc as u32);
            let own = if ways > 0 {
                let m = self.lazy_sites.borrow();
                let g = m.get(&key)?;
                if g.ways.iter().any(rt::CallSite::is_ready) {
                    return None;
                }
                g.ways[0].wasm.target()
            } else {
                let m = self.new_sites.borrow();
                match m.get(&key) {
                    Some(s) if s.is_ready() => return None,
                    Some(s) => s.wasm.target(),
                    None => None,
                }
            };
            let (word, f, realm) = own
                .or_else(|| baseline.and_then(|s| s.wasm.target()))
                .or_else(|| {
                    let w = apply?;
                    let (f, realm) = wasm::jscall::direct_of_word(vm, w)?;
                    Some((w, f, realm))
                })?;
            let sig = wasm::jscall::sig_code(&f.ty);
            let mut m = self.wasm_direct.borrow_mut();
            let d = m.entry(word).or_insert_with(|| {
                Box::new(wasm::jscall::WasmDirect {
                    func: Rc::downgrade(&f),
                    realm,
                    sig,
                })
            });
            Some(inline::WasmTarget {
                word,
                site: std::ptr::from_ref::<wasm::jscall::WasmDirect>(d) as i64,
                sig: d.sig,
            })
        }
        #[cfg(not(feature = "wasm"))]
        {
            let _ = (func, pc, ways, baseline, apply, vm);
            None
        }
    }

    fn lazy_group(&self, func: usize, pc: usize) -> (i64, bool) {
        let mut m = self.lazy_sites.borrow_mut();
        let g = m
            .entry((func as u32, pc as u32))
            .or_insert_with(|| Box::new(rt::LazySites::new()));
        (
            std::ptr::from_ref::<rt::LazySites>(g) as i64,
            g.ways[0].through.get(),
        )
    }

    /// Cancels the queued optimized compilations that are no longer wanted
    /// (design-jsir.md §14.27, with `worker::queue_policy`): the code block
    /// is gone, the slot is no longer waiting for this compilation, the
    /// realm that asked was detached (with `vm`), or the function went cold
    /// while it waited (`queue_cold_ms`). Looks at most once a millisecond.
    fn cancel_unwanted(&mut self, vm: Option<&Vm>) {
        if self.opt_pending.is_empty() || !worker::queue_policy() {
            return;
        }
        let now = std::time::Instant::now();
        if now - self.scanned < std::time::Duration::from_millis(1) {
            return;
        }
        self.scanned = now;
        let cold = queue_cold_ms();
        for (&f, p) in &mut self.opt_pending {
            if p.cancelled.is_some() {
                continue;
            }
            let why = if p.code.strong_count() == 0 {
                Some("gone")
            } else if self
                .slots
                .get(f as usize)
                .is_none_or(|s| s.state.get() != rt::OPT_COMPILING)
            {
                Some("superseded")
            } else if vm.is_some_and(|vm| vm.jit_realm_detached(p.realm)) {
                Some("detached")
            } else if cold > 0 && now - p.asked >= std::time::Duration::from_millis(cold) {
                Some("cold")
            } else {
                None
            };
            if why.is_some() {
                p.cancelled = why;
                p.ticket
                    .cancel
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    /// Installs the background compilations that finished.
    fn poll(&mut self) {
        if !oxide_js_vm::evlog::enabled() {
            return self.poll_results();
        }
        let start = std::time::Instant::now();
        let before = self.pending;
        self.poll_results();
        if self.pending < before {
            oxide_js_vm::evlog::event(
                "install",
                format_args!(
                    "jit={}\tresults={}\tpending={}\tms={:.3}",
                    self.jit_id,
                    before - self.pending,
                    self.pending,
                    oxide_js_vm::evlog::ms(start.elapsed())
                ),
            );
        }
    }

    /// See [`Self::poll`].
    fn poll_results(&mut self) {
        self.tpl_deferred();
        self.cancel_unwanted(None);
        let Some(Ok(m)) = self.module.as_mut() else {
            return;
        };
        let mut defined = Vec::new();
        let mut optimized = Vec::new();
        while let Ok(done) = self.done_rx.try_recv() {
            self.pending = self.pending.saturating_sub(1);
            let i = done.index as usize;
            if done.opt {
                let Some(OptPending {
                    id,
                    entries,
                    info,
                    deps,
                    ticket,
                    requested,
                    cancelled,
                    ..
                }) = self.opt_pending.remove(&done.index)
                else {
                    continue;
                };
                let logged = oxide_js_vm::evlog::enabled();
                if logged || matches!(stats_target(), Some(Some(_))) {
                    let state = self.slots.get(i).map_or(0, |s| s.state.get());
                    let outcome = if done.skipped {
                        cancelled.unwrap_or("skipped")
                    } else if done.code.is_none() {
                        "failed"
                    } else if state != rt::OPT_COMPILING {
                        "stale"
                    } else if cancelled.is_some() {
                        "late-cancel"
                    } else {
                        "installed"
                    };
                    let (name, insns) = info.as_ref().map_or(("?", 0), |(n, k)| (n.as_str(), *k));
                    if logged {
                        oxide_js_vm::evlog::event(
                            "opt_done",
                            format_args!(
                                "jit={}\tindex={}\toutcome={outcome}\tbytes={}\tqueued_ms={:.3}\twork_ms={:.3}\tms={:.3}\theat={}",
                                self.jit_id,
                                done.index,
                                done.code.as_ref().map_or(0, |(b, _)| b.len()),
                                oxide_js_vm::evlog::ms(done.queued),
                                oxide_js_vm::evlog::ms(done.time),
                                oxide_js_vm::evlog::ms(requested.elapsed()),
                                ticket.heat.load(Ordering::Relaxed)
                            ),
                        );
                    }
                    if matches!(stats_target(), Some(Some(_))) {
                        stats_line(&format!(
                            "oxjs-jit-opt\t{}\t{outcome}\t{insns}\t{}\t{}\t{}\t{}\t{name}",
                            unix_ms(),
                            done.queued.as_micros(),
                            done.time.as_micros(),
                            requested.elapsed().as_micros(),
                            ticket.heat.load(Ordering::Relaxed)
                        ));
                    }
                }
                if done.skipped {
                    // Cancelled before it ran: the function may ask again
                    // once it is hot again.
                    if let Some(s) = self.slots.get(i)
                        && s.state.get() == rt::OPT_COMPILING
                    {
                        s.state.set(rt::OPT_IDLE);
                        let t = i64::from(self.opt_threshold.unwrap_or(DEFAULT_OPT_THRESHOLD));
                        s.counter.set(t.max(1));
                    }
                    continue;
                }
                let tier = "jsir";
                if let Some(j) = &done.jsir {
                    let (name, insns) = info.as_ref().map_or(("?", 0), |(n, k)| (n.as_str(), *k));
                    self.jsir.record(j, name, insns);
                }
                if let Some((name, insns)) = &info {
                    let bytes = done.code.as_ref().map_or(0, |(b, _)| b.len());
                    let name = format!("{name}\t{}", if done.ir_opt { "opt" } else { "none" });
                    stats_compiled(tier, *insns, done.time, bytes, done.clif, &name);
                }
                let len = done.code.as_ref().map_or(0, |(b, _)| b.len());
                let ok = done.code.is_some_and(|(bytes, align)| {
                    m.module
                        .define_function_bytes(id, align, &bytes, &[])
                        .is_ok()
                });
                if ok {
                    self.mat_descs.extend(done.mats);
                }
                match self.slots.get(i) {
                    Some(_) if ok => optimized.push((i, id, entries, len, tier, deps)),
                    Some(s) => s.state.set(rt::OPT_DISABLED),
                    None => {}
                }
                continue;
            }
            self.phases.translate += done.translate;
            self.phases.compile += done.time.saturating_sub(done.translate);
            if let Some(f) = self.stats.as_mut().and_then(|s| s.get_mut(i)) {
                f.time = done.time;
                f.bytes = done.code.as_ref().map_or(0, |(b, _)| b.len());
                f.clif = done.clif;
                let tier = if done.clif == 0 {
                    "tpl"
                } else if f.fast {
                    "base-fast"
                } else {
                    "base"
                };
                stats_compiled(tier, f.insns, f.time, f.bytes, f.clif, &f.name);
            }
            // The template baseline builds no Cranelift IR.
            let tier = if done.clif == 0 { "tpl" } else { "base" };
            let len = done.code.as_ref().map_or(0, |(b, _)| b.len());
            let t_def = std::time::Instant::now();
            let ok = done.code.is_some_and(|(bytes, align)| {
                m.module
                    .define_function_bytes(self.ids[i], align, &bytes, &[])
                    .is_ok()
            });
            self.phases.define += t_def.elapsed();
            if ok {
                defined.push((i, len, done.translate, done.time, tier));
            } else {
                self.failed[i] = true;
            }
        }
        if defined.is_empty() && optimized.is_empty() {
            // A definition that failed after allocating left its pages
            // writable.
            self.seal();
            return;
        }
        let t_fin = std::time::Instant::now();
        let finalized = m.module.finalize_definitions();
        let now = std::time::Instant::now();
        self.phases.finalize += now - t_fin;
        self.phases.finalizes += 1;
        self.phases.finalized += defined.len() + optimized.len();
        if matches!(stats_target(), Some(Some(_))) {
            stats_line(&format!(
                "oxjs-jit-finalize	{}	{}	{}",
                unix_ms(),
                defined.len() + optimized.len(),
                (now - t_fin).as_micros()
            ));
        }
        for &(i, _, translate, time, _) in &defined {
            if let Some(t) = self.submitted.get_mut(i).and_then(Option::take) {
                let w = now - t;
                self.phases.wait += w;
                self.phases.wait_max = self.phases.wait_max.max(w);
                self.phases.waited += 1;
                let insns = self
                    .stats
                    .as_ref()
                    .and_then(|s| s.get(i))
                    .map_or(0, |f| f.insns);
                stats_installed(insns, translate, time, w);
            }
        }
        if finalized.is_err() {
            self.seal();
            for (i, ..) in defined {
                self.failed[i] = true;
            }
            for (i, _, _, _, _, _) in optimized {
                self.slots[i].state.set(rt::OPT_DISABLED);
            }
            return;
        }
        for (i, len, _, _, tier) in defined {
            self.funcs[i] = m.module.get_finalized_function(self.ids[i]);
            jitmap::code(self.jit_id, i as u32, tier, self.funcs[i], len);
        }
        for (i, id, entries, len, tier, deps) in optimized {
            let s = &self.slots[i];
            let entry = m.module.get_finalized_function(id);
            // Invalidated meanwhile (a deopt of older code) or disabled:
            // the new code still has the speculation; drop it (it never
            // ran, so it is freed now).
            if s.state.get() != rt::OPT_COMPILING {
                if let Some(a) = &self.arena {
                    a.release(entry);
                }
                continue;
            }
            self.opt_code.push((i as u32, entry, len));
            s.entries.replace(entries);
            if !s.entry.get().is_null() {
                opt_retired();
            }
            s.entry.set(entry);
            // A stable shape that broke since the snapshot: the code's
            // entry check revalidates (the epoch moved on).
            rt::Deps::installed(deps, s.entry.get());
            jitmap::code(self.jit_id, i as u32, tier, s.entry.get(), len);
            s.state.set(rt::OPT_INSTALLED);
            s.counter.set(1);
            self.opt_compiles += 1;
        }
    }

    /// See [`JitBackend::ready`].
    fn ready(&mut self, func: u32) -> Option<bool> {
        let i = func as usize;
        if self.funcs.get(i)?.is_null() && self.pending > 0 {
            self.poll();
        }
        if !self.funcs[i].is_null() {
            Some(true)
        } else if self.failed[i] {
            None
        } else {
            Some(false)
        }
    }
}

impl JitBackend for Jit {
    fn id(&self) -> u32 {
        self.id
    }

    fn tier_up_threshold(&self, threshold: u32, insns: usize) -> u32 {
        if self.tpl_on.get() {
            tpl::tier_up_threshold(threshold, insns)
        } else {
            oxide_js_vm::jit::tier_up_threshold(threshold, insns)
        }
    }

    fn compile(&self, vm: &mut Vm, code: &CodeBlock) -> Option<u32> {
        let mut inner = self.inner.borrow_mut();
        let inner = inner.as_mut()?;
        inner.sweep(self.running.get());
        inner.compile(vm, code)
    }

    fn ready(&self, func: u32) -> Option<bool> {
        let mut inner = self.inner.borrow_mut();
        let inner = inner.as_mut()?;
        inner.sweep(self.running.get());
        inner.ready(func)
    }

    fn virtual_frames(&self, id: u32) -> Option<Rc<[oxide_js_vm::jit::VirtualFrame]>> {
        self.virtuals.get(id)
    }

    fn enter(&self, vm: &mut Vm, func: u32, pc: u32) -> i64 {
        // Copy the entry point out: compiled code may re-enter the VM, which
        // may compile (borrowing `inner` mutably) or enter again.
        match self.opt_entry(func, pc).or_else(|| self.entry(func)) {
            Some(code) => rt::run(self, code, vm, pc),
            None => i64::from(pc),
        }
    }
}

impl Drop for Jit {
    fn drop(&mut self) {
        let Some(inner) = self.inner.get_mut().take() else {
            return;
        };
        inner.alive.store(false, Ordering::Relaxed);
        jitmap::line(format_args!("free\t{}", self.id));
        if ir::count::enabled() {
            ir::count::report();
        }
        if let Some(st) = &inner.stats {
            print_stats(st, &inner.failed);
            inner.phases.print(&inner.mem);
            if let Some(a) = &inner.arena {
                let (free, max, touched) = a.fragmentation();
                stats_line(&format!(
                    "oxjs-jit-stats: code arena: {touched} bytes of pages written, {free} bytes on free lists, largest free block {max} bytes"
                ));
            }
            codegen::print_histogram();
            inner.jsir.print();
            for l in rt::rt_counts(true) {
                stats_line(&format!("oxjs-jit-stats: rt {l}"));
            }
        }
        if let Some(Ok(m)) = inner.module {
            rt::free(m.module);
        }
    }
}

/// Prints what `OXJS_JIT_STATS=1` recorded: totals, the functions that
/// took longest and the names compiled more than once (different code
/// blocks with the same name: per-closure or per-evaluation copies).
fn print_stats(st: &[FuncStats], failed: &[bool]) {
    let total: std::time::Duration = st.iter().map(|f| f.time).sum();
    let insns: usize = st.iter().map(|f| f.insns).sum();
    let bytes: usize = st.iter().map(|f| f.bytes).sum();
    let clif: usize = st.iter().map(|f| f.clif).sum();
    stats_line(&format!(
        "oxjs-jit-stats: {} functions, {} instructions, {} IR instructions, {} bytes of code, {} failed, {:.1} ms compiling",
        st.len(),
        insns,
        clif,
        bytes,
        failed.iter().filter(|&&f| f).count(),
        total.as_secs_f64() * 1e3
    ));
    let mut by_time: Vec<&FuncStats> = st.iter().collect();
    by_time.sort_by_key(|f| std::cmp::Reverse(f.time));
    for f in by_time.iter().take(10) {
        stats_line(&format!(
            "oxjs-jit-stats:   {:8.2} ms {:7} insns  {}",
            f.time.as_secs_f64() * 1e3,
            f.insns,
            f.name
        ));
    }
    let mut counts: std::collections::HashMap<&str, (usize, std::time::Duration)> =
        std::collections::HashMap::new();
    for f in st {
        let e = counts.entry(f.name.as_str()).or_default();
        e.0 += 1;
        e.1 += f.time;
    }
    let mut repeated: Vec<_> = counts.into_iter().filter(|(_, (n, _))| *n > 1).collect();
    repeated.sort_by_key(|(_, (_, t))| std::cmp::Reverse(*t));
    for (name, (n, t)) in repeated.iter().take(10) {
        stats_line(&format!(
            "oxjs-jit-stats:   compiled {n}x ({:.2} ms): {name}",
            t.as_secs_f64() * 1e3
        ));
    }
}

/// Whether the JIT supports the host machine.
pub fn supported() -> bool {
    cfg!(any(target_arch = "x86_64", target_arch = "aarch64"))
        && rt::layout_ok()
        && exec_memory_works()
}

/// Installs a new [`Jit`] in `vm` that compiles code blocks after
/// `threshold` calls plus loop iterations (0: on first execution). Returns
/// false (and leaves `vm` interpreted) if the host is not supported.
pub fn install(vm: &mut Vm, threshold: u32) -> bool {
    match Jit::new() {
        Some(jit) => {
            if std::env::var_os("OXJS_JIT_NO_INLINE_OBJECTS").is_none() {
                jit.enable_inline_objects(vm);
            }
            // JSIR's root check needs a collection at every safepoint.
            if ir::root_check() {
                vm.set_gc_stress(true);
            }
            jit.set_background(threshold > 0 && std::env::var_os("OXJS_JIT_SYNC").is_none());
            jit.set_opt(opt_threshold_from_env());
            vm.set_jit(Some(Rc::new(jit)), threshold);
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests;

/// The argument count of a `Call` or `New` (0 for anything else).
fn call_argc(insn: &oxide_js_bytecode::code::Insn) -> u32 {
    use oxide_js_bytecode::code::Insn;
    match *insn {
        Insn::Call { argc, .. } | Insn::New { argc, .. } => argc,
        _ => 0,
    }
}
