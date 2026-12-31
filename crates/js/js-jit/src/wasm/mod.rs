//! The compiled tier of WebAssembly (`oxide-js-wasm`'s [`Backend`]).
//!
//! The tier compiles every defined function it supports (all code on
//! numbers and `v128` values: no reference values or multiple memories,
//! which stay interpreted; `OXJS_WASM_SIMD_JIT=0` leaves functions using
//! `v128` to the interpreter too), translated from the validated internal
//! code (`codegen`) and compiled by Cranelift, together with an entry
//! trampoline per function. By default creating a module compiles
//! nothing: functions are compiled in the background and when first
//! called, and installed as they become ready (`lazy`);
//! `OXJS_WASM_LAZY=0` compiles them all when the module is created, on
//! scoped worker threads in parallel. The machine code of a module lives
//! in its own executable memory, freed when the module and all its
//! instances are gone. See `rt` for the runtime side.
//!
//! Memories the tier creates ([`Backend::new_memory`]) are address-space
//! reservations with guard pages on x86-64 Windows and Linux (`guard`),
//! and modules are compiled for them: accesses with offsets below 2 GiB
//! are not bounds-checked, an out-of-bounds one faults and becomes a trap.
//! An instance whose memory is not guarded (`OXJS_WASM_GUARD_PAGES=0`,
//! past the reservation budget, other hosts) runs a variant of the module
//! compiled with bounds checks. `rt` and `guard` hold the tier's `unsafe`
//! code.

mod codegen;
// Hosts without guard pages have no fault handler to look accesses up.
#[cfg_attr(
    not(all(target_arch = "x86_64", any(windows, target_os = "linux"))),
    allow(dead_code)
)]
mod guard;
pub(crate) mod jscall;
mod lazy;
mod rt;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::Function;
use cranelift_codegen::isa::{CallConv, OwnedTargetIsa};
use cranelift_frontend::FunctionBuilderContext;
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Module};
use oxide_js_vm::object::ExternalBytes;
use oxide_js_wasm::runtime::{InstanceRt, ModuleRt};
use oxide_js_wasm::{Backend, CompiledInstance, CompiledModule};

/// The Cranelift tier for WebAssembly, or `None` if the host is not
/// supported (or may not run generated code).
pub fn backend() -> Option<Rc<dyn Backend>> {
    if !crate::supported() {
        return None;
    }
    Some(Rc::new(WasmJit {
        mode: if lazy::enabled() {
            Mode::Lazy {
                threads: lazy::threads(),
                interpreted: lazy::INTERPRETED_CALLS,
            }
        } else {
            Mode::Eager
        },
    }))
}

/// How a module's functions are compiled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// All of them when the module is created.
    Eager,
    /// When first called (functions without loops: after `interpreted`
    /// interpreted calls), and by `threads` background threads (if any).
    Lazy { threads: usize, interpreted: u8 },
}

/// The backend (stateless: each module gets its own code memory).
#[derive(Debug)]
struct WasmJit {
    mode: Mode,
}

/// The compiled code of one module (one variant: guarded or not).
pub(crate) struct CompiledWasm {
    /// The executable memory (and the functions installed in it).
    jit: RefCell<Option<JITModule>>,
    /// The arena behind `jit` (lazy code: installations come in batches).
    arena: Option<crate::rt::ArenaHandle>,
    /// Entry of each defined function (null: interpreted; lazy code not
    /// installed yet: the lazy thunk of its type, or null before the first
    /// installation). Compiled code reads this table (`rt::WasmCtx`).
    entries: Box<[Cell<*const u8>]>,
    /// Entry trampoline of each defined function (null as above).
    trampolines: Box<[Cell<*const u8>]>,
    /// Compiled for a guarded memory 0 (see `guard`): accesses with small
    /// offsets are not bounds-checked.
    guarded: bool,
    /// Where the unchecked accesses are (`guarded`).
    code_map: guard::CodeMap,
    /// Lazy code: the functions still to install.
    lazy: Option<LazyCode>,
}

/// State of the lazy thunks of a module (see `codegen::lazy_thunk`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Thunks {
    /// Not made yet (nothing is installed).
    None,
    /// Every function table entry not installed is its type's thunk.
    Ready,
    /// They could not be made: nothing is installed, everything is
    /// interpreted.
    Failed,
}

