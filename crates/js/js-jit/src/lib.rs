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
//!   description against a live object. Compiled code then reads and
//!   writes monomorphic own properties in place (shape guard against the
//!   instruction's inline-cache site), and small helpers read prototype
//!   properties, polymorphic sites, Array `length` and dense elements the
//!   same way; only misses enter the VM, which refills the sites.
//! * **Calls.** When an instruction of compiled code pushes a frame (a
//!   call, `new`, a getter or setter) whose code is compiled, the callee's
//!   compiled code runs directly (nested on the native stack, with the
//!   caller's context block) and returns to the caller's compiled code.
//!   Everything unusual falls back to the interpreter, whose loop does not
//!   recurse: an uncompiled callee, native stack use past 512 KiB (or a
//!   quarter of the VM's stack limit), a callee that leaves compiled code,
//!   a throw. The interpreter then performs the frame change or the
//!   unwinding and re-enters compiled code (of the callee, the caller or
//!   the handler) at the right pc.
//! * **Safepoints and steps.** Compiled code charges the step budget for
//!   every instruction it runs (once per straight-line run), the budget is
//!   shared by all compiled activations, and when it runs out at a loop
//!   back-edge or a call compiled code calls the VM's safepoint (garbage
//!   collection, interrupts such as the browser's slow-script stop, the
//!   step limit).
//!
//! All `unsafe` code of the engine's JIT is in one private module (`rt`):
//! the entry trampoline, the helpers compiled code calls, and freeing the
//! executable memory. The VM crate stays free of `unsafe`.
//!
//! Supported targets: x86-64 and AArch64 (where Cranelift has native
//! backends); elsewhere [`Jit::new`] returns `None` and the interpreter is
//! used.

#![deny(unsafe_code)]

mod codegen;
mod rt;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};

use cranelift_codegen::isa::{CallConv, OwnedTargetIsa};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::FunctionBuilderContext;
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::Module;
use oxide_js_bytecode::code::CodeBlock;
use oxide_js_vm::Vm;
pub use oxide_js_vm::jit::{DEFAULT_THRESHOLD, JitBackend};

/// The next backend id (0 and `u32::MAX` are reserved).
static NEXT_ID: AtomicU32 = AtomicU32::new(1);

/// A Cranelift baseline JIT for one VM.
///
/// It owns the executable memory of everything it compiled; the memory is
/// released when the JIT (that is, the VM holding it) is dropped.
pub struct Jit {
    id: u32,
    inner: RefCell<Option<Inner>>,
}

struct Inner {
    module: JITModule,
    ctx: cranelift_codegen::Context,
    fctx: FunctionBuilderContext,
    call_conv: CallConv,
    helpers: rt::Helpers,
    /// Entry points of the compiled functions.
    funcs: Vec<*const u8>,
    /// How compiled code reads objects in place (see [`rt::probe`]).
    layout: Option<Box<rt::ObjLayout>>,
    /// Constant pools of the compiled functions (compiled code embeds
    /// their addresses).
    pools: Vec<Box<[oxide_js_vm::value::Value]>>,
    /// Instructions compiled so far (statistics).
    insns: usize,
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
}

fn host_isa() -> Option<OwnedTargetIsa> {
    if !cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
        return None;
    }
    let mut flags = settings::builder();
    flags.set("opt_level", "speed").ok()?;
    flags.set("use_colocated_libcalls", "false").ok()?;
    flags.set("is_pic", "false").ok()?;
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

impl Jit {
    /// A JIT for the host machine, or `None` if the host is not supported.
    pub fn new() -> Option<Jit> {
        if !rt::layout_ok() {
            return None;
        }
        let isa = host_isa()?;
        let call_conv = isa.default_call_conv();
        let module = JITModule::new(JITBuilder::with_isa(
            isa,
            cranelift_module::default_libcall_names(),
        ));
        let ctx = module.make_context();
        Some(Jit {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            inner: RefCell::new(Some(Inner {
                module,
                ctx,
                fctx: FunctionBuilderContext::new(),
                call_conv,
                helpers: rt::Helpers::new(),
                funcs: Vec::new(),
                pools: Vec::new(),
                layout: None,
                insns: 0,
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
        }
        i.layout.is_some()
    }

    /// The entry point of compiled function `func`.
    fn entry(&self, func: u32) -> Option<*const u8> {
        self.inner
            .borrow()
            .as_ref()
            .and_then(|i| i.funcs.get(func as usize).copied())
    }

    /// What this JIT compiled so far.
    pub fn stats(&self) -> JitStats {
        self.inner
            .borrow()
            .as_ref()
            .map_or_else(JitStats::default, |i| JitStats {
                functions: i.funcs.len(),
                instructions: i.insns,
            })
    }
}

impl Inner {
    fn compile(&mut self, code: &CodeBlock) -> Option<u32> {
        let sig = codegen::entry_signature(self.call_conv);
        let id = self.module.declare_anonymous_function(&sig).ok()?;
        self.ctx.func.signature = sig;
        let config = self.module.target_config();
        let pool = codegen::pool(code);
        let ok = codegen::translate(
            &mut self.ctx.func,
            &mut self.fctx,
            code,
            codegen::Data {
                pool: &pool,
                obj: self.layout.as_deref(),
            },
            &self.helpers,
            self.call_conv,
            config,
        )
        .is_some()
            && self.module.define_function(id, &mut self.ctx).is_ok();
        self.module.clear_context(&mut self.ctx);
        if !ok {
            return None;
        }
        self.module.finalize_definitions().ok()?;
        let index = u32::try_from(self.funcs.len()).ok()?;
        self.funcs.push(self.module.get_finalized_function(id));
        self.pools.push(pool);
        self.insns += code.insns.len();
        Some(index)
    }
}

impl JitBackend for Jit {
    fn id(&self) -> u32 {
        self.id
    }

    fn compile(&self, code: &CodeBlock) -> Option<u32> {
        self.inner.borrow_mut().as_mut()?.compile(code)
    }

    fn enter(&self, vm: &mut Vm, func: u32, pc: u32) -> i64 {
        // Copy the entry point out: compiled code may re-enter the VM, which
        // may compile (borrowing `inner` mutably) or enter again.
        match self.entry(func) {
            Some(code) => rt::run(self, code, vm, pc),
            None => i64::from(pc),
        }
    }
}

impl Drop for Jit {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.get_mut().take() {
            rt::free(inner.module);
        }
    }
}

/// Whether the JIT supports the host machine.
pub fn supported() -> bool {
    cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) && rt::layout_ok()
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
            vm.set_jit(Some(Rc::new(jit)), threshold);
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests;
