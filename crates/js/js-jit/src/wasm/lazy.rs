//! Lazy and background compilation of a module's functions.
//!
//! Creating a module validates it completely (compile errors are reported
//! when the module is created, as the specification requires), then
//! returns without compiling any function. The functions the tier supports
//! are compiled
//!
//! * in the background, by a small process-wide pool of threads
//!   ([`threads`], at most four by default, below normal priority),
//!   largest function first, newest module first; and
//! * on the VM's thread, when a function with a loop is first called
//!   before the pool got to it ([`Job::claim`]), or a function without
//!   one has been called [`INTERPRETED_CALLS`] times: until then it is
//!   interpreted (code that runs once, initialization mostly, is not
//!   worth compiling on the VM thread) and the pool is asked to compile it
//!   first ([`Job::request`]). A call that finds a pool thread compiling
//!   the function waits for it.
//!
//! Machine code is only ever installed on the VM's thread
//! (`CompiledWasm::install`), between instructions of compiled code: pool
//! threads leave their results in the job's mailbox, and the VM thread
//! takes them whenever it enters compiled code (or calls a function that
//! is not installed yet). That keeps installation single-threaded, as the
//! executable-memory arena requires (`crate::rt::Arena`).
//!
//! Small functions the VM thread compiles itself are compiled as baseline
//! code ([`BASELINE_MAX_OPS`]: no optimization passes, single-pass register
//! allocation), and compiled again, optimized, by the pool before anything
//! else; the optimized code replaces the baseline code in the function
//! table when it is installed (frames still running the baseline code
//! finish in it; code is only freed with the module).
//!
//! Until a function is installed its entry in the module's function table
//! is the lazy thunk of its type (`codegen::lazy_thunk`, made with the
//! first installation, before any compiled code can run): compiled callers
//! store the callee's index in the context before every direct call, and
//! the thunk passes the call to the call helper. Like entries from the
//! runtime (`rt::Instance::call`) it reaches `CompiledWasm::ensure`, which
//! installs the function (or interprets it). `OXJS_WASM_LAZY=0` compiles
//! every function when the module is created instead (the earlier
//! behaviour).

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};

use cranelift_codegen::Context;
use cranelift_codegen::isa::{CallConv, OwnedTargetIsa};
use cranelift_frontend::FunctionBuilderContext;
use oxide_js_wasm::decode::Module;
use oxide_js_wasm::ir::{FuncCode, Op};

use super::{Code, codegen, compile_function, rt};

/// Function states (see [`Job::state`]).
const IDLE: u8 = 0;
/// Being compiled (by a pool thread or the VM thread).
const BUSY: u8 = 1;
/// Compiled by a pool thread; the result is in the mailbox.
const DONE: u8 = 2;
/// Taken by the VM thread (installed, or failed and interpreted).
const TAKEN: u8 = 3;

/// Calls of a function without loops that are interpreted before the VM
/// thread compiles it itself (if the pool has not by then).
pub(crate) const INTERPRETED_CALLS: u8 = 4;

/// Functions of at most this many operations that the VM thread compiles
/// itself are compiled as baseline code first: without optimization passes
/// and with the single-pass register allocator, about twice as fast to
/// compile, and replaced by optimized code from the pool shortly after
/// (`OXJS_WASM_BASELINE=0`: optimized at once). Larger functions are not:
/// single-pass allocation gives them large frames.
pub(crate) const BASELINE_MAX_OPS: usize = 1500;

fn baseline_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_WASM_BASELINE").is_none_or(|v| v != "0"))
}

/// `OXJS_WASM_LAZY=0`: compile every function when the module is created.
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_WASM_LAZY").is_none_or(|v| v != "0"))
}

/// Background compilation threads: `OXJS_WASM_JIT_THREADS` (0: none, every
/// function is compiled when first called), by default four or one less
/// than the processors, whichever is fewer.
pub(crate) fn threads() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("OXJS_WASM_JIT_THREADS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map_or(1, |p| p.get().saturating_sub(1))
                    .clamp(1, 4)
            })
            .min(16)
    })
}

