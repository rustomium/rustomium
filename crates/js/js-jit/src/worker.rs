//! Background compilation: translating bytecode to Cranelift IR and
//! Cranelift's compilation (instruction selection, register allocation,
//! emission) run on worker threads shared by every [`Jit`](crate::Jit) of
//! the process.
//!
//! The thread running JavaScript copies what translation needs out of the
//! code block (which is not `Send`, see [`codegen::Source`]) and hands it
//! to a worker, which translates it to Cranelift IR, compiles it and
//! returns the machine code bytes, which the
//! JIT copies into its executable memory the next time the VM asks
//! whether the function is ready ([`JitBackend::ready`](crate::JitBackend::ready)).
//! Compiled code refers to everything by absolute address (helpers, inline
//! cache sites, constant pools, the object layout), so the bytes need no
//! relocation; a function that would need one is reported as failed and
//! stays interpreted.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::{Function, Signature, UserFuncName};
use cranelift_codegen::isa::{CallConv, OwnedTargetIsa, TargetFrontendConfig};
use cranelift_frontend::FunctionBuilderContext;

use crate::codegen;
use crate::rt::Helpers;

/// A function to translate and compile.
pub(crate) struct Job {
    pub(crate) src: codegen::Source,
    pub(crate) sig: Signature,
    pub(crate) data: codegen::Data,
    pub(crate) helpers: Helpers,
    /// Compile without optimization passes (see [`crate::LARGE_FUNCTION`]).
    pub(crate) fast: bool,
    pub(crate) call_conv: CallConv,
    pub(crate) config: TargetFrontendConfig,
    /// The JIT's function index.
    pub(crate) index: u32,
    /// The JIT's id (the event log).
    pub(crate) jit: u32,
    /// Where the result goes.
    pub(crate) reply: Sender<Done>,
    /// The optimizing tier's plan (an optimized compilation of baseline
    /// function `index`, through JSIR), or `None` for a baseline
    /// compilation.
    pub(crate) plan: Option<Box<crate::opt::Plan>>,
    /// A JSIR job compiled with the module's ISA (the `opt` backend)
    /// rather than the JSIR one (see [`crate::ir::wants_opt`]).
    pub(crate) ir_opt: bool,
    /// When the job was queued (set by [`submit`]).
    pub(crate) submitted: std::time::Instant,
    /// Cleared when the JIT that submitted the job is dropped: the job is
    /// then skipped (with [`queue_policy`]).
    pub(crate) owner: Arc<AtomicBool>,
    /// An optimized compilation's request state, shared with the JIT.
    pub(crate) ticket: Option<Arc<Ticket>>,
    /// A template-baseline compilation (design-template-baseline.md §9.1:
    /// functions above `OXJS_TPL_SYNC_MAX`) instead of Cranelift's.
    pub(crate) tpl: Option<Box<crate::tpl::Plan>>,
}

/// The state of a queued optimized compilation shared by the JIT's thread
/// and the workers (design-jsir.md §14.27).
#[derive(Default)]
pub(crate) struct Ticket {
    /// Set by the JIT's thread when the result is no longer wanted (the
    /// code block is gone, the function went cold or got other code): the
    /// job is skipped if no worker started it yet.
    pub(crate) cancel: AtomicBool,
    /// How often the function asked for its code while it waited (each
    /// time after `OPT_POLL` more baseline calls or loop iterations): the
    /// queue runs the hottest request first.
    pub(crate) heat: AtomicU32,
}

/// `OXJS_IR_QUEUE=1` (design-jsir.md §14.27) runs the queued optimized
/// compilations hottest first and skips those that were cancelled or whose
/// JIT is gone; by default (`0`) they run first in, first out, all of them
/// (the policy cut worker time and install latency on Speedometer but did
/// not move its score).
pub(crate) fn queue_policy() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_IR_QUEUE").is_ok_and(|v| v.trim() == "1"))
}

/// What became of a JSIR compilation: `Ok(IR instructions)`, or why it was
/// refused (the function then keeps its baseline code).
pub(crate) type JsirOutcome = Result<usize, String>;