/// The VM-thread side of lazily compiled code.
struct LazyCode {
    job: Arc<lazy::Job>,
    /// Compilation contexts of the VM thread (functions it compiles itself
    /// because they were called before the pool compiled them).
    contexts: RefCell<Option<(Context, FunctionBuilderContext)>>,
    /// Per function: interpreted calls so far, or [`LOOPS`] for a function
    /// with a loop (compiled when first called), 0 if not known yet.
    calls: Box<[Cell<u8>]>,
    /// Calls of a function without loops interpreted before the VM thread
    /// compiles it.
    interpreted: u8,
    /// Background threads compile the module (baseline code is upgraded
    /// only then).
    pool: bool,
    /// When pool results were last installed.
    last_install: Cell<std::time::Instant>,
    thunks: Cell<Thunks>,
    stats: RefCell<LazyStats>,
}

/// `OXJS_WASM_JIT_STATS=1`: what the VM thread did for lazy code.
#[derive(Default)]
struct LazyStats {
    interpreted: usize,
    baseline: usize,
    compiled_here: usize,
    compile_time: std::time::Duration,
    waits: usize,
    wait_time: std::time::Duration,
    from_pool: usize,
    installs: usize,
    install_time: std::time::Duration,
}

impl std::fmt::Debug for CompiledWasm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledWasm")
            .field("functions", &self.entries.len())
            .finish()
    }
}

impl Drop for CompiledWasm {
    fn drop(&mut self) {
        if let Some(l) = &self.lazy {
            l.job.abandon();
            if stats::on() {
                let s = l.stats.borrow();
                let ms = |d: std::time::Duration| d.as_secs_f64() * 1e3;
                eprintln!(
                    "wasm jit lazy: {} of {} functions installed: {} compiled on the VM thread \
                     ({:.1} ms), {} from the pool; {} waits ({:.1} ms); {} installations \
                     ({:.1} ms)",
                    self.trampolines
                        .iter()
                        .filter(|t| !t.get().is_null())
                        .count(),
                    self.trampolines.len(),
                    s.compiled_here,
                    ms(s.compile_time),
                    s.from_pool,
                    s.waits,
                    ms(s.wait_time),
                    s.installs,
                    ms(s.install_time),
                );
            }
        }
        if let Some(m) = self.jit.get_mut().take() {
            rt::free(m);
        }
    }
}

impl CompiledWasm {
    /// Whether function `i` is installed.
    fn installed(&self, i: usize) -> bool {
        self.trampolines.get(i).is_some_and(|t| !t.get().is_null())
    }

    /// Installs what the background pool compiled, in batches: every
    /// installation changes page protections and flushes the processors'
    /// write buffers, which costs far more than copying a function, so
    /// results wait in the mailbox until [`POOL_BATCH`] of them are there,
    /// [`POOL_BATCH_INTERVAL`] has passed since the last batch, or the
    /// pool has nothing left to compile for the module (or one of them is
    /// called, see [`CompiledWasm::ensure`]).
    fn take_pool_batch(&self) {
        if let Some(l) = &self.lazy {
            let n = l.job.pending();
            if n >= POOL_BATCH
                || (n > 0
                    && (l.job.exhausted() || l.last_install.get().elapsed() >= POOL_BATCH_INTERVAL))
            {
                self.install_with_pool_results(Vec::new());
            }
        }
    }

    /// Installs `own` (functions the VM thread compiled) together with
    /// everything in the pool's mailbox, as one batch.
    #[inline(never)]
    fn install_with_pool_results(&self, mut own: Vec<(usize, Code, Code)>) {
        let Some(l) = &self.lazy else {
            return;
        };
        if l.job.pending() > 0 {
            l.last_install.set(std::time::Instant::now());
            let r = l.job.take_results();
            l.stats.borrow_mut().from_pool += r.len();
            own.extend(r);
        }
        if !own.is_empty() {
            self.install(own);
        }
    }

