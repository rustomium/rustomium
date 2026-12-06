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
    /// Where the result goes.
    pub(crate) reply: Sender<Done>,
    /// The optimizing tier's plan (an optimized compilation of baseline
    /// function `index`, through JSIR), or `None` for a baseline
    /// compilation.
    pub(crate) plan: Option<Box<crate::opt::Plan>>,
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

/// Queues `job`; gives it back if there is no worker thread.
pub(crate) fn submit(job: Box<Job>) -> Result<(), Box<Job>> {
    let Some(queue) = QUEUE.get_or_init(start) else {
        return Err(job);
    };
    let Ok(mut jobs) = queue.jobs.lock() else {
        return Err(job);
    };
    if job.plan.is_some() {
        jobs.opt.push_back(job);
    } else {
        jobs.baseline.push_back(job);
    }
    queue.ready.notify_one();
    Ok(())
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
            .spawn(move || work(&isa, &fast, &q));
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

/// A worker thread: compiles jobs (for the life of the process).
fn work(isa: &OwnedTargetIsa, fast: &OwnedTargetIsa, queue: &Queue) {
    let mut ctx = Context::new();
    let mut fctx = FunctionBuilderContext::new();
    loop {
        let job = {
            let Ok(mut jobs) = queue.jobs.lock() else {
                return;
            };
            loop {
                if let Some(job) = jobs.baseline.pop_front().or_else(|| jobs.opt.pop_front()) {
                    break job;
                }
                jobs = match queue.ready.wait(jobs) {
                    Ok(j) => j,
                    Err(_) => return,
                };
            }
        };
        ctx.clear();
        let start = std::time::Instant::now();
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
            let isa = if job.fast { fast } else { isa };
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
        if code.is_none() {
            // The contexts may be in any state after a failure or a panic.
            ctx = Context::new();
            fctx = FunctionBuilderContext::new();
        }
        // The JIT may be gone (its VM dropped): the result is then unused.
        let _ = job.reply.send(Done {
            index: job.index,
            opt: job.plan.is_some(),
            jsir,
            code,
            time: start.elapsed(),
            translate,
            clif,
            mats,
        });
    }
}