impl Job {
    /// Translates the bytecode to Cranelift IR (`None` if it cannot be
    /// compiled), with what became of JSIR for an optimized compilation.
    pub(crate) fn translate(
        &self,
        fctx: &mut FunctionBuilderContext,
    ) -> (Option<Function>, Option<JsirOutcome>) {
        let new_func = || Function::with_name_signature(UserFuncName::default(), self.sig.clone());
        if let Some(plan) = self.plan.as_deref() {
            let mut func = new_func();
            let r = jsir_translate(&mut func, fctx, |func, fctx| {
                crate::ir::translate(
                    func,
                    fctx,
                    &self.src,
                    self.data,
                    &self.helpers,
                    self.call_conv,
                    self.config,
                    plan,
                    None,
                )
            });
            return match r {
                Ok(n) => (Some(func), Some(Ok(n))),
                Err(e) => (None, Some(Err(e))),
            };
        }
        let mut func = new_func();
        let ok = codegen::translate(
            &mut func,
            fctx,
            &self.src,
            self.data,
            &self.helpers,
            self.call_conv,
            self.config,
        );
        (ok.map(|()| func), None)
    }
}

/// Runs a JSIR translation into `func`; a panic is a refusal (the builder
/// context is reset).
pub(crate) fn jsir_translate(
    func: &mut Function,
    fctx: &mut FunctionBuilderContext,
    f: impl FnOnce(&mut Function, &mut FunctionBuilderContext) -> JsirOutcome,
) -> JsirOutcome {
    match catch_unwind(AssertUnwindSafe(|| f(func, fctx))) {
        Ok(r) => r,
        Err(p) => {
            *fctx = FunctionBuilderContext::new();
            let msg = p
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| p.downcast_ref::<&str>().copied())
                .unwrap_or("?");
            Err(format!("panic: {msg}"))
        }
    }
}

/// A compiled function: its index and, unless compilation failed, the
/// machine code and its alignment.
pub(crate) struct Done {
    pub(crate) index: u32,
    /// An optimized compilation (see [`Job::plan`]).
    pub(crate) opt: bool,
    /// See [`Job::ir_opt`].
    pub(crate) ir_opt: bool,
    pub(crate) code: Option<(Vec<u8>, u64)>,
    /// Time spent translating and compiling it.
    pub(crate) time: std::time::Duration,
    /// The part of `time` spent translating (building Cranelift IR).
    pub(crate) translate: std::time::Duration,
    /// Cranelift IR instructions the translation produced.
    pub(crate) clif: usize,
    /// What became of JSIR, for a JSIR job.
    pub(crate) jsir: Option<JsirOutcome>,
    /// The materialization descriptors the code embeds (design-jsir.md
    /// §14.26): kept with the code.
    pub(crate) mats: crate::rt::MatDescs,
    /// Time from submission to a worker taking the job.
    pub(crate) queued: std::time::Duration,
    /// The job was cancelled before a worker started it (no code).
    pub(crate) skipped: bool,
}

/// The pending jobs: baseline compilations go before optimized ones (an
/// optimized compilation of a large function takes tens of milliseconds;
/// functions waiting for their baseline code meanwhile run in the
/// interpreter).
#[derive(Default)]
struct Pending {
    baseline: VecDeque<Box<Job>>,
    opt: VecDeque<Box<Job>>,
}

/// The job queue of the worker threads.
struct Queue {
    jobs: Mutex<Pending>,
    ready: Condvar,
}

/// The queue (`None` if no worker thread could start).
static QUEUE: OnceLock<Option<Arc<Queue>>> = OnceLock::new();