    /// The entry trampoline of function `i`, compiling and installing it
    /// first if it is lazy code not installed yet. Null if it is not
    /// compiled (it failed to compile, or the tier does not support it).
    ///
    /// Every entry from the runtime passes here, also in recursion through
    /// the helpers, so the common case (installed) stays small and the
    /// rest lives in frames of its own (a large frame here would cost
    /// native stack on every level).
    #[inline]
    fn entry(&self, i: usize) -> *const u8 {
        let t = self.trampolines[i].get();
        if t.is_null() {
            return self.ensure(i);
        }
        if let Some(l) = &self.lazy
            && l.job.pending() > 0
        {
            self.take_pool_batch();
        }
        t
    }

    #[inline(never)]
    fn ensure(&self, i: usize) -> *const u8 {
        let Some(l) = &self.lazy else {
            return self.trampolines[i].get();
        };
        if self.installed(i) || !l.job.mask()[i] {
            self.take_pool_batch();
            return self.trampolines[i].get();
        }
        if l.calls[i].get() != LOOPS {
            // Without loops: interpreted for its first calls, unless the
            // pool compiled it already.
            if l.calls[i].get() == 0 && l.job.has_loop(i) {
                l.calls[i].set(LOOPS);
            } else {
                if l.job.is_posted(i) {
                    self.install_with_pool_results(Vec::new());
                    return self.trampolines[i].get();
                }
                let n = l.calls[i].get() + 1;
                if n <= l.interpreted {
                    l.calls[i].set(n);
                    if n == 1 {
                        l.job.request(i);
                    }
                    l.stats.borrow_mut().interpreted += 1;
                    self.take_pool_batch();
                    return std::ptr::null();
                }
            }
        }
        let t0 = std::time::Instant::now();
        match l.job.claim(i) {
            lazy::Claim::Compile => self.compile_here(l, i, t0),
            lazy::Claim::Posted => {
                {
                    let mut s = l.stats.borrow_mut();
                    s.waits += 1;
                    s.wait_time += t0.elapsed();
                }
                self.install_with_pool_results(Vec::new());
            }
            lazy::Claim::Gone => {}
        }
        self.trampolines[i].get()
    }

    /// Compiles function `i` on the VM thread and installs it (with the
    /// pool's results).
    #[cold]
    #[inline(never)]
    fn compile_here(&self, l: &LazyCode, i: usize, t0: std::time::Instant) {
        let mut baseline = l.pool && l.job.wants_baseline(i);
        let (body, tramp) = if l.job.code_len(i) > BIG_FUNCTION {
            // Translation and Cranelift on a stack of the size the
            // pool's threads have, whatever the VM thread's is.
            let mut ctx = Context::new();
            let mut fctx = FunctionBuilderContext::new();
            let job = &l.job;
            std::thread::scope(|s| {
                std::thread::Builder::new()
                    .stack_size(8 << 20)
                    .spawn_scoped(s, || job.compile(i, &mut ctx, &mut fctx))
                    .ok()
                    .and_then(|h| h.join().ok())
                    .unwrap_or((None, None))
            })
        } else {
            let mut cx = l.contexts.borrow_mut();
            let (ctx, fctx) =
                cx.get_or_insert_with(|| (Context::new(), FunctionBuilderContext::new()));
            let mut r = (None, None);
            if baseline {
                r = l.job.compile_baseline(i, ctx, fctx);
                baseline = r.0.is_some() && r.1.is_some();
                if !baseline {
                    *ctx = Context::new();
                    *fctx = FunctionBuilderContext::new();
                }
            }
            if !baseline {
                r = l.job.compile(i, ctx, fctx);
            }
            if r.0.is_none() || r.1.is_none() {
                *cx = None;
            }
            r
        };
        // Upgraded later by the pool.
        if baseline {
            l.job.upgrade(i);
            l.stats.borrow_mut().baseline += 1;
        } else {
            l.job.taken(i);
        }
        if stats::on() && t0.elapsed().as_millis() >= 20 {
            eprintln!(
                "wasm jit lazy: function {i} ({} ops) compiled on the VM thread in {:.1} ms",
                l.job.code_len(i),
                t0.elapsed().as_secs_f64() * 1e3
            );
        }
        {
            let mut s = l.stats.borrow_mut();
            s.compiled_here += 1;
            s.compile_time += t0.elapsed();
        }
        self.install_with_pool_results(vec![(i, body, tramp)]);
    }