/// Everything a thread needs to compile functions of one module variant
/// (shared with the pool).
pub(crate) struct Job {
    module: Arc<Module>,
    code: Arc<[FuncCode]>,
    /// The functions the tier compiles.
    mask: Arc<[bool]>,
    isa: OwnedTargetIsa,
    /// The ISA of baseline code (see [`BASELINE_MAX_OPS`]), if enabled.
    baseline: Option<OwnedTargetIsa>,
    cc: CallConv,
    /// See [`codegen::wasm_cc`].
    wasm_cc: CallConv,
    guarded: bool,
    fuel: bool,
    /// Background threads compile this job (see [`submit`]).
    pooled: bool,
    relaxed: codegen::simd::Relaxed,
    /// Per function: [`IDLE`], [`BUSY`], [`DONE`] or [`TAKEN`].
    state: Box<[AtomicU8]>,
    /// The functions pool threads compile, largest first (large functions
    /// are the costliest to compile when called, and in compute-heavy
    /// modules their hot kernels), and the position of the next one.
    order: Box<[u32]>,
    cursor: AtomicUsize,
    /// Functions the VM thread asked for (it interprets them meanwhile):
    /// pool threads take these first.
    urgent: Mutex<Vec<usize>>,
    /// Results of pool threads not taken yet, and its signal.
    mailbox: Mutex<Vec<(usize, Code, Code)>>,
    posted: Condvar,
    /// Results in the mailbox (read without the lock).
    pending: AtomicUsize,
    /// The module is gone: pool threads stop.
    abandoned: AtomicBool,
}