/// Queues `job`; gives it back if there is no worker thread. Returns the
/// numbers of baseline and optimized jobs waiting before it (statistics).
pub(crate) fn submit(mut job: Box<Job>) -> Result<(usize, usize), Box<Job>> {
    let Some(queue) = QUEUE.get_or_init(start) else {
        return Err(job);
    };
    let Ok(mut jobs) = queue.jobs.lock() else {
        return Err(job);
    };
    let lens = (jobs.baseline.len(), jobs.opt.len());
    job.submitted = std::time::Instant::now();
    if oxide_js_vm::evlog::enabled() {
        let kind = match (&job.tpl, &job.plan) {
            (Some(_), _) => "tpl",
            (None, Some(_)) => "jsir",
            (None, None) => "baseline",
        };
        oxide_js_vm::evlog::event(
            "worker_submit",
            format_args!(
                "kind={kind}\tjit={}\tindex={}\tinsns={}\tqueue_base={}\tqueue_opt={}",
                job.jit,
                job.index,
                job.src.insns.len(),
                lens.0,
                lens.1
            ),
        );
    }
    if job.plan.is_some() {
        jobs.opt.push_back(job);
    } else {
        jobs.baseline.push_back(job);
    }
    queue.ready.notify_one();
    Ok(lens)
}

/// The next job: baseline jobs first, then the optimized job whose
/// function asked most often while it waited (first in, first out without
/// [`queue_policy`]).
fn next(jobs: &mut Pending) -> Option<Box<Job>> {
    if let Some(j) = jobs.baseline.pop_front() {
        return Some(j);
    }
    if !queue_policy() {
        return jobs.opt.pop_front();
    }
    let heat = |j: &Job| {
        j.ticket
            .as_ref()
            .map_or(0, |t| t.heat.load(Ordering::Relaxed))
    };
    let mut best: Option<(usize, u32)> = None;
    for (k, j) in jobs.opt.iter().enumerate() {
        let h = heat(j);
        if best.is_none_or(|(_, b)| h > b) {
            best = Some((k, h));
        }
    }
    jobs.opt.remove(best?.0)
}

/// Whether `job` is no longer wanted (with [`queue_policy`]).
fn unwanted(job: &Job) -> bool {
    queue_policy()
        && (!job.owner.load(Ordering::Relaxed)
            || job
                .ticket
                .as_ref()
                .is_some_and(|t| t.cancel.load(Ordering::Relaxed)))
}

/// Starts the worker threads: one per four cores, at most two (compiled
/// code is small and baseline compilation is quick; the threads mostly
/// sleep).
fn start() -> Option<Arc<Queue>> {
    let queue = Arc::new(Queue {
        jobs: Mutex::new(Pending::default()),
        ready: Condvar::new(),
    });
    let n = std::thread::available_parallelism().map_or(1, |n| (n.get() / 4).clamp(1, 2));
    let mut started = 0;
    for i in 0..n {
        let (Some(isa), Some(fast)) = (crate::host_isa_with(false), crate::host_isa_with(true))
        else {
            break;
        };
        let q = queue.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("oxide-js-jit-{i}"))
            .stack_size(8 << 20)
            .spawn(move || work(&isa, &fast, crate::host_isa_ir(), &q));
        if spawned.is_ok() {
            started += 1;
        }
    }
    (started > 0).then_some(queue)
}

/// The number of instructions in `func`'s layout (for the statistics).
pub(crate) fn ir_size(func: &cranelift_codegen::ir::Function) -> usize {
    func.layout
        .blocks()
        .map(|b| func.layout.block_insts(b).count())
        .sum()
}

/// Code bytes of a job up to which a worker keeps its Cranelift contexts
/// (their buffers) for the next job (`OXJS_JIT_CONTEXT_KEEP=<bytes>`).
fn context_keep() -> usize {
    static KEEP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *KEEP.get_or_init(|| {
        std::env::var("OXJS_JIT_CONTEXT_KEEP")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(32 << 10)
    })
}