    /// Installs compiled functions (lazy code); a function whose code is
    /// missing or cannot be installed stays interpreted.
    fn install(&self, results: Vec<(usize, Code, Code)>) {
        let Some(l) = &self.lazy else {
            return;
        };
        let t = std::time::Instant::now();
        let mut jit = self.jit.borrow_mut();
        let Some(jit) = jit.as_mut() else {
            return;
        };
        let module = l.job.module();
        let cc = l.job.isa().default_call_conv();
        let wcc = l.job.wasm_cc();
        // The first installation makes the thunks every entry not
        // installed points to (compiled code calls entries without
        // checking them). Without them nothing is ever installed.
        let mut thunks: Vec<(u32, FuncId)> = Vec::new();
        match l.thunks.get() {
            Thunks::Ready => {}
            Thunks::Failed => return,
            Thunks::None => {
                let mut types: Vec<u32> = (0..self.entries.len())
                    .filter(|&i| l.job.mask()[i])
                    .map(|i| l.job.type_of(i))
                    .collect();
                types.sort_unstable();
                types.dedup();
                for ty in types {
                    let id = l.job.thunk(ty).and_then(|(b, a, _)| {
                        let sig = codegen::func_signature(wcc, &module.types[ty as usize]);
                        let id = jit.declare_anonymous_function(&sig).ok()?;
                        jit.define_function_bytes(id, a, &b, &[]).ok()?;
                        Some(id)
                    });
                    let Some(id) = id else {
                        if log_failures() {
                            eprintln!("wasm jit: lazy thunk of type {ty} failed; interpreted");
                        }
                        l.thunks.set(Thunks::Failed);
                        // Nothing defined so far is ever called.
                        let _ = jit.finalize_definitions();
                        if let Some(a) = &self.arena {
                            a.seal();
                        }
                        return;
                    };
                    thunks.push((ty, id));
                }
            }
        }
        let mut defined = Vec::with_capacity(results.len());
        for (i, body, tramp) in results {
            let (Some((bb, ba, traps)), Some((tb, ta, _))) = (body, tramp) else {
                if log_failures() {
                    eprintln!("wasm jit: function {i} failed to compile; interpreted");
                }
                continue;
            };
            let ft = module
                .func_type(module.imported_funcs + i as u32)
                .expect("type");
            let ids = jit
                .declare_anonymous_function(&codegen::func_signature(wcc, ft))
                .ok()
                .zip(
                    jit.declare_anonymous_function(&codegen::trampoline_signature(cc))
                        .ok(),
                );
            let Some((id, tid)) = ids else { continue };
            if jit.define_function_bytes(id, ba, &bb, &[]).is_err()
                || jit.define_function_bytes(tid, ta, &tb, &[]).is_err()
            {
                continue;
            }
            defined.push((i, id, tid, bb.len(), traps));
        }
        if jit.finalize_definitions().is_err() {
            // Pages written so far must not stay writable (see
            // `crate::rt::Arena`); the functions stay interpreted.
            if let Some(a) = &self.arena {
                a.seal();
            }
            return;
        }
        if !thunks.is_empty() {
            for i in 0..self.entries.len() {
                if let Ok(k) = thunks.binary_search_by_key(&l.job.type_of(i), |t| t.0)
                    && l.job.mask()[i]
                {
                    self.entries[i].set(jit.get_finalized_function(thunks[k].1));
                }
            }
            l.thunks.set(Thunks::Ready);
        }
        let mut accesses = Vec::new();
        for (i, id, tid, len, traps) in defined {
            let entry = jit.get_finalized_function(id);
            self.entries[i].set(entry);
            self.trampolines[i].set(jit.get_finalized_function(tid));
            if self.guarded {
                accesses.push((entry as usize, len, traps));
            }
        }
        self.code_map.add_batch(accesses);
        let mut s = l.stats.borrow_mut();
        s.installs += 1;
        s.install_time += t.elapsed();
        if stats::on() && s.installs.is_power_of_two() {
            eprintln!(
                "wasm jit lazy: {} installations ({:.1} ms), {} compiled on the VM thread \
                 ({:.1} ms; {} baseline), {} from the pool, {} waits ({:.1} ms), {} interpreted calls",
                s.installs,
                s.install_time.as_secs_f64() * 1e3,
                s.compiled_here,
                s.compile_time.as_secs_f64() * 1e3,
                s.baseline,
                s.from_pool,
                s.waits,
                s.wait_time.as_secs_f64() * 1e3,
                s.interpreted
            );
        }
    }
}