impl Job {
    pub(crate) fn new(
        module: Arc<Module>,
        code: Arc<[FuncCode]>,
        mask: Arc<[bool]>,
        isa: OwnedTargetIsa,
        guarded: bool,
        fuel: bool,
        pooled: bool,
    ) -> Job {
        let n = code.len();
        let mut order: Vec<u32> = (0..n as u32).filter(|&i| mask[i as usize]).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(code[i as usize].ops.len()));
        let order = order.into_boxed_slice();
        let tail = code.iter().any(|c| c.tail_calls);
        Job {
            cc: isa.default_call_conv(),
            wasm_cc: codegen::wasm_cc(isa.default_call_conv(), &code),
            relaxed: codegen::simd::Relaxed::of(&*isa),
            module,
            code,
            mask,
            isa,
            baseline: if tail {
                baseline_enabled()
                    .then(|| crate::host_isa_tail(true))
                    .flatten()
            } else {
                baseline_enabled().then(crate::host_isa_baseline).flatten()
            },
            guarded,
            fuel,
            pooled,
            state: (0..n).map(|_| AtomicU8::new(IDLE)).collect(),
            order,
            cursor: AtomicUsize::new(0),
            urgent: Mutex::new(Vec::new()),
            mailbox: Mutex::new(Vec::new()),
            posted: Condvar::new(),
            pending: AtomicUsize::new(0),
            abandoned: AtomicBool::new(false),
        }
    }

    pub(crate) fn mask(&self) -> &[bool] {
        &self.mask
    }

    pub(crate) fn module(&self) -> &Module {
        &self.module
    }

    /// The calling convention of the compiled wasm functions.
    pub(crate) fn wasm_cc(&self) -> CallConv {
        self.wasm_cc
    }

    pub(crate) fn isa(&self) -> &OwnedTargetIsa {
        &self.isa
    }

    fn info(&self) -> codegen::ModuleInfo<'_> {
        codegen::ModuleInfo {
            module: &self.module,
            compiled: &self.mask,
            lazy: true,
            helpers: rt::Helpers::new(),
            cc: self.cc,
            wasm_cc: self.wasm_cc,
            config: self.isa.frontend_config(),
            guarded: self.guarded,
            fuel: self.fuel,
            relaxed: self.relaxed,
        }
    }

    /// Translates and compiles function `i` (body and trampoline).
    pub(crate) fn compile(
        &self,
        i: usize,
        ctx: &mut Context,
        fctx: &mut FunctionBuilderContext,
    ) -> (Code, Code) {
        compile_function(&self.isa, &self.info(), &self.code, i, ctx, fctx)
    }

    /// Whether the VM thread compiles function `i` as baseline code (see
    /// [`BASELINE_MAX_OPS`]).
    pub(crate) fn wants_baseline(&self, i: usize) -> bool {
        self.baseline.is_some() && self.code[i].ops.len() <= BASELINE_MAX_OPS
    }

    /// Compiles function `i` as baseline code (`None`s if the baseline ISA
    /// is off).
    pub(crate) fn compile_baseline(
        &self,
        i: usize,
        ctx: &mut Context,
        fctx: &mut FunctionBuilderContext,
    ) -> (Code, Code) {
        match &self.baseline {
            Some(isa) => compile_function(isa, &self.info(), &self.code, i, ctx, fctx),
            None => (None, None),
        }
    }

    /// The VM thread installed baseline code for function `i`: the pool
    /// compiles it again, optimized, before anything else (the result
    /// replaces the baseline code when installed).
    pub(crate) fn upgrade(self: &Arc<Self>, i: usize) {
        self.state[i].store(IDLE, Ordering::Release);
        self.urgent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(i);
        submit(self);
    }

    /// Compiles the lazy thunk of type `ty` (`codegen::lazy_thunk`).
    pub(crate) fn thunk(&self, ty: u32) -> Code {
        let mut ctx = Context::new();
        let mut fctx = FunctionBuilderContext::new();
        let info = self.info();
        let f = codegen::lazy_thunk(&info, &self.module.types[ty as usize], &mut fctx);
        super::compile_one(&self.isa, &mut ctx, f)
    }

    /// Whether function `i` has a loop (a backward branch): only those can
    /// run long without calling, and are compiled when first called; the
    /// others are interpreted for their first calls (see
    /// `CompiledWasm::ensure`).
    pub(crate) fn has_loop(&self, i: usize) -> bool {
        let c = &self.code[i];
        c.ops.iter().enumerate().any(|(pc, op)| match op {
            Op::Br { to } | Op::BrIf { to, .. } | Op::BrIfNot { to, .. } => *to as usize <= pc,
            Op::BrTable { tab, .. } => c.tables[*tab as usize].iter().any(|&to| to as usize <= pc),
            _ => false,
        })
    }

    /// Whether a pool thread's result for function `i` is in the mailbox.
    pub(crate) fn is_posted(&self, i: usize) -> bool {
        self.state[i].load(Ordering::Acquire) == DONE
    }

    /// Asks the pool to compile function `i` before the others.
    pub(crate) fn request(self: &Arc<Self>, i: usize) {
        if self.state[i].load(Ordering::Relaxed) == IDLE {
            self.urgent
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(i);
            submit(self);
        }
    }

    /// Type index of defined function `i`.
    pub(crate) fn type_of(&self, i: usize) -> u32 {
        self.code[i].ty
    }

    /// Results pool threads left in the mailbox.
    pub(crate) fn pending(&self) -> usize {
        self.pending.load(Ordering::Acquire)
    }

    /// Whether pool threads have taken every function (some may still be
    /// compiling).
    pub(crate) fn exhausted(&self) -> bool {
        self.cursor.load(Ordering::Relaxed) >= self.order.len()
    }

    /// Operations of function `i`'s internal code.
    pub(crate) fn code_len(&self, i: usize) -> usize {
        self.code[i].ops.len()
    }

    /// Takes the pool threads' results.
    pub(crate) fn take_results(&self) -> Vec<(usize, Code, Code)> {
        let mut m = self.mailbox.lock().unwrap_or_else(|e| e.into_inner());
        self.pending.store(0, Ordering::Release);
        let r = std::mem::take(&mut *m);
        for (i, _, _) in &r {
            self.state[*i].store(TAKEN, Ordering::Relaxed);
        }
        r
    }

    /// The VM thread wants function `i` now: `Claim::Compile` if it should
    /// compile it itself (nobody else is), `Claim::Posted` once a pool
    /// thread's result for it is in the mailbox (after waiting for it),
    /// `Claim::Gone` if it was taken already (it failed to compile).
    pub(crate) fn claim(&self, i: usize) -> Claim {
        match self.state[i].compare_exchange(IDLE, BUSY, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Claim::Compile,
            Err(TAKEN) => return Claim::Gone,
            Err(_) => {}
        }
        let mut m = self.mailbox.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match self.state[i].load(Ordering::Acquire) {
                DONE => return Claim::Posted,
                TAKEN => return Claim::Gone,
                _ => m = self.posted.wait(m).unwrap_or_else(|e| e.into_inner()),
            }
        }
    }

    /// Records that the VM thread compiled function `i` itself.
    pub(crate) fn taken(&self, i: usize) {
        self.state[i].store(TAKEN, Ordering::Release);
    }

    /// Stops the pool's work on this job (the module is gone).
    pub(crate) fn abandon(&self) {
        self.abandoned.store(true, Ordering::Relaxed);
    }

    /// Functions compiled (posted or taken).
    #[cfg(test)]
    pub(crate) fn finished(&self) -> usize {
        self.state
            .iter()
            .filter(|s| s.load(Ordering::Acquire) >= DONE)
            .count()
    }

    /// The next function for a pool thread, claimed.
    fn next(&self) -> Option<usize> {
        loop {
            if self.abandoned.load(Ordering::Relaxed) {
                return None;
            }
            let urgent = self.urgent.lock().ok().and_then(|mut u| u.pop());
            if let Some(i) = urgent {
                if self.state[i]
                    .compare_exchange(IDLE, BUSY, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
                {
                    return Some(i);
                }
                continue;
            }
            let k = self.cursor.fetch_add(1, Ordering::Relaxed);
            let i = *self.order.get(k)? as usize;
            if self.state[i]
                .compare_exchange(IDLE, BUSY, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return Some(i);
            }
        }
    }

    fn has_work(&self) -> bool {
        !self.abandoned.load(Ordering::Relaxed)
            && (self.cursor.load(Ordering::Relaxed) < self.order.len()
                || self.urgent.lock().is_ok_and(|u| !u.is_empty()))
    }

    /// Posts a pool thread's result for function `i`.
    fn post(&self, i: usize, body: Code, tramp: Code) {
        let mut m = self.mailbox.lock().unwrap_or_else(|e| e.into_inner());
        m.push((i, body, tramp));
        self.state[i].store(DONE, Ordering::Release);
        self.pending.store(m.len(), Ordering::Release);
        drop(m);
        self.posted.notify_all();
    }
}