/// A worker thread: compiles jobs (for the life of the process).
/// `ir`: the ISA of JSIR jobs compiled without the `opt` backend (`None`
/// under `OXJS_IR_BACKEND=opt`; JSIR jobs use `isa` then).
fn work(isa: &OwnedTargetIsa, fast: &OwnedTargetIsa, ir: Option<&OwnedTargetIsa>, queue: &Queue) {
    let mut ctx = Context::new();
    let mut fctx = FunctionBuilderContext::new();
    loop {
        let job = {
            let Ok(mut jobs) = queue.jobs.lock() else {
                return;
            };
            loop {
                if let Some(job) = next(&mut jobs) {
                    break job;
                }
                jobs = match queue.ready.wait(jobs) {
                    Ok(j) => j,
                    Err(_) => return,
                };
            }
        };
        let start = std::time::Instant::now();
        let queued = start - job.submitted;
        if unwanted(&job) {
            if job.owner.load(Ordering::Relaxed) {
                let _ = job.reply.send(Done {
                    index: job.index,
                    opt: job.plan.is_some(),
                    ir_opt: job.ir_opt,
                    jsir: None,
                    code: None,
                    time: std::time::Duration::ZERO,
                    translate: std::time::Duration::ZERO,
                    clif: 0,
                    mats: Vec::new(),
                    queued,
                    skipped: true,
                });
            }
            continue;
        }
        let kind = if job.tpl.is_some() {
            "tpl"
        } else if job.plan.is_some() {
            "jsir"
        } else {
            "baseline"
        };
        let log = |code: Option<usize>, time: std::time::Duration| {
            if oxide_js_vm::evlog::enabled() {
                oxide_js_vm::evlog::event(
                    "worker_job",
                    format_args!(
                        "kind={kind}\tjit={}\tindex={}\tinsns={}\tqueued_ms={:.3}\tms={:.3}\tok={}\tbytes={}",
                        job.jit,
                        job.index,
                        job.src.insns.len(),
                        oxide_js_vm::evlog::ms(queued),
                        oxide_js_vm::evlog::ms(time),
                        code.is_some(),
                        code.unwrap_or(0)
                    ),
                );
            }
        };
        if let Some(plan) = &job.tpl {
            let code = catch_unwind(AssertUnwindSafe(|| plan.emit(&job.src, false)))
                .ok()
                .flatten()
                .map(|(bytes, _)| (bytes, 16));
            let time = start.elapsed();
            log(code.as_ref().map(|(b, _)| b.len()), time);
            let _ = job.reply.send(Done {
                index: job.index,
                opt: false,
                ir_opt: false,
                jsir: None,
                code,
                time,
                translate: time,
                clif: 0,
                mats: Vec::new(),
                queued,
                skipped: false,
            });
            continue;
        }
        ctx.clear();
        let mut clif = 0;
        let mut jsir = None;
        let mut translate = std::time::Duration::ZERO;
        let mut mats = Vec::new();
        let code = catch_unwind(AssertUnwindSafe(|| {
            let (func, j) = job.translate(&mut fctx);
            mats = crate::rt::take_mat_descs();
            translate = start.elapsed();
            jsir = j;
            ctx.func = func?;
            clif = ir_size(&ctx.func);
            let isa = if job.plan.is_some() {
                if job.ir_opt { isa } else { ir.unwrap_or(isa) }
            } else if job.fast {
                fast
            } else {
                isa
            };
            match ctx.compile(&**isa, &mut ControlPlane::default()) {
                Ok(cc) if cc.buffer.relocs().is_empty() => Some((
                    cc.code_buffer().to_vec(),
                    u64::from(cc.buffer.min_alignment),
                )),
                Ok(_) => None,
                Err(e) => {
                    if matches!(jsir, Some(Ok(_))) {
                        let mut m = format!("cranelift: {:?}", e.inner);
                        m.truncate(400);
                        jsir = Some(Err(m));
                    }
                    None
                }
            }
        }))
        .unwrap_or(None);
        if code.as_ref().is_none_or(|(b, _)| b.len() > context_keep()) {
            // The contexts may be in any state after a failure or a panic.
            // After a large function they hold buffers of its size (tens
            // of megabytes for some hundred kilobytes of code) that the
            // next jobs seldom need, on every worker of every process.
            ctx = Context::new();
            fctx = FunctionBuilderContext::new();
        }
        log(code.as_ref().map(|(b, _)| b.len()), start.elapsed());
        // The JIT may be gone (its VM dropped): the result is then unused.
        let _ = job.reply.send(Done {
            index: job.index,
            opt: job.plan.is_some(),
            ir_opt: job.ir_opt,
            jsir,
            code,
            time: start.elapsed(),
            translate,
            clif,
            mats,
            queued,
            skipped: false,
        });
    }
}