/// [`LazyCode::calls`] of a function with a loop.
const LOOPS: u8 = u8::MAX;

/// Pool results installed at once (see [`CompiledWasm::take_pool_batch`]).
const POOL_BATCH: usize = 512;

/// Pool results wait at most this long (when the module's code is entered)
/// before they are installed, so that optimized code replaces baseline
/// code soon (see `lazy::BASELINE_MAX_OPS`).
const POOL_BATCH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

/// Operations of the internal code past which the VM thread compiles a
/// function on a thread with a large stack.
const BIG_FUNCTION: usize = 20_000;

/// `Rc<CompiledWasm>` behind the `CompiledModule` trait, with the variant
/// that checks bounds, compiled when a guarded module is instantiated
/// with a memory that is not guarded (one created past the reservation
/// budget, say).
struct Shared {
    code: Rc<CompiledWasm>,
    checked: RefCell<Option<Rc<CompiledWasm>>>,
    mode: Mode,
}

impl CompiledModule for Shared {
    fn is_compiled(&self, index: u32) -> bool {
        match &self.code.lazy {
            Some(l) => l.job.mask().get(index as usize).copied().unwrap_or(false),
            None => self.code.installed(index as usize),
        }
    }

    fn instantiate(&self, inst: &InstanceRt) -> Box<dyn CompiledInstance> {
        let unguarded = inst.mems.first().is_some_and(|m| !m.guarded);
        if !self.code.guarded || !unguarded {
            return Box::new(rt::Instance::new(self.code.clone(), inst));
        }
        let mut checked = self.checked.borrow_mut();
        let code = checked
            .get_or_insert_with(|| {
                // The same functions, so that the module's compiled mask
                // stays true; any that fails now is interpreted by
                // `rt::Instance::call`.
                let n = self.code.entries.len();
                let mask: Vec<bool> = (0..n as u32).map(|i| self.is_compiled(i)).collect();
                let code = match self.mode {
                    Mode::Lazy {
                        threads,
                        interpreted,
                    } => compile_lazy(&inst.module, mask.into(), false, threads, interpreted),
                    Mode::Eager => compile_module(&inst.module, mask, false, 3),
                };
                Rc::new(code.unwrap_or_else(|| CompiledWasm {
                    jit: RefCell::new(None),
                    arena: None,
                    entries: null_table(n),
                    trampolines: null_table(n),
                    guarded: false,
                    code_map: guard::CodeMap::default(),
                    lazy: None,
                }))
            })
            .clone();
        Box::new(rt::Instance::new(code, inst))
    }
}

fn null_table(n: usize) -> Box<[Cell<*const u8>]> {
    (0..n).map(|_| Cell::new(std::ptr::null())).collect()
}

/// Machine code of one function: bytes, alignment, and the offsets of
/// its heap accesses that may fault (guarded code).
type Code = Option<(Vec<u8>, u64, Vec<u32>)>;

fn compile_one(isa: &OwnedTargetIsa, ctx: &mut Context, func: Function) -> Code {
    ctx.clear();
    ctx.func = func;
    match ctx.compile(&**isa, &mut ControlPlane::default()) {
        Ok(cc) if cc.buffer.relocs().is_empty() => Some((
            cc.code_buffer().to_vec(),
            u64::from(cc.buffer.min_alignment),
            cc.buffer
                .traps()
                .iter()
                .filter(|t| t.code == cranelift_codegen::ir::TrapCode::HEAP_OUT_OF_BOUNDS)
                .map(|t| t.offset)
                .collect(),
        )),
        Ok(_) => {
            if log_failures() {
                eprintln!("wasm jit: function needs relocations (libcalls); interpreted");
            }
            None
        }
        Err(e) => {
            if log_failures() {
                eprintln!("wasm jit: compile error: {e:?}");
            }
            None
        }
    }
}

/// `OXJS_WASM_FUEL=1`: compiled code counts fuel in its context at loop
/// back-edges and function entries (the old safepoint scheme: a load, a
/// store and a compare each) instead of polling the VM's interrupt flag.
fn fuel_counter() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_WASM_FUEL").is_some_and(|v| v != "0"))
}