/// See [`Job::claim`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Claim {
    Compile,
    Posted,
    Gone,
}

/// The process-wide background compilation pool.
struct Pool {
    /// Jobs with work left, oldest first.
    jobs: Mutex<Vec<Weak<Job>>>,
    wake: Condvar,
    /// Threads started.
    started: AtomicUsize,
}

fn pool() -> &'static Pool {
    static POOL: OnceLock<Pool> = OnceLock::new();
    POOL.get_or_init(|| Pool {
        jobs: Mutex::new(Vec::new()),
        wake: Condvar::new(),
        started: AtomicUsize::new(0),
    })
}

/// Hands `job` to the background pool (nothing if it has no threads, or
/// the job is there already; a job leaves the pool when it has no work
/// left, and comes back with an urgent request).
pub(crate) fn submit(job: &Arc<Job>) {
    let max = threads();
    if max == 0 || !job.pooled {
        return;
    }
    let p = pool();
    {
        let mut jobs = p.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if jobs
            .iter()
            .any(|w| std::ptr::eq(w.as_ptr(), Arc::as_ptr(job)))
        {
            return;
        }
        jobs.push(Arc::downgrade(job));
    }
    while p.started.load(Ordering::Relaxed) < max {
        let n = p.started.fetch_add(1, Ordering::Relaxed);
        if n >= max {
            break;
        }
        let spawned = std::thread::Builder::new()
            .name(format!("wasm-jit-{n}"))
            .stack_size(8 << 20)
            .spawn(worker);
        if spawned.is_err() {
            p.started.fetch_sub(1, Ordering::Relaxed);
            break;
        }
    }
    p.wake.notify_all();
}

/// How long a pool thread without work keeps the buffers of its contexts:
/// as large as the largest function needed, tens of megabytes on each
/// thread, while most pages compile a module once.
const CONTEXT_IDLE: std::time::Duration = std::time::Duration::from_secs(2);

/// Times pool threads gave their buffers back.
pub(super) static RESTS: AtomicUsize = AtomicUsize::new(0);

/// A pool thread: compiles functions of the newest job with work left.
fn worker() {
    rt::lower_thread_priority();
    let p = pool();
    let mut ctx = Context::new();
    let mut fctx = FunctionBuilderContext::new();
    // Whether the contexts hold buffers of an earlier function.
    let mut warm = false;
    loop {
        let job = {
            let mut jobs = p.jobs.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                jobs.retain(|w| w.upgrade().is_some_and(|j| j.has_work()));
                if let Some(j) = jobs.last().and_then(Weak::upgrade) {
                    break j;
                }
                if !warm {
                    jobs = p.wake.wait(jobs).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                let (j, wait) = p
                    .wake
                    .wait_timeout(jobs, CONTEXT_IDLE)
                    .unwrap_or_else(|e| e.into_inner());
                jobs = j;
                if wait.timed_out() && jobs.is_empty() {
                    drop(jobs);
                    ctx = Context::new();
                    fctx = FunctionBuilderContext::new();
                    warm = false;
                    if let Some(hook) = crate::IDLE_HOOK.get() {
                        hook();
                    }
                    RESTS.fetch_add(1, Ordering::Relaxed);
                    jobs = p.jobs.lock().unwrap_or_else(|e| e.into_inner());
                }
            }
        };
        warm = true;
        while let Some(i) = job.next() {
            let (body, tramp) = job.compile(i, &mut ctx, &mut fctx);
            if body.is_none() || tramp.is_none() {
                // The contexts may be in any state after a failure.
                ctx = Context::new();
                fctx = FunctionBuilderContext::new();
            }
            job.post(i, body, tramp);
            // A newer module goes first.
            if p.jobs
                .lock()
                .ok()
                .and_then(|j| j.last().and_then(Weak::upgrade))
                .is_some_and(|newest| !Arc::ptr_eq(&newest, &job))
            {
                break;
            }
        }
    }
}
