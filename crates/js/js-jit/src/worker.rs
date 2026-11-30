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

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};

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
    /// function `index`), or `None` for a baseline compilation.
    pub(crate) plan: Option<Box<crate::opt::Plan>>,
}

impl Job {
    /// Translates the bytecode to Cranelift IR (`None` if it cannot be
    /// compiled).
    pub(crate) fn translate(&self, fctx: &mut FunctionBuilderContext) -> Option<Function> {
        let mut func = Function::with_name_signature(UserFuncName::default(), self.sig.clone());
        codegen::translate(
            &mut func,
            fctx,
            &self.src,
            self.data,
            &self.helpers,
            self.call_conv,
            self.config,
            self.plan.as_deref(),
        )?;
        Some(func)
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
}

/// The job queue of the worker threads (`None` if none could start).
static QUEUE: OnceLock<Option<Mutex<Sender<Box<Job>>>>> = OnceLock::new();

/// Queues `job`; gives it back if there is no worker thread.
pub(crate) fn submit(job: Box<Job>) -> Result<(), Box<Job>> {
    match QUEUE.get_or_init(start) {
        Some(queue) => match queue.lock() {
            Ok(tx) => tx.send(job).map_err(|e| e.0),
            Err(_) => Err(job),
        },
        None => Err(job),
    }
}

/// Starts the worker threads: one per four cores, at most two (compiled
/// code is small and baseline compilation is quick; the threads mostly
/// sleep).
fn start() -> Option<Mutex<Sender<Box<Job>>>> {
    let (tx, rx) = mpsc::channel::<Box<Job>>();
    let rx = Arc::new(Mutex::new(rx));
    let n = std::thread::available_parallelism().map_or(1, |n| (n.get() / 4).clamp(1, 2));
    let mut started = 0;
    for i in 0..n {
        let (Some(isa), Some(fast)) = (crate::host_isa_with(false), crate::host_isa_with(true))
        else {
            break;
        };
        let rx = rx.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("oxide-js-jit-{i}"))
            .stack_size(8 << 20)
            .spawn(move || work(&isa, &fast, &rx));
        if spawned.is_ok() {
            started += 1;
        }
    }
    (started > 0).then(|| Mutex::new(tx))
}

/// A worker thread: compiles jobs until the queue is gone.
fn work(isa: &OwnedTargetIsa, fast: &OwnedTargetIsa, rx: &Mutex<Receiver<Box<Job>>>) {
    let mut ctx = Context::new();
    let mut fctx = FunctionBuilderContext::new();
    loop {
        let job = {
            let Ok(rx) = rx.lock() else {
                return;
            };
            match rx.recv() {
                Ok(job) => job,
                Err(_) => return,
            }
        };
        ctx.clear();
        let start = std::time::Instant::now();
        let code = catch_unwind(AssertUnwindSafe(|| {
            ctx.func = job.translate(&mut fctx)?;
            let isa = if job.fast { fast } else { isa };
            match ctx.compile(&**isa, &mut ControlPlane::default()) {
                Ok(cc) if cc.buffer.relocs().is_empty() => Some((
                    cc.code_buffer().to_vec(),
                    u64::from(cc.buffer.min_alignment),
                )),
                _ => None,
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
            code,
            time: start.elapsed(),
        });
    }
}