/// `OXJS_WASM_JIT_LOG=1` (diagnostic): report functions that fail to
/// compile on stderr.
fn log_failures() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_WASM_JIT_LOG").is_some_and(|v| v != "0"))
}

/// Translates and compiles defined function `i` (body and trampoline);
/// `None`s if it fails (or panics: the contexts may then be in any state,
/// the caller replaces them).
fn compile_function(
    isa: &OwnedTargetIsa,
    info: &codegen::ModuleInfo<'_>,
    codes: &[oxide_js_wasm::ir::FuncCode],
    i: usize,
    ctx: &mut Context,
    fctx: &mut FunctionBuilderContext,
) -> (Code, Code) {
    let module = info.module;
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let t0 = std::time::Instant::now();
        let f = codegen::translate(info, i as u32, &codes[i], fctx);
        let t1 = std::time::Instant::now();
        let body = compile_one(isa, ctx, f);
        let t2 = std::time::Instant::now();
        let ft = module
            .func_type(module.imported_funcs + i as u32)
            .expect("type");
        let t = codegen::trampoline(info, i as u32, ft, fctx);
        let tramp = compile_one(isa, ctx, t);
        let t3 = std::time::Instant::now();
        stats::add(i, codes[i].ops.len(), t1 - t0, t2 - t1, t3 - t2);
        (body, tramp)
    }));
    r.unwrap_or_else(|p| {
        if log_failures() {
            let msg = p
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_default();
            eprintln!("wasm jit: function {i} panicked in translation: {msg}");
        }
        (None, None)
    })
}

/// Translates and compiles the functions of `mask` (body and trampoline
/// each) on scoped worker threads.
fn compile_all(
    isa: &OwnedTargetIsa,
    info: &codegen::ModuleInfo<'_>,
    codes: &[oxide_js_wasm::ir::FuncCode],
    mask: &[bool],
) -> Vec<(usize, Code, Code)> {
    let n = codes.len();
    let threads = std::thread::available_parallelism()
        .map_or(1, |p| p.get())
        .min(8)
        .min(n.div_ceil(4).max(1));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: std::sync::Mutex<Vec<(usize, Code, Code)>> =
        std::sync::Mutex::new(Vec::with_capacity(n));
    let work = || {
        let mut ctx = Context::new();
        let mut fctx = FunctionBuilderContext::new();
        loop {
            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if i >= n {
                break;
            }
            if !mask[i] {
                continue;
            }
            let (body, tramp) = compile_function(isa, info, codes, i, &mut ctx, &mut fctx);
            if body.is_none() || tramp.is_none() {
                ctx = Context::new();
                fctx = FunctionBuilderContext::new();
            }
            if let Ok(mut res) = results.lock() {
                res.push((i, body, tramp));
            }
        }
    };
    if threads <= 1 {
        work();
    } else {
        std::thread::scope(|s| {
            for _ in 0..threads {
                let _ = std::thread::Builder::new()
                    .stack_size(8 << 20)
                    .spawn_scoped(s, work);
            }
        });
    }
    results.into_inner().unwrap_or_default()
}

impl WasmJit {
    fn compile_shared(&self, m: &ModuleRt) -> Option<Rc<Shared>> {
        let module = &m.module;
        let mask: Vec<bool> = m
            .code
            .iter()
            .map(|c| codegen::compilable(module, c))
            .collect();
        if log_failures() {
            for (i, c) in m.code.iter().enumerate() {
                if !mask[i] {
                    eprintln!(
                        "wasm jit: function {i} not compilable{}",
                        codegen::unsupported_simd(c)
                    );
                }
            }
        }
        let code = match self.mode {
            Mode::Lazy {
                threads,
                interpreted,
            } => compile_lazy(m, mask.into(), guard::enabled(), threads, interpreted)?,
            Mode::Eager => compile_module(m, mask, guard::enabled(), 3)?,
        };
        Some(Rc::new(Shared {
            code: Rc::new(code),
            checked: RefCell::new(None),
            mode: self.mode,
        }))
    }
}

impl Backend for WasmJit {
    fn compile(&self, m: &ModuleRt) -> Option<Rc<dyn CompiledModule>> {
        self.compile_shared(m).map(|s| s as Rc<dyn CompiledModule>)
    }

    fn new_memory(&self, len: usize, max: usize) -> Option<Box<dyn ExternalBytes>> {
        guard::GuardMemory::new(len, max).map(|m| Box::new(m) as Box<dyn ExternalBytes>)
    }
}

/// Lazy code for the functions of `mask` of `m` (for a guarded memory 0
/// if `guarded`): nothing is compiled yet; `threads` > 0 hands the module
/// to the background pool (see `lazy`).
fn compile_lazy(
    m: &ModuleRt,
    mask: Arc<[bool]>,
    guarded: bool,
    threads: usize,
    interpreted: u8,
) -> Option<CompiledWasm> {
    if !mask.iter().any(|&b| b) {
        return None;
    }
    let tail = m.code.iter().any(|c| c.tail_calls);
    let isa = if tail {
        crate::host_isa_tail(false)?
    } else {
        crate::host_isa()?
    };
    let mut builder = JITBuilder::with_isa(isa.clone(), cranelift_module::default_libcall_names());
    let (memory, arena) = crate::rt::code_memory(Arc::default());
    builder.memory_provider(memory);
    let n = m.code.len();
    let job = Arc::new(lazy::Job::new(
        m.module.clone(),
        m.code.clone(),
        mask,
        isa,
        guarded,
        fuel_counter(),
        threads > 0,
    ));
    lazy::submit(&job);
    Some(CompiledWasm {
        jit: RefCell::new(Some(JITModule::new(builder))),
        arena,
        entries: null_table(n),
        trampolines: null_table(n),
        guarded,
        code_map: guard::CodeMap::default(),
        lazy: Some(LazyCode {
            job,
            contexts: RefCell::new(None),
            calls: (0..n).map(|_| Cell::new(0)).collect(),
            interpreted,
            pool: threads > 0,
            last_install: Cell::new(std::time::Instant::now()),
            thunks: Cell::new(Thunks::None),
            stats: RefCell::new(LazyStats::default()),
        }),
    })
}

/// Compiles the functions of `mask` of `m` (for a guarded memory 0 if
/// `guarded`). Compiled functions call each other directly, so a function
/// that fails to compile is left to the interpreter and the others are
/// compiled again knowing it, up to `attempts` times.
fn compile_module(
    m: &ModuleRt,
    mut mask: Vec<bool>,
    guarded: bool,
    attempts: usize,
) -> Option<CompiledWasm> {
    let module = &m.module;
    let isa = if m.code.iter().any(|c| c.tail_calls) {
        crate::host_isa_tail(false)?
    } else {
        crate::host_isa()?
    };
    let cc: CallConv = isa.default_call_conv();
    let wcc = codegen::wasm_cc(cc, &m.code);
    let n = m.code.len();
    let imported = module.imported_funcs;
    for _attempt in 0..attempts {
        if !mask.iter().any(|&b| b) {
            return None;
        }
        let mut jit = JITModule::new(JITBuilder::with_isa(
            isa.clone(),
            cranelift_module::default_libcall_names(),
        ));
        let info = codegen::ModuleInfo {
            module,
            compiled: &mask,
            lazy: false,
            helpers: rt::Helpers::new(),
            cc,
            wasm_cc: wcc,
            config: jit.target_config(),
            guarded,
            fuel: fuel_counter(),
            relaxed: codegen::simd::Relaxed::of(&*isa),
        };
        let tc = std::time::Instant::now();
        let results = compile_all(&isa, &info, &m.code, &mask);
        let tc = tc.elapsed();
        let ti = std::time::Instant::now();
        let mut failed = Vec::new();
        let mut bodies: Vec<Option<FuncId>> = vec![None; n];
        let mut tramps: Vec<Option<FuncId>> = vec![None; n];
        let mut accesses: Vec<(usize, usize, Vec<u32>)> = Vec::new();
        for (i, body, tramp) in results {
            let (Some((bb, ba, traps)), Some((tb, ta, _))) = (body, tramp) else {
                failed.push(i);
                continue;
            };
            let sig =
                codegen::func_signature(wcc, module.func_type(imported + i as u32).expect("type"));
            let ids = jit.declare_anonymous_function(&sig).ok().zip(
                jit.declare_anonymous_function(&codegen::trampoline_signature(cc))
                    .ok(),
            );
            let Some((id, tid)) = ids else {
                failed.push(i);
                continue;
            };
            if jit.define_function_bytes(id, ba, &bb, &[]).is_err()
                || jit.define_function_bytes(tid, ta, &tb, &[]).is_err()
            {
                failed.push(i);
                continue;
            }
            bodies[i] = Some(id);
            tramps[i] = Some(tid);
            accesses.push((i, bb.len(), traps));
        }
        if !failed.is_empty() {
            rt::free(jit);
            for i in failed {
                mask[i] = false;
            }
            continue;
        }
        if jit.finalize_definitions().is_err() {
            rt::free(jit);
            return None;
        }
        let entries: Box<[Cell<*const u8>]> = bodies
            .iter()
            .map(|id| Cell::new(id.map_or(std::ptr::null(), |id| jit.get_finalized_function(id))))
            .collect();
        let trampolines: Box<[Cell<*const u8>]> = tramps
            .iter()
            .map(|id| Cell::new(id.map_or(std::ptr::null(), |id| jit.get_finalized_function(id))))
            .collect();
        stats::report(tc, ti.elapsed());
        let code_map = guard::CodeMap::default();
        if guarded {
            code_map.add_batch(
                accesses
                    .into_iter()
                    .map(|(i, len, traps)| (entries[i].get() as usize, len, traps))
                    .collect(),
            );
        }
        return Some(CompiledWasm {
            jit: RefCell::new(Some(jit)),
            arena: None,
            entries,
            trampolines,
            guarded,
            code_map,
            lazy: None,
        });
    }
    None
}

#[cfg(test)]
mod tests;

/// `OXJS_WASM_JIT_STATS=1` (diagnostic): compile-time breakdown on stderr.
mod stats {
    use std::sync::Mutex;
    use std::time::Duration;

    /// Function, operations, translation, body and trampoline times.
    type Row = (usize, usize, Duration, Duration, Duration);

    static ROWS: Mutex<Vec<Row>> = Mutex::new(Vec::new());

    pub(super) fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("OXJS_WASM_JIT_STATS").is_some_and(|v| v != "0"))
    }

    pub(super) fn add(i: usize, ops: usize, tr: Duration, body: Duration, tramp: Duration) {
        if on()
            && let Ok(mut r) = ROWS.lock()
        {
            r.push((i, ops, tr, body, tramp));
        }
    }

    pub(super) fn report(wall: Duration, install: Duration) {
        if !on() {
            return;
        }
        let Ok(mut r) = ROWS.lock() else { return };
        let ms = |d: Duration| d.as_secs_f64() * 1e3;
        let tr: Duration = r.iter().map(|x| x.2).sum();
        let bo: Duration = r.iter().map(|x| x.3).sum();
        let tp: Duration = r.iter().map(|x| x.4).sum();
        eprintln!(
            "wasm jit stats: {} functions, wall {:.1} ms (threads), cpu: translate {:.1} ms, \
             cranelift bodies {:.1} ms, trampolines {:.1} ms; install {:.1} ms",
            r.len(),
            ms(wall),
            ms(tr),
            ms(bo),
            ms(tp),
            ms(install)
        );
        let mut times: Vec<f64> = r.iter().map(|x| ms(x.2 + x.3 + x.4)).collect();
        times.sort_by(f64::total_cmp);
        let n = times.len().max(1);
        let pct = |p: f64| {
            times
                .get(((n as f64 - 1.0) * p) as usize)
                .copied()
                .unwrap_or(0.0)
        };
        eprintln!(
            "  per function ms: p50 {:.3} p90 {:.3} p99 {:.3} max {:.1}",
            pct(0.5),
            pct(0.9),
            pct(0.99),
            pct(1.0)
        );
        r.sort_by_key(|a| std::cmp::Reverse(a.2 + a.3 + a.4));
        for x in r.iter().take(10) {
            eprintln!(
                "  f{} ops {} total {:.1} ms (translate {:.1})",
                x.0,
                x.1,
                ms(x.2 + x.3 + x.4),
                ms(x.2)
            );
        }
        let top: Duration = r.iter().take(n / 100).map(|x| x.2 + x.3 + x.4).sum();
        eprintln!("  slowest 1% take {:.1} ms cpu", ms(top));
        r.clear();
    }
}
