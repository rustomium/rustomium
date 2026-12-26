//! The runtime side of compiled code: the context block compiled code
//! works on, the entry trampoline and the helpers compiled code calls.
//!
//! This is the only module of the crate (and of the JavaScript engine)
//! with `unsafe` code. Its invariants:
//!
//! * Compiled code is entered only through [`run`], with a context block
//!   that lives on `run`'s stack frame for the whole call and a VM pointer
//!   derived from the `&mut Vm` passed to `run`, which is not used
//!   otherwise until the call returns; or, for a direct call, by
//!   [`vm_call`] with the caller's context block (pointed at the callee's
//!   frame), nested inside a helper of that same `run`. Helpers re-borrow the VM from that
//!   pointer for the duration of one VM call each, so at most one `&mut Vm`
//!   is live at a time.
//! * The register/argument pointers in the context always point into the
//!   VM's current value stack: every helper that calls into the VM (which
//!   may resize the stack) refreshes them before returning, and compiled
//!   code reloads them from the context after every helper call.
//! * Compiled code only stores valid [`RawValue`] bit patterns into the
//!   VM's storage, all of which is raw (registers, arguments, the
//!   accumulator, `this`, environment slots, property slots, elements and
//!   global lexical bindings; see [`oxide_js_vm::value::layout`]) and owns
//!   nothing: strings, symbols and BigInts are entries of the VM's
//!   primitive table, which compiled code copies bitwise. A string, symbol or BigInt
//!   stored into raw heap storage is marked escaped ([`h_escape`],
//!   `write_barrier`) after the cell passed the write barrier for it (old
//!   cells are remembered).
//! * Panics never unwind through compiled frames: helpers catch them and
//!   `run` resumes them once compiled code has returned.

#![allow(unsafe_code)]

use std::any::Any;
use std::mem::offset_of;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::ptr::null_mut;

use oxide_js_bytecode::code::InlineCache;
use oxide_js_vm::Vm;
use oxide_js_vm::compact_header;
use oxide_js_vm::ic::{self, FLAG_LENGTH};
use oxide_js_vm::jit::{
    CALL_NATIVE, CALL_NOT_NATIVE, CELL_OBJECT, ELEMENTS_DENSE, ENTER_BASE, EXEC_NOT_LIGHT,
    EXIT_FRAMES, EXIT_THROW, JitCallOp, JitLayout, NAMED_SHAPED, RETURN_BIT,
};
use oxide_js_vm::object::kind_tags;

use crate::Jit;
use oxide_js_vm::value::{ObjRef, RawValue, Value, raw_layout};

/// Exit code of a helper that caught a panic (see the module docs).
pub(crate) const EXIT_PANIC: i64 = -3;

/// The context block compiled code receives (its first parameter).
#[repr(C)]
pub(crate) struct Ctx {
    /// Register 0 of the frame.
    regs: *mut RawValue,
    /// Argument 0 of the frame.
    args: *mut RawValue,
    /// Number of arguments passed.
    argc: u64,
    /// The VM's accumulator.
    acc: *mut RawValue,
    /// The frame's `this` value.
    this: *mut RawValue,
    /// Instructions left until the next safepoint.
    budget: i64,
    /// The budget at the last safepoint.
    quantum: i64,
    vm: *mut Vm,
    /// The backend running this code (to find callees' compiled code).
    jit: *const Jit,
    /// The lowest native stack address compiled code calls compiled code
    /// directly at (see `Vm::jit_native_stack_floor`).
    stack_floor: usize,
    /// The backend's frame templates of getters ([`getter_sites`]).
    getters: *const CallSite,
    panic: Option<Box<dyn Any + Send>>,
}

/// Field offsets for the code generator.
pub(crate) const OFF_REGS: i32 = offset_of!(Ctx, regs) as i32;
pub(crate) const OFF_ARGS: i32 = offset_of!(Ctx, args) as i32;
pub(crate) const OFF_ARGC: i32 = offset_of!(Ctx, argc) as i32;
pub(crate) const OFF_ACC: i32 = offset_of!(Ctx, acc) as i32;
pub(crate) const OFF_BUDGET: i32 = offset_of!(Ctx, budget) as i32;
pub(crate) const OFF_THIS: i32 = offset_of!(Ctx, this) as i32;
pub(crate) const OFF_VM: i32 = offset_of!(Ctx, vm) as i32;
pub(crate) const OFF_STACK_FLOOR: i32 = offset_of!(Ctx, stack_floor) as i32;
pub(crate) const OFF_GETTERS: i32 = offset_of!(Ctx, getters) as i32;

/// Signature of compiled code: `(ctx, pc) -> exit code`.
type Entry = unsafe extern "C" fn(*mut Ctx, u32) -> i64;

/// Addresses of the helpers, embedded in compiled code.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Helpers {
    /// [`h_exec`]: `(ctx, pc) -> next pc or exit code`.
    pub(crate) exec: i64,
    /// [`h_exec_light`]: as `exec`, for some instructions.
    pub(crate) exec_light: i64,
    /// [`h_light`]: `(ctx, operation, x, y, pc) -> next pc or exit code`
    /// (the property helpers' signature).
    pub(crate) light: i64,
    /// [`h_light_v`]: as `light`, the value's word or the hole.
    pub(crate) light_v: i64,
    /// [`h_for_in_next`]: as `exec`, for `ForInNext`.
    pub(crate) for_in_next: i64,
    /// [`h_get_arg_keyed`]: as `exec`, for `GetArgKeyed`.
    pub(crate) get_arg_keyed: i64,
    /// [`h_iter`]: as `exec`, for the iteration instructions.
    pub(crate) iter: i64,
    /// [`h_call`]: `(ctx, call site) -> next pc or exit code`, for `Call`.
    pub(crate) call: i64,
    /// [`h_call_intrinsic`]: `(ctx, call site, which) -> next pc or
    /// CALL_NOT_NATIVE`.
    pub(crate) call_intrinsic: i64,
    /// [`h_safepoint`]: `(ctx, pc) -> 0 or exit code`.
    pub(crate) safepoint: i64,
    /// [`h_truthy`]: `(ctx) -> 0 / 1`.
    pub(crate) truthy: i64,
    /// [`h_finish`]: `(ctx, call site, depth, exit code) -> next pc or
    /// exit code`.
    pub(crate) finish: i64,
    /// [`h_escape`]: `(ctx, raw heap dst ptr, raw src ptr)`.
    pub(crate) escape: i64,
    /// [`h_strict_eq`]: `(ctx, ptr, ptr) -> 0 / 1`.
    pub(crate) strict_eq: i64,
    /// [`h_get_named_fast`], [`h_set_named_fast`], [`h_define_named_fast`],
    /// [`h_set_keyed_fast`]: `(ctx, object ptr, site or key ptr, layout) ->
    /// 1 if done / 0`.
    pub(crate) get_named_fast: i64,
    /// [`h_get_named_mega`]: `(ctx, object ptr, site, name constant ptr)
    /// -> 1 if done / 0`.
    pub(crate) get_named_mega: i64,
    /// [`h_get_keyed_str`]: `(ctx, object ptr, keyed site, key ptr) -> 1 if
    /// done / 0`.
    pub(crate) get_keyed_str: i64,
    /// [`h_get_named_accessor`]: as [`h_get_named`].
    pub(crate) get_named_accessor: i64,
    /// [`h_get_named_mega_name`]: `(ctx, object ptr, site, name constant
    /// index) -> 1 if done / 0`.
    pub(crate) get_named_mega_name: i64,
    /// [`h_call_getter`]: as [`h_get_named`], with the getter word in place
    /// of the site.
    pub(crate) call_getter: i64,
    /// [`h_finish_getter`]: as [`h_finish`], with the pc in place of the
    /// call site.
    pub(crate) finish_getter: i64,
    pub(crate) set_named_fast: i64,
    pub(crate) define_named_fast: i64,
    pub(crate) set_keyed_fast: i64,
    /// [`h_verify_keyed`]: `(ctx, receiver ptr, key ptr, value word, has)`.
    pub(crate) verify_keyed: i64,
    /// [`h_set_keyed_str`]: as [`h_set_keyed_fast`] (string keys and
    /// what the element path leaves).
    pub(crate) set_keyed_str: i64,
    /// [`h_lda_global_fast`], [`h_sta_global_fast`]: the same signature,
    /// with the site in place of the object.
    pub(crate) lda_global_fast: i64,
    pub(crate) sta_global_fast: i64,
    /// [`h_binary_fast`]: the same signature, with the pc in place of the
    /// object.
    pub(crate) binary_fast: i64,
    /// [`h_get_named`], [`h_set_named`], [`h_lda_global`],
    /// [`h_sta_global`]: `(ctx, operand, name, site ptr, pc) -> next pc or
    /// exit code`.
    pub(crate) get_named: i64,
    pub(crate) set_named: i64,
    pub(crate) lda_global: i64,
    pub(crate) sta_global: i64,
    /// [`h_get_keyed`], [`h_set_keyed`], [`h_lda_env`], [`h_sta_env`]:
    /// the same signature (the site is unused).
    pub(crate) get_keyed: i64,
    pub(crate) set_keyed: i64,
    pub(crate) lda_env: i64,
    pub(crate) sta_env: i64,
    /// [`h_tier_up`]: `(ctx, slot, pc) -> 0 / 1`.
    pub(crate) tier_up: i64,
    /// [`h_deopt`]: `(ctx, slot, reason)`.
    pub(crate) deopt: i64,
    /// [`h_to_int32`]: `(f64) -> i32`.
    pub(crate) to_int32: i64,
    /// [`h_fmod`]: `(f64, f64) -> f64`.
    pub(crate) fmod: i64,
    /// [`h_frame_regs`]: `(ctx, depth) -> register 0`.
    pub(crate) frame_regs: i64,
    /// [`h_depth`]: `(ctx) -> frames`.
    pub(crate) depth: i64,
    /// [`h_math`]: `(op, x, y) -> f64`.
    pub(crate) math: i64,
    /// [`h_char_code_at`]: `(ctx, string, f64) -> i32`.
    pub(crate) char_code_at: i64,
    /// [`h_from_char_code`]: `(ctx, dst, f64)`.
    pub(crate) from_char_code: i64,
    /// [`h_str_length`]: `(ctx, string) -> i32`.
    pub(crate) str_length: i64,
    /// [`h_exec_inlined`]: `(ctx, pc, levels) -> 0 or exit code`.
    pub(crate) exec_inlined: i64,
    /// [`h_finish_lazy`]: `(ctx, depth, exit code, pc, levels) -> 0 or exit code`.
    pub(crate) finish_lazy: i64,
    /// [`h_call_lazy`]: `(ctx, site, regs, pc and levels, virt) -> 0 or exit code`.
    pub(crate) call_lazy: i64,
    /// [`h_call_wasm`]: `(ctx, function, slots, pc and levels, virt) -> 0
    /// or exit code` (0 without the `wasm` feature).
    pub(crate) call_wasm: i64,
    /// [`h_accessor_lazy`]: `(ctx, site, receiver ptr, value ptr, name ptr, virt, levels, store and pc) -> 0 or exit code`.
    pub(crate) accessor_lazy: i64,
    /// [`h_push_virtual`]: `(ctx, site, slot, reason, callee slot, receiver ptr) -> frames or exit
    /// code`.
    pub(crate) push_virtual: i64,
    /// [`h_materialize`]: `(ctx, descriptor, buffer, reason and mode) -> 0 or exit code`.
    pub(crate) materialize: i64,
    /// [`h_field_barrier`]: `(ctx, object, value)`.
    pub(crate) field_barrier: i64,
    /// [`h_check_root`]: `(ctx, word, pc)`.
    pub(crate) check_root: i64,
    /// [`h_array_push`]: `(ctx, this, value) -> length or -1`.
    pub(crate) array_push: i64,
    /// [`h_reserve_roots`]: `(ctx, n) -> 0 or exit code`.
    pub(crate) reserve_roots: i64,
    /// [`h_revalidate`]: `(ctx, deps) -> 1 valid / 0`.
    pub(crate) revalidate: i64,
    /// [`h_value_op`]: `(ctx, op, imm, ptr, ptr) -> word`.
    pub(crate) value_op: i64,
    /// [`h_named_get_v`], [`h_named_set_v`]: `(ctx, object ptr, site,
    /// layout, name or value ptr) -> word / 1 if done`.
    pub(crate) named_get_v: i64,
    pub(crate) named_set_v: i64,
    /// [`h_keyed_get_v`], [`h_keyed_set_v`]: `(ctx, object ptr, key ptr,
    /// keyed site or value ptr) -> word / 1 if done`.
    pub(crate) keyed_get_v: i64,
    pub(crate) keyed_set_v: i64,
    /// The JIT's shared stubs (`codegen::stubs`; all 0 while it has none).
    pub(crate) stubs: crate::codegen::stubs::StubTable,
}

impl Helpers {
    pub(crate) fn new() -> Helpers {
        Helpers {
            exec: h_exec as *const () as i64,
            exec_light: h_exec_light as *const () as i64,
            light: h_light as *const () as i64,
            light_v: h_light_v as *const () as i64,
            for_in_next: h_for_in_next as *const () as i64,
            get_arg_keyed: h_get_arg_keyed as *const () as i64,
            iter: h_iter as *const () as i64,
            call: h_call as *const () as i64,
            call_intrinsic: h_call_intrinsic as *const () as i64,
            safepoint: h_safepoint as *const () as i64,
            truthy: h_truthy as *const () as i64,
            finish: h_finish as *const () as i64,
            escape: h_escape as *const () as i64,
            strict_eq: h_strict_eq as *const () as i64,
            get_named_fast: h_get_named_fast as *const () as i64,
            get_named_accessor: h_get_named_accessor as *const () as i64,
            get_named_mega_name: h_get_named_mega_name as *const () as i64,
            call_getter: h_call_getter as *const () as i64,
            finish_getter: h_finish_getter as *const () as i64,
            get_named_mega: h_get_named_mega as *const () as i64,
            get_keyed_str: h_get_keyed_str as *const () as i64,
            set_named_fast: h_set_named_fast as *const () as i64,
            define_named_fast: h_define_named_fast as *const () as i64,
            set_keyed_fast: h_set_keyed_fast as *const () as i64,
            set_keyed_str: h_set_keyed_str as *const () as i64,
            verify_keyed: h_verify_keyed as *const () as i64,
            lda_global_fast: h_lda_global_fast as *const () as i64,
            sta_global_fast: h_sta_global_fast as *const () as i64,
            binary_fast: h_binary_fast as *const () as i64,
            get_named: h_get_named as *const () as i64,
            set_named: h_set_named as *const () as i64,
            lda_global: h_lda_global as *const () as i64,
            sta_global: h_sta_global as *const () as i64,
            get_keyed: h_get_keyed as *const () as i64,
            set_keyed: h_set_keyed as *const () as i64,
            lda_env: h_lda_env as *const () as i64,
            sta_env: h_sta_env as *const () as i64,
            tier_up: h_tier_up as *const () as i64,
            deopt: h_deopt as *const () as i64,
            to_int32: h_to_int32 as *const () as i64,
            fmod: h_fmod as *const () as i64,
            frame_regs: h_frame_regs as *const () as i64,
            depth: h_depth as *const () as i64,
            math: h_math as *const () as i64,
            char_code_at: h_char_code_at as *const () as i64,
            from_char_code: h_from_char_code as *const () as i64,
            str_length: h_str_length as *const () as i64,
            push_virtual: h_push_virtual as *const () as i64,
            materialize: h_materialize as *const () as i64,
            exec_inlined: h_exec_inlined as *const () as i64,
            finish_lazy: h_finish_lazy as *const () as i64,
            call_lazy: h_call_lazy as *const () as i64,
            #[cfg(feature = "wasm")]
            call_wasm: h_call_wasm as *const () as i64,
            #[cfg(not(feature = "wasm"))]
            call_wasm: 0,
            accessor_lazy: h_accessor_lazy as *const () as i64,
            field_barrier: h_field_barrier as *const () as i64,
            check_root: h_check_root as *const () as i64,
            array_push: h_array_push as *const () as i64,
            reserve_roots: h_reserve_roots as *const () as i64,
            revalidate: h_revalidate as *const () as i64,
            value_op: h_value_op as *const () as i64,
            named_get_v: h_named_get_v as *const () as i64,
            named_set_v: h_named_set_v as *const () as i64,
            keyed_get_v: h_keyed_get_v as *const () as i64,
            keyed_set_v: h_keyed_set_v as *const () as i64,
            stubs: crate::codegen::stubs::StubTable::default(),
        }
    }
}

/// Points the context at the VM's top frame.
fn refresh(ctx: &mut Ctx, vm: &mut Vm) {
    let f = vm.jit_frame();
    ctx.regs = f.regs;
    ctx.args = f.args;
    ctx.this = f.this;
    ctx.argc = u64::from(f.argc);
}

/// Runs compiled function `code` for `vm`'s top frame from `pc`.
pub(crate) fn run(jit: &Jit, code: *const u8, vm: &mut Vm, pc: u32) -> i64 {
    let (budget, quantum) = vm.jit_budget();
    let mut ctx = Ctx {
        regs: null_mut(),
        args: null_mut(),
        argc: 0,
        acc: null_mut(),
        this: null_mut(),
        budget,
        quantum,
        vm: null_mut(),
        jit,
        stack_floor: vm.jit_native_stack_floor(),
        getters: jit.getters.as_ptr(),
        panic: None,
    };
    refresh(&mut ctx, vm);
    let vmp: *mut Vm = &raw mut *vm;
    ctx.vm = vmp;
    ctx.acc = vmp
        .cast::<u8>()
        .wrapping_add(Vm::jit_acc_offset())
        .cast::<RawValue>();
    // SAFETY: `code` is the entry of a function finalized by our
    // `JITModule` (still alive: the backend owns it and frees it only on
    // drop, which cannot happen while `enter` borrows it), generated by
    // `codegen::translate` or the template baseline (`tpl::templates`,
    // whose prologue and epilogue keep the host's callee-saved registers
    // and stack alignment) for exactly the `Entry` signature in the host's
    // default calling convention, which is `extern "C"`.
    let entry = unsafe { std::mem::transmute::<*const u8, Entry>(code) };
    // Replaced optimized code is freed only while no activation is running
    // (`Inner::sweep`).
    jit.running.set(jit.running.get() + 1);
    // SAFETY: see the module docs: `ctx` outlives the call, its pointers
    // are valid for the top frame, and the VM is reached only through
    // `ctx.vm` until the call returns.
    let r = unsafe { entry(&mut ctx, pc) };
    jit.running.set(jit.running.get() - 1);
    if let Some(p) = ctx.panic.take() {
        resume_unwind(p);
    }
    // `vmp` is no longer used: the borrow `vm` it came from is usable again.
    vm.set_jit_budget(ctx.budget, ctx.quantum);
    r
}

/// Runs `f` with the VM of `ctx`, refreshing the frame pointers after it
/// and converting a panic into [`EXIT_PANIC`].
///
/// # Safety
///
/// `ctx` must be the context block of a live [`run`] call.
unsafe fn with_vm(ctx: *mut Ctx, f: impl FnOnce(&mut Vm) -> i64) -> i64 {
    // SAFETY: the caller guarantees `ctx` is live; compiled code holds no
    // reference to it while a helper runs.
    let ctx = unsafe { &mut *ctx };
    // SAFETY: `ctx.vm` comes from the `&mut Vm` given to `run`, which is not
    // used while compiled code runs; this is the only live borrow.
    let vm = unsafe { &mut *ctx.vm };
    // The budget lives in the context while compiled code runs and in the
    // VM while the VM runs (nested compiled code continues it).
    let (budget, quantum) = ctx_budget(ctx);
    vm.set_jit_budget(budget, quantum);
    match catch_unwind(AssertUnwindSafe(|| f(vm))) {
        Ok(r) => {
            refresh(ctx, vm);
            (ctx.budget, ctx.quantum) = vm.jit_budget();
            r
        }
        Err(p) => {
            ctx.panic = Some(p);
            EXIT_PANIC
        }
    }
}

/// The step budget and quantum of `ctx`, read as two separate words:
/// compiled code has just stored them one word at a time, and a single
/// wide load of both (what the compiler would merge two plain reads into)
/// cannot be forwarded from those stores and waits for them to retire.
#[inline(always)]
fn ctx_budget(ctx: &Ctx) -> (i64, i64) {
    // SAFETY: both are plain `i64` fields of a live, aligned `Ctx`.
    unsafe {
        (
            std::ptr::read_volatile(&raw const ctx.budget),
            std::ptr::read_volatile(&raw const ctx.quantum),
        )
    }
}

/// [`with_vm`] for helpers that never call into JavaScript, allocate or
/// resize the VM's stacks (the frame pointers and the step budget stay
/// valid, so neither is synchronized).
///
/// # Safety
///
/// As for [`with_vm`].
unsafe fn with_vm_light(ctx: *mut Ctx, f: impl FnOnce(&mut Vm) -> i64) -> i64 {
    // SAFETY: as for `with_vm`.
    let ctx = unsafe { &mut *ctx };
    // SAFETY: as for `with_vm`.
    let vm = unsafe { &mut *ctx.vm };
    match catch_unwind(AssertUnwindSafe(|| f(vm))) {
        Ok(r) => r,
        Err(p) => {
            ctx.panic = Some(p);
            EXIT_PANIC
        }
    }
}

/// [`with_vm`] for a helper of instruction `pc` that may push a frame:
/// when the VM asks for it ([`ENTER_BASE`]), runs the callee's compiled
/// code directly with the same context block (the budget continues) and
/// finishes the call (see [`finish_call`]).
///
/// # Safety
///
/// As for [`with_vm`].
unsafe fn vm_call(ctx: *mut Ctx, pc: u32, f: impl FnOnce(&mut Vm) -> i64) -> i64 {
    // SAFETY: forwarded from the caller.
    let r = unsafe { with_vm(ctx, f) };
    if r > ENTER_BASE {
        return r;
    }
    let func = (ENTER_BASE - r) as u32;
    // SAFETY: the context block is live (see above) and no reference into
    // it is held while this short borrow exists.
    let jit = unsafe { &*(*ctx).jit };
    // SAFETY: as for `with_vm`.
    unsafe { enter_callee(ctx, pc, jit.entry(func)) }
}

/// Runs the compiled code `entry` of the frame a call instruction at `pc`
/// just pushed (the top frame, which the context block points at) and
/// finishes the call; with `None` (its machine code is not ready), runs the
/// frame in a nested interpreter loop instead.
///
/// # Safety
///
/// As for [`with_vm`]; `entry` must be a finalized entry of the running
/// backend compiled from the top frame's code block.
unsafe fn enter_callee(ctx: *mut Ctx, pc: u32, entry: Option<*const u8>) -> i64 {
    let Some(code) = entry else {
        // SAFETY: forwarded from the caller.
        return unsafe { with_vm(ctx, Vm::jit_run_top_nested) };
    };
    // SAFETY: the context block is live and no reference into it or to
    // the VM is held while this short borrow exists.
    let depth = unsafe { (*(*ctx).vm).jit_depth() };
    // SAFETY: `code` is a finalized entry of the running backend (either
    // baseline), compiled from the code of the frame just pushed (the top
    // frame, which the context block points at after `with_vm`); see `run`.
    let r = unsafe {
        let entry = std::mem::transmute::<*const u8, Entry>(code);
        entry(ctx, 0)
    };
    // SAFETY: forwarded from the caller.
    unsafe { finish_call(ctx, depth, pc, r) }
}

/// Finishes a direct call: the callee's compiled code (whose frame was the
/// top one, `depth` frames deep) returned `r`. A return (the common case)
/// pops the callee's frame without any other VM work; everything else goes
/// through [`Vm::jit_return`].
///
/// # Safety
///
/// As for [`with_vm`].
unsafe fn finish_call(ctx: *mut Ctx, depth: usize, pc: u32, r: i64) -> i64 {
    if r == EXIT_PANIC {
        return r;
    }
    if r >= 0 && r & RETURN_BIT != 0 {
        // SAFETY: as for `with_vm_light`; the pop drops values (no
        // JavaScript runs) and shrinks the stacks, so the frame pointers
        // are refreshed (the budget lives in the context block throughout).
        unsafe {
            let done = with_vm_light(ctx, |vm| {
                if vm.jit_depth() != depth {
                    return 0;
                }
                vm.jit_pop_return();
                1
            });
            if done == 1 {
                refresh(&mut *ctx, &mut *(*ctx).vm);
                return i64::from(pc) + 1;
            }
            if done == EXIT_PANIC {
                return EXIT_PANIC;
            }
        }
    }
    // SAFETY: as for `with_vm`.
    unsafe { with_vm(ctx, |vm| vm.jit_return(depth, pc, r)) }
}

/// Words of a frame template in a [`CallSite`] (frame records are smaller,
/// see [`probe`]).
pub(crate) const TEMPLATE_WORDS: usize = 32;

/// A call site of compiled code: the instruction's operands, the compiled
/// entry of the callee it called last (the cache of [`h_call`]) and, once
/// such a callee was called, a template of the callee's frame record:
/// compiled code then pushes and pops the frames of calls of the same
/// callee code itself (see `codegen::calls` and
/// [`oxide_js_vm::jit::JitFrameLayout`]). The backend keeps the sites
/// alive as long as the code (compiled code embeds their addresses); only
/// the thread running the code uses them.
#[derive(Debug)]
#[repr(C)]
pub(crate) struct CallSite {
    /// 1 when the template below is valid.
    ready: std::cell::Cell<u64>,
    /// The address of the callee's optimized entry (in its `OptSlot`), or
    /// of `no_opt` (valid with `ready`): compiled code calls optimized
    /// callees directly, not through their baseline prologue.
    opt_entry: std::cell::Cell<usize>,
    no_opt: std::cell::Cell<usize>,
    /// The callee's compiled entry (valid with `ready`).
    entry: std::cell::Cell<*const u8>,
    /// The callee code's register count.
    num_regs: std::cell::Cell<u64>,
    /// 1: `this` is passed as is; 0: sloppy (see
    /// `Vm::jit_template_this_mode`).
    this_mode: std::cell::Cell<u64>,
    /// The handle of the callee realm's global `this` (sloppy callees).
    global_this: std::cell::Cell<u64>,
    /// The backend's function index of the cached entry (`u32::MAX`: none).
    pub(crate) func: std::cell::Cell<u32>,
    pub(crate) op: JitCallOp,
    template: [std::cell::Cell<u64>; TEMPLATE_WORDS],
    /// The code of the callee the template was captured from and the
    /// number of captures of another callee (the optimizing tier inlines
    /// monomorphic sites).
    pub(crate) callee: std::cell::RefCell<Option<std::rc::Rc<oxide_js_bytecode::code::CodeBlock>>>,
    pub(crate) captures: std::cell::Cell<u32>,
    /// The callees captured (up to [`POLY_TARGETS`], in order of first
    /// capture) with their code words, function indexes and capture
    /// counts, for polymorphic inlining (design-jsir.md §4.4, §14.25);
    /// `poly_overflow` once another one was captured.
    pub(crate) targets: std::cell::RefCell<Vec<CallTarget>>,
    pub(crate) poly_overflow: std::cell::Cell<bool>,
    /// The site called a function through another (`f.call(...)`: the
    /// frame pushed is not the callee register's function's; design-
    /// jsir.md §14.26): calls out of inlined code forward `call`.
    pub(crate) through: std::cell::Cell<bool>,
    /// Calls through the site without a template while its callee had no
    /// compiled code yet (its baseline compilation pending or not asked
    /// for): a template is coming, which the optimizing tier waits for
    /// (design-jsir.md §14.32). Cleared when the tier looks at it.
    pub(crate) waiting: std::cell::Cell<u32>,
    /// The slot of a function whose JSIR compilation refused this site for
    /// "no template" while it was waiting (null: none): when the site gets
    /// its template, that compilation is redone (design-jsir.md §14.32).
    pub(crate) wanted: std::cell::Cell<*const OptSlot>,
    /// Whether `waiting` was ever set (statistics: "no template: waited").
    pub(crate) waited: std::cell::Cell<bool>,
    /// The behaviour (`NativeData::f`) of the native callees called
    /// through the site ([`h_call`]): 0 none yet, [`NATIVE_MANY`] several.
    /// The optimizing tier runs `Math` built-ins inline by this identity
    /// (`var sin = Math.sin; sin(x)`), guarded at run time.
    pub(crate) native: std::cell::Cell<usize>,
    /// The callee register's word at the last native call (the callee is
    /// looked at again only when it changes).
    native_word: std::cell::Cell<u64>,
    /// The frame templates of a site that called several callees: null,
    /// or the first of the [`LAZY_WAYS`] ways of `poly_ways` (one callee
    /// each). Compiled code whose callee is not the template's looks for it
    /// there before it takes [`h_call`], which fills the ways: such a site
    /// would otherwise take the helper, and have its template captured
    /// again, whenever its callee changed.
    poly: std::cell::Cell<*const CallSite>,
    poly_ways: std::cell::RefCell<Option<Box<LazySites>>>,
    /// Null, or the backend's frame templates by callee code
    /// ([`Jit::callee_sites`]) once the site called more callees than its
    /// ways hold and [`MEGA_CAPTURES`] of them in turn: compiled code looks
    /// for a callee of none of the ways there, and [`h_call`] captures its
    /// template there instead of into the ways.
    shared: std::cell::Cell<*const CallSite>,
    /// The WebAssembly function the site calls directly
    /// ([`call_wasm_direct`]).
    #[cfg(feature = "wasm")]
    pub(crate) wasm: crate::wasm::jscall::WasmSite,
}

/// [`CallSite::native`] of a site that called several native functions.
pub(crate) const NATIVE_MANY: usize = usize::MAX;

/// Captures of another callee after which a site of more than
/// [`POLY_TARGETS`] callees uses the templates all sites share
/// ([`CallSite::shared`]).
const MEGA_CAPTURES: u32 = 16;

/// Callees a call site records for polymorphic inlining.
pub(crate) const POLY_TARGETS: usize = 4;

/// Frame templates a call out of inlined code with lazy frames keeps
/// (design-jsir.md §14.26, `inline::lazy_ways`).
pub(crate) const LAZY_WAYS: usize = 4;

/// The frame templates of a call out of inlined code with lazy inlined
/// frames (design-jsir.md §14.26): up to [`LAZY_WAYS`] call sites of its
/// own, one per callee, instead of the inlined callee's site, which its
/// baseline code and the lazy call refreshed in turn whenever the site saw
/// several callees. Compiled code picks the way whose template has the
/// callee's code (`codegen::calls`); [`h_call_lazy`] captures a missing
/// callee into a free way, else into the next one in turn. Kept for the
/// backend's life (compiled code embeds the address).
#[derive(Debug)]
#[repr(C)]
pub(crate) struct LazySites {
    pub(crate) ways: [CallSite; LAZY_WAYS],
    next: std::cell::Cell<u32>,
}

/// The distance between two ways of a [`LazySites`].
pub(crate) const LAZY_WAY_STRIDE: i64 = std::mem::size_of::<CallSite>() as i64;

impl LazySites {
    pub(crate) fn new() -> LazySites {
        let op = JitCallOp {
            pc: 0,
            callee: 0,
            this: 0,
            args: 0,
            argc: 0,
        };
        LazySites {
            ways: std::array::from_fn(|_| CallSite::new(op)),
            next: std::cell::Cell::new(0),
        }
    }

    /// The way to capture callee `code` into: the one holding it, else a
    /// free one, else the next in turn.
    fn way_for(
        &self,
        code: Option<&std::rc::Rc<oxide_js_bytecode::code::CodeBlock>>,
        n: usize,
    ) -> &CallSite {
        let ways = &self.ways[..n.clamp(1, LAZY_WAYS)];
        if let Some(c) = code
            && let Some(w) = ways.iter().find(|w| {
                w.callee
                    .borrow()
                    .as_ref()
                    .is_some_and(|k| std::rc::Rc::ptr_eq(k, c))
            })
        {
            return w;
        }
        if let Some(w) = ways.iter().find(|w| !w.is_ready()) {
            return w;
        }
        let i = self.next.get() as usize % ways.len();
        self.next.set(self.next.get().wrapping_add(1));
        &ways[i]
    }

    /// The callees captured in any way (polymorphic inlining of the call
    /// at the next compilation, design-jsir.md §14.26), counts summed;
    /// `overflow` when a way recorded more callees than it kept.
    pub(crate) fn targets(&self) -> (Vec<CallTarget>, bool) {
        let mut out: Vec<CallTarget> = Vec::new();
        let mut overflow = false;
        for w in &self.ways {
            overflow |= w.poly_overflow.get();
            for t in w.targets.borrow().iter() {
                match out
                    .iter_mut()
                    .find(|e| std::rc::Rc::ptr_eq(&e.code, &t.code))
                {
                    Some(e) => e.count = e.count.saturating_add(t.count),
                    None => out.push(t.clone()),
                }
            }
        }
        if out.len() > POLY_TARGETS {
            overflow = true;
        }
        (out, overflow)
    }
}

/// Entries of a backend's table of getter frame templates (a power of two).
const GETTER_SITES: usize = 128;
/// The entry of a getter's code (what the function's `fn_code` holds): the
/// top bits of the product with this odd constant.
pub(crate) const GETTER_HASH: u64 = 0x9E37_79B9_7F4A_7C15;
pub(crate) const GETTER_SHIFT: u32 = 64 - GETTER_SITES.trailing_zeros();

/// The frame templates of the getters a backend's code calls: one call site
/// (its operands unused) per entry, direct-mapped by the getter's code.
/// Named loads share them, so a getter reached from many sites, or a site
/// that reaches many getters, has its frame pushed in machine code
/// (`codegen::calls::getter_direct_call`); [`h_call_getter`] fills them.
pub(crate) fn getter_sites() -> Box<[CallSite]> {
    template_table(GETTER_SITES)
}

/// Entries of a backend's table of callee frame templates (a power of two).
const CALLEE_SITES: usize = 512;
/// The entry of a callee's code: as for getters, with [`GETTER_HASH`].
pub(crate) const CALLEE_SHIFT: u32 = 64 - CALLEE_SITES.trailing_zeros();

/// The frame templates that call sites of many callees share
/// ([`CallSite::shared`]), as [`getter_sites`] keeps those of getters: an
/// event dispatcher, a module loader or an interpreter written in
/// JavaScript calls a hundred functions from one place, where every call
/// would otherwise take [`h_call`] and capture the site's template again.
pub(crate) fn callee_sites() -> Box<[CallSite]> {
    template_table(CALLEE_SITES)
}

/// `n` call sites without operands, for a table of frame templates.
fn template_table(n: usize) -> Box<[CallSite]> {
    let op = JitCallOp {
        pc: 0,
        callee: 0,
        this: 0,
        args: 0,
        argc: 0,
    };
    (0..n).map(|_| CallSite::new(op)).collect()
}

/// A callee a call site captured a template for ([`CallSite::targets`]).
#[derive(Debug, Clone)]
pub(crate) struct CallTarget {
    pub(crate) code: std::rc::Rc<oxide_js_bytecode::code::CodeBlock>,
    /// What the callee function's `fn_code` holds.
    pub(crate) code_word: u64,
    /// The backend's function index of its code.
    pub(crate) func: u32,
    pub(crate) count: u32,
}

/// Field offsets of [`CallSite`] for the code generator.
pub(crate) const SITE_READY: i32 = offset_of!(CallSite, ready) as i32;
pub(crate) const SITE_ENTRY: i32 = offset_of!(CallSite, entry) as i32;
pub(crate) const SITE_OPT_ENTRY: i32 = offset_of!(CallSite, opt_entry) as i32;
pub(crate) const SITE_NUM_REGS: i32 = offset_of!(CallSite, num_regs) as i32;
pub(crate) const SITE_THIS_MODE: i32 = offset_of!(CallSite, this_mode) as i32;
pub(crate) const SITE_GLOBAL_THIS: i32 = offset_of!(CallSite, global_this) as i32;
pub(crate) const SITE_TEMPLATE: i32 = offset_of!(CallSite, template) as i32;
pub(crate) const SITE_POLY: i32 = offset_of!(CallSite, poly) as i32;
pub(crate) const SITE_NATIVE: i32 = offset_of!(CallSite, native) as i32;
pub(crate) const SITE_SHARED: i32 = offset_of!(CallSite, shared) as i32;
/// Offsets of a call site's operands (`CallSite::op`), for the call stub.
pub(crate) const SITE_OP: i32 = offset_of!(CallSite, op) as i32;
pub(crate) const OP_PC: i32 = offset_of!(oxide_js_vm::jit::JitCallOp, pc) as i32;
pub(crate) const OP_CALLEE: i32 = offset_of!(oxide_js_vm::jit::JitCallOp, callee) as i32;
pub(crate) const OP_THIS: i32 = offset_of!(oxide_js_vm::jit::JitCallOp, this) as i32;
pub(crate) const OP_ARGS: i32 = offset_of!(oxide_js_vm::jit::JitCallOp, args) as i32;
pub(crate) const OP_ARGC: i32 = offset_of!(oxide_js_vm::jit::JitCallOp, argc) as i32;

impl CallSite {
    pub(crate) fn new(op: JitCallOp) -> CallSite {
        CallSite {
            ready: std::cell::Cell::new(0),
            opt_entry: std::cell::Cell::new(0),
            no_opt: std::cell::Cell::new(0),
            entry: std::cell::Cell::new(std::ptr::null()),
            num_regs: std::cell::Cell::new(0),
            this_mode: std::cell::Cell::new(0),
            global_this: std::cell::Cell::new(0),
            func: std::cell::Cell::new(u32::MAX),
            op,
            template: std::array::from_fn(|_| std::cell::Cell::new(0)),
            callee: std::cell::RefCell::new(None),
            captures: std::cell::Cell::new(0),
            targets: std::cell::RefCell::new(Vec::new()),
            poly_overflow: std::cell::Cell::new(false),
            through: std::cell::Cell::new(false),
            waiting: std::cell::Cell::new(0),
            wanted: std::cell::Cell::new(std::ptr::null()),
            waited: std::cell::Cell::new(false),
            native: std::cell::Cell::new(0),
            native_word: std::cell::Cell::new(0),
            poly: std::cell::Cell::new(std::ptr::null()),
            poly_ways: std::cell::RefCell::new(None),
            shared: std::cell::Cell::new(std::ptr::null()),
            #[cfg(feature = "wasm")]
            wasm: Default::default(),
        }
    }

    /// Records the top frame (just pushed for this site's call of a callee
    /// with function index `func` and compiled entry `entry`) as the
    /// template of one of the site's ways ([`CallSite::poly`]), made on
    /// the first call.
    ///
    /// # Safety
    ///
    /// As for [`CallSite::capture`].
    unsafe fn capture_way(
        &self,
        ctx: *mut Ctx,
        o: &ObjLayout,
        func: u32,
        entry: *const u8,
        opt: Option<usize>,
    ) {
        let mut ways = self.poly_ways.borrow_mut();
        let g = ways.get_or_insert_with(|| Box::new(LazySites::new()));
        // SAFETY: the contract; the context block is live and no mutable
        // reference to the VM is.
        unsafe {
            let w = g.way_for((*(*ctx).vm).jit_top_code().as_ref(), LAZY_WAYS);
            w.func.set(func);
            w.capture(ctx, o, entry, opt);
        }
        // The box is kept as long as the site: compiled code reads the
        // ways through this address.
        self.poly.set(g.ways.as_ptr());
    }

    /// Records a call of the native function with behaviour `f`
    /// ([`CallSite::native`]).
    fn note_native(&self, f: usize) {
        match self.native.get() {
            0 => self.native.set(f),
            g if g == f => {}
            _ => self.native.set(NATIVE_MANY),
        }
    }

    /// The native behaviour the site called, if it called one only.
    pub(crate) fn native_callee(&self) -> Option<usize> {
        let f = self.native.get();
        (f != 0 && f != NATIVE_MANY).then_some(f)
    }

    /// Records the top frame (just pushed for this site's call of a callee
    /// with compiled entry `entry`) as the site's frame template, if the VM
    /// allows it.
    ///
    /// # Safety
    ///
    /// `ctx` must be the context block of a live [`run`] whose backend has
    /// the checked layout `o`; no mutable reference to the VM may be live.
    unsafe fn capture(&self, ctx: *mut Ctx, o: &ObjLayout, entry: *const u8, opt: Option<usize>) {
        let f = &o.f;
        // SAFETY: as documented; the frame and value vectors are read in
        // place through the VM's offsets and the measured `Vec` layout, and
        // the top frame exists (it was just pushed).
        unsafe {
            let vm = &*(*ctx).vm;
            let Some((strict, global_this)) = vm.jit_template_this_mode() else {
                return;
            };
            let base = std::ptr::from_ref(vm).cast::<u8>();
            let frames = base.add(f.frames);
            let fptr = frames.add(o.vec_ptr as usize).cast::<*const u8>().read();
            let flen = frames.add(o.vec_len as usize).cast::<usize>().read();
            let stack = base.add(f.stack);
            let slen = stack.add(o.vec_len as usize).cast::<usize>().read();
            let top = fptr.add((flen - 1) * f.frame_size);
            let regs = top.add(f.frame_regs).cast::<usize>().read();
            for (i, w) in self.template.iter().enumerate().take(f.frame_size / 8) {
                w.set(top.add(i * 8).cast::<u64>().read_unaligned());
            }
            self.entry.set(entry);
            self.opt_entry
                .set(opt.unwrap_or(std::ptr::from_ref(&self.no_opt) as usize));
            self.num_regs.set((slen - regs) as u64);
            self.this_mode.set(u64::from(strict));
            self.global_this.set(global_this);
            self.ready.set(1);
            let code = vm.jit_top_code();
            let same = matches!(
                (&*self.callee.borrow(), &code),
                (Some(a), Some(b)) if std::rc::Rc::ptr_eq(a, b)
            );
            if let Some(c) = &code {
                self.note_target(c, self.template_word(f.frame_code / 8), self.func.get());
            }
            if !same {
                self.captures.set(self.captures.get().saturating_add(1));
                *self.callee.borrow_mut() = code;
            }
        }
    }

    /// Counts a capture of callee `code` ([`CallSite::targets`]).
    fn note_target(
        &self,
        code: &std::rc::Rc<oxide_js_bytecode::code::CodeBlock>,
        code_word: u64,
        func: u32,
    ) {
        let mut t = self.targets.borrow_mut();
        if let Some(e) = t.iter_mut().find(|e| std::rc::Rc::ptr_eq(&e.code, code)) {
            e.count = e.count.saturating_add(1);
            e.code_word = code_word;
            e.func = func;
        } else if t.len() < POLY_TARGETS {
            t.push(CallTarget {
                code: code.clone(),
                code_word,
                func,
                count: 1,
            });
        } else {
            self.poly_overflow.set(true);
        }
    }

    /// Whether the frame template is valid.
    pub(crate) fn is_ready(&self) -> bool {
        self.ready.get() != 0
    }

    /// Word `i` of the frame template.
    pub(crate) fn template_word(&self, i: usize) -> u64 {
        self.template.get(i).map_or(0, std::cell::Cell::get)
    }
}

/// A call of a WebAssembly function from compiled code, ready to run (see
/// [`wasm_direct`]).
#[cfg(feature = "wasm")]
struct WasmCall {
    func: std::rc::Rc<oxide_js_wasm::runtime::FuncInst>,
    realm: oxide_js_vm::object::RealmId,
    slots: [u64; crate::wasm::jscall::MAX_ARGS],
}

#[cfg(feature = "wasm")]
impl WasmCall {
    /// Runs the call as the callee's activation
    /// ([`Vm::jit_call_native_direct`]): the next pc (the result in the
    /// accumulator) or an exception's exit code.
    fn run(self, vm: &mut Vm, op: &JitCallOp) -> i64 {
        let WasmCall { func, realm, slots } = self;
        vm.jit_call_native_direct(op, realm, |vm| crate::wasm::jscall::call(vm, &func, slots))
    }
}

/// The call through `op` (of `site`) as a direct call of a WebAssembly
/// function (`wasm::jscall`): its callee register holds an Exported
/// Function of a numeric signature and its arguments are Numbers or
/// `undefined`, converted here. `None` (nothing done, nothing converted)
/// for any other call: the generic path makes it.
///
/// # Safety
///
/// `ctx` is the context block of the running compiled frame, whose
/// register file (`regs`) holds the callee and the arguments of `op`.
#[cfg(feature = "wasm")]
unsafe fn wasm_direct(ctx: *mut Ctx, site: &CallSite, op: &JitCallOp) -> Option<WasmCall> {
    use crate::wasm::jscall::{MAX_ARGS, convert_args};
    // SAFETY: the contract: `regs` is the running frame's register file
    // (no stack was resized since compiled code called the helper) and the
    // callee register and the arguments are in it; the shared reference to
    // the VM lives for the lookup only.
    unsafe {
        let regs = (*ctx).regs;
        let word = regs.add(op.callee as usize).cast::<u64>().read();
        let (func, realm) = site.wasm.lookup(&*(*ctx).vm, op.callee, word)?;
        let n = (op.argc as usize).min(func.ty.params.len()).min(MAX_ARGS);
        let mut args = [RawValue::Undefined; MAX_ARGS];
        for (i, a) in args.iter_mut().enumerate().take(n) {
            *a = regs.add(op.args as usize + i).read();
        }
        let slots = convert_args(&func, &args[..n])?;
        if crate::stats_enabled() {
            rt_count(|| "call wasm export directly".to_string());
        }
        Some(WasmCall { func, realm, slots })
    }
}

/// `Call` through call site `site` ([`Vm::jit_call_op`]) when compiled
/// code could not push the frame itself: a callee compiled by this backend
/// runs directly, its entry taken from the site's cache (guarded by the
/// function index), and its frame becomes the site's template.
extern "C" fn h_call(ctx: *mut Ctx, site: *const CallSite) -> i64 {
    // SAFETY: only called by compiled code, with its context block and one
    // of its call sites (alive as long as the code, only used on this
    // thread).
    unsafe {
        let site = &*site;
        if crate::stats_enabled() {
            let vm = &*(*ctx).vm;
            let mut d = vm.jit_callee_desc(site.op.callee);
            if d.ends_with("(FunctionCall)") || d.ends_with("(FunctionApply)") {
                d = format!("{d} -> {}", vm.jit_callee_desc(site.op.this));
            }
            rt_count(|| format!("call {d}"));
        }
        // Built-in callees: answered without a native activation
        // (`hasOwnProperty`, pure built-ins), else called directly.
        // The built-in a site calls is recorded for the optimizing tier
        // (`CallSite::native`), whichever way the call is answered.
        let note = || {
            // SAFETY: as above: `regs` is the running frame's register
            // file (the light call before resized no stack) and the
            // callee register is in it; the shared reference to the VM
            // lives for the read only.
            let w = (*ctx)
                .regs
                .add(site.op.callee as usize)
                .cast::<u64>()
                .read();
            if w != site.native_word.get() {
                site.native_word.set(w);
                if let Some(f) = (*(*ctx).vm).jit_callee_native(site.op.callee) {
                    site.note_native(f);
                }
            }
        };
        match with_vm_light(ctx, |vm| vm.jit_call_pure(&site.op)) {
            CALL_NOT_NATIVE => {}
            CALL_NATIVE => {
                note();
                #[cfg(feature = "wasm")]
                if let Some(call) = wasm_direct(ctx, site, &site.op) {
                    return with_vm(ctx, |vm| call.run(vm, &site.op));
                }
                let r = with_vm(ctx, |vm| vm.jit_call_native(&site.op));
                if r != CALL_NOT_NATIVE {
                    return r;
                }
            }
            r => {
                if r >= 0 {
                    note();
                }
                return r;
            }
        }
        let pc = site.op.pc;
        let jit = &*(*ctx).jit;
        // A callee without compiled code yet (design-jsir.md §14.32).
        let waits = !site.is_ready()
            && (*(*ctx).vm)
                .jit_callee_state(site.op.callee)
                .is_some_and(|s| {
                    s == 0
                        || (s != oxide_js_bytecode::code::JitInfo::FAILED
                            && (s >> 32) as u32 == jit.id
                            && jit.entry(s as u32).is_none())
                });
        let was_ready = site.is_ready();
        let r = with_vm(ctx, |vm| vm.jit_call_op(&site.op));
        if waits && !site.is_ready() {
            site.waiting.set(site.waiting.get().saturating_add(1));
            site.waited.set(true);
        }
        if r > ENTER_BASE {
            return r;
        }
        let func = (ENTER_BASE - r) as u32;
        if !site.through.get() && (*(*ctx).vm).jit_called_through(site.op.callee) {
            site.through.set(true);
        }
        let shared = !site.shared.get().is_null();
        let entry = if site.func.get() == func {
            Some(site.entry.get())
        } else {
            // Installs finished background compilations (the VM's fast
            // path does not ask the backend whether the callee is ready).
            if jit.entry(func).is_none() {
                let _ = crate::JitBackend::ready(jit, func);
            }
            let e = jit.entry(func);
            // (A site with shared templates keeps its own, which its entry
            // belongs to.)
            if let Some(e) = e
                && !shared
            {
                site.func.set(func);
                site.entry.set(e);
            }
            e
        };
        let captures = site.captures.get();
        if let (Some(e), Some(o)) = (entry, jit.layout())
            && shared
        {
            capture_by_code(ctx, &o, jit.callee_sites(), CALLEE_SHIFT, func, e);
        } else if let (Some(e), Some(o)) = (entry, jit.layout()) {
            let opt = jit.opt_entry_addr(func);
            site.capture(ctx, &o, e, opt);
            // A site of several callees keeps a template for each of the
            // last few.
            if site.is_ready() && site.captures.get() > 1 {
                site.capture_way(ctx, &o, func, e, opt);
                if site.poly_overflow.get() && site.captures.get() >= MEGA_CAPTURES {
                    site.shared.set(jit.callee_sites().as_ptr());
                }
            }
        }
        if crate::stats_enabled() {
            let k = if entry.is_none() {
                "callee not compiled"
            } else if shared {
                "shared templates"
            } else if !was_ready {
                "no template before"
            } else if site.captures.get() != captures {
                "other callee"
            } else {
                "same callee"
            };
            rt_count(|| format!("bytecode call: {k}"));
        }
        // A compilation that refused this site for "no template" is redone
        // once the callee returned (design-jsir.md §14.32).
        let wanted = if !was_ready && site.is_ready() {
            site.wanted.replace(std::ptr::null())
        } else {
            std::ptr::null()
        };
        if wanted.is_null() {
            return enter_callee(ctx, pc, entry);
        }
        jit.template_due((*wanted).func);
        let r = enter_callee(ctx, pc, entry);
        let vm = &*(*ctx).vm;
        if let Err(p) = catch_unwind(AssertUnwindSafe(|| jit.template_retries(vm)))
            && (*ctx).panic.is_none()
        {
            (*ctx).panic = Some(p);
        }
        r
    }
}

/// `Call` through call site `site` whose callee compiled code identified
/// as built-in `which` ([`Vm::jit_call_intrinsic`]): the next pc with the
/// result in the accumulator, or `CALL_NOT_NATIVE` (nothing done; compiled
/// code then takes [`h_call`]).
extern "C" fn h_call_intrinsic(ctx: *mut Ctx, site: *const CallSite, which: u32) -> i64 {
    // SAFETY: only called by compiled code, with its context block and one
    // of its call sites; the VM's fast path never calls into JavaScript,
    // collects garbage or resizes the stacks.
    unsafe {
        let site = &*site;
        if crate::stats_enabled() {
            let k = oxide_js_vm::jit::intrinsic::NAMES
                .get(which as usize)
                .copied()
                .unwrap_or("?");
            rt_count(|| format!("intrinsic {k}"));
        }
        with_vm_light(ctx, |vm| vm.jit_call_intrinsic(&site.op, which))
    }
}

/// Materializes the frame of a call that JSIR code ran inline
/// (`docs/design-jsir.md` §7.1, an inlined frame state): records the deopt
/// `reason` (`h_deopt`), sets the caller's pc after the call and pushes the
/// callee's frame as the call at `site` would have
/// ([`Vm::jit_push_inlined`], every register `undefined`). Returns the
/// number of frames or a negative exit code; compiled code then writes the
/// callee's registers and accumulator into the new frame and finishes the
/// call with [`h_finish`] from the callee's pc.
///
/// `callee`: the slot of the function whose inlined code failed the check
/// (null: none), which records it too (design-jsir.md §7.2: the optimizing
/// tier stops inlining it). Frames of several inlined levels are pushed one
/// call each; the first records the reason, the others pass
/// [`FORCED_EXIT`]. Also used without a deopt (`FORCED_EXIT`) to
/// materialize inlined frames around an instruction the VM runs
/// ([`h_exec_inlined`]). `this`: for a `new` run inline (the site is the
/// `New`'s, `docs/design-jsir.md` §14.24), the receiver: the frame is a
/// construct frame; null for a call.
extern "C" fn h_push_virtual(
    ctx: *mut Ctx,
    site: *const CallSite,
    slot: *const OptSlot,
    reason: u32,
    callee: *const OptSlot,
    this: *const RawValue,
) -> i64 {
    // SAFETY: only called by JSIR code, with its context block, one of its
    // call sites (of its own code or of an inlined callee's baseline code:
    // the backend keeps every function's sites as long as any code) and
    // its function's slot and an inlined callee's (boxed by the backend
    // for as long as any code), or null; `this` is null or a scratch word
    // of its machine frame holding a valid raw value.
    unsafe {
        // A forced exit (`OXJS_IR_DEOPT`) records nothing.
        if reason != FORCED_EXIT {
            h_deopt(ctx, slot, reason);
            if let Some(c) = callee.as_ref() {
                c.inline_deopts.set(c.inline_deopts.get().saturating_add(1));
            }
        }
        if crate::stats_enabled() {
            FRAMES_MATERIALIZED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let op = &(*site).op;
        // A `new` run inline: a construct frame with its receiver.
        match this.as_ref() {
            Some(&t) => with_vm(ctx, |vm| vm.jit_push_inlined_construct(op, t)),
            None => with_vm(ctx, |vm| vm.jit_push_inlined(op, &[])),
        }
    }
}

/// Where a value of a frame [`h_materialize`] pushes comes from: a word of
/// the buffer compiled code filled, or a constant word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MatSrc {
    Buf(u32),
    Word(u64),
}

/// An inlined frame of a [`MatDesc`].
#[derive(Debug)]
pub(crate) struct MatFrame {
    /// The call site pushing it (as for [`h_push_virtual`]).
    pub(crate) site: i64,
    /// A construct frame's receiver.
    pub(crate) construct: Option<MatSrc>,
    /// The frame's registers.
    pub(crate) regs: Vec<MatSrc>,
    /// The pc of the instruction of the frame below that pushes it.
    pub(crate) call_pc: u32,
    /// A frame no call site describes (an accessor, a function called
    /// through `apply` or `call`; design-jsir.md §14.26): pushed from these
    /// values (`site` unused).
    pub(crate) values: Option<MatValues>,
}

/// The values a [`MatFrame`] is pushed from.
#[derive(Debug)]
pub(crate) struct MatValues {
    pub(crate) func: MatSrc,
    pub(crate) this: MatSrc,
    pub(crate) args: Vec<MatSrc>,
    /// A setter's frame (its return gives the caller its argument).
    pub(crate) setter: bool,
}

/// The inlined frames of a frame state for [`h_materialize`] (design-
/// jsir.md §14.26: one shared helper instead of materialization code at
/// every exit of inlined code). Made by the lowering, kept by the backend
/// as long as the code (compiled code embeds its address).
#[derive(Debug)]
pub(crate) struct MatDesc {
    /// The compiled function's `OptSlot` (the deopt is recorded there).
    pub(crate) slot: i64,
    /// The innermost inlined callee's `OptSlot` (0: none).
    pub(crate) inner_slot: i64,
    /// Outermost first.
    pub(crate) frames: Vec<MatFrame>,
    /// The innermost frame's accumulator (`None`: the VM's holds it).
    pub(crate) acc: Option<MatSrc>,
    /// Where the innermost frame continues (an exit).
    pub(crate) resume_pc: u32,
}

/// Materialization descriptors (boxed: compiled code embeds their
/// addresses, which must not move when the vector grows).
#[allow(clippy::vec_box)]
pub(crate) type MatDescs = Vec<Box<MatDesc>>;

thread_local! {
    /// The descriptors the lowering made on this thread since the last
    /// [`take_mat_descs`] (the backend keeps them with the code).
    static MAT_DESCS: std::cell::RefCell<MatDescs> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Keeps `d` until [`take_mat_descs`]; returns its address.
pub(crate) fn add_mat_desc(d: MatDesc) -> i64 {
    let b = Box::new(d);
    let a = std::ptr::from_ref::<MatDesc>(&b) as i64;
    MAT_DESCS.with(|m| m.borrow_mut().push(b));
    a
}

/// The descriptors made on this thread since the last call.
pub(crate) fn take_mat_descs() -> MatDescs {
    MAT_DESCS.with(|m| std::mem::take(&mut *m.borrow_mut()))
}

/// Pushes the frame of [`MatValues`] `v` (as [`h_push_virtual`] does a
/// call site's: records the deopt `reason` against `slot` and `callee`).
///
/// # Safety
///
/// As for [`h_push_virtual`].
unsafe fn push_values(
    ctx: *mut Ctx,
    slot: *const OptSlot,
    reason: u32,
    callee: *const OptSlot,
    v: &MatValues,
    call_pc: u32,
    src: &dyn Fn(MatSrc) -> u64,
) -> i64 {
    let raw = |s: MatSrc| {
        let w = src(s);
        // SAFETY: the word is a valid raw value compiled code stored.
        unsafe { std::ptr::from_ref(&w).cast::<RawValue>().read() }
    };
    // SAFETY: as documented.
    unsafe {
        if reason != FORCED_EXIT {
            h_deopt(ctx, slot, reason);
            if let Some(c) = callee.as_ref() {
                c.inline_deopts.set(c.inline_deopts.get().saturating_add(1));
            }
        }
        if crate::stats_enabled() {
            FRAMES_MATERIALIZED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let args: Vec<RawValue> = v.args.iter().map(|&a| raw(a)).collect();
        let result = match (v.setter, args.first()) {
            (true, Some(&a)) => a,
            _ => RawValue::Empty,
        };
        let (func, this) = (raw(v.func), raw(v.this));
        with_vm(ctx, |vm| {
            vm.jit_push_inlined_values(func, this, &args, call_pc, result)
        })
    }
}

/// Mode bit of [`h_materialize`]: finish the innermost frame (an exit).
pub(crate) const MAT_FINISH: u64 = 1 << 32;

/// Materializes the inlined frames of descriptor `desc` (the compiled
/// function's own values are already written): pushes each frame as
/// [`h_push_virtual`] does (the first records `reason`), writes its
/// registers from the descriptor's constants and the words of `buf`, then
/// the innermost accumulator. With [`MAT_FINISH`] in `mode`, finishes the
/// innermost frame from its resume pc as [`h_finish`] does (an exit of
/// inlined code) and returns the exit code (`EXIT_FRAMES` instead of a pc
/// for two or more levels); else returns 0 (the frames stay pushed, for
/// [`h_exec_inlined`]) or a negative exit code.
extern "C" fn h_materialize(
    ctx: *mut Ctx,
    desc: *const MatDesc,
    buf: *const u64,
    mode: u64,
) -> i64 {
    // SAFETY: only called by JSIR code, with its context block, a
    // descriptor the backend keeps as long as the code and a buffer of its
    // machine frame holding the words the descriptor names.
    unsafe {
        let d = &*desc;
        let reason = mode as u32;
        let src = |s: MatSrc| match s {
            MatSrc::Buf(k) => *buf.add(k as usize),
            MatSrc::Word(w) => w,
        };
        let mut depth = 0;
        for (k, f) in d.frames.iter().enumerate() {
            let (r, c) = if k == 0 {
                (reason, d.inner_slot)
            } else {
                (FORCED_EXIT, 0)
            };
            let this = f.construct.map(src);
            let tp = this.as_ref().map_or(std::ptr::null(), |w| {
                std::ptr::from_ref(w).cast::<RawValue>()
            });
            let n = match &f.values {
                Some(v) => push_values(
                    ctx,
                    d.slot as *const OptSlot,
                    r,
                    c as *const OptSlot,
                    v,
                    f.call_pc,
                    &src,
                ),
                None => h_push_virtual(
                    ctx,
                    f.site as *const CallSite,
                    d.slot as *const OptSlot,
                    r,
                    c as *const OptSlot,
                    tp,
                ),
            };
            if n < 0 {
                return n;
            }
            depth = n;
            let regs = (*ctx).regs.cast::<u64>();
            for (i, &s) in f.regs.iter().enumerate() {
                regs.add(i).write(src(s));
            }
        }
        if let Some(a) = d.acc {
            (*ctx).acc.cast::<u64>().write(src(a));
        }
        if mode & MAT_FINISH == 0 {
            return 0;
        }
        let call_pc = d.frames.last().map_or(0, |f| f.call_pc);
        let r = finish_call(ctx, depth as usize, call_pc, i64::from(d.resume_pc));
        if d.frames.len() > 1 && r >= 0 {
            EXIT_FRAMES
        } else {
            r
        }
    }
}

/// Runs instruction `pc` of the top frame, the innermost of `levels`
/// inlined frames JSIR code just materialized ([`h_push_virtual`]), as
/// the baseline's bridge does ([`h_exec`]; a call or a frame the
/// instruction pushed runs to completion), then pops the inlined frames
/// ([`Vm::jit_pop_inlined`]): 0, with the result in the accumulator. Any
/// other result (an exception, a frame that continues in the interpreter
/// on its own) is the exit code; the frames stay, so the interpreter
/// unwinds and stack traces see them as for calls that were not inlined.
extern "C" fn h_exec_inlined(ctx: *mut Ctx, pc: u32, levels: u64) -> i64 {
    if crate::stats_enabled() {
        EXEC_INLINED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // SAFETY: the context block is live; the VM is only read.
        let code = unsafe { (*(*ctx).vm).jit_top_code() };
        if let Some(insn) = code.as_ref().and_then(|c| c.insns.get(pc as usize)) {
            let k = crate::inline::vm_kind(insn);
            EXEC_KINDS.with(|m| *m.borrow_mut().entry(k).or_insert(0) += 1);
        }
    }
    // SAFETY: only called by JSIR code, with its context block, right after
    // it pushed `levels` inlined frames (the top one runs `pc`).
    unsafe {
        // SAFETY: the context block is live and no reference into it or to
        // the VM is held while this short borrow exists.
        let depth = (*(*ctx).vm).jit_depth();
        let mut r = vm_call(ctx, pc, |vm| vm.jit_exec(pc));
        if r == EXIT_FRAMES {
            // A frame pushed by the instruction that its caller would leave
            // to the interpreter (deep native stack, another backend):
            // finished here, nested, as `Vm::jit_return` does.
            r = with_vm(ctx, Vm::jit_run_top_nested);
        }
        if r != i64::from(pc) + 1 {
            if r >= 0 {
                // A pc of the innermost inlined frame (the top frame), not
                // of the function's own: the frame stack changed.
                let at = (r & !RETURN_BIT) as usize;
                with_vm(ctx, |vm| {
                    vm.jit_set_top_pc(at);
                    0
                });
                return EXIT_FRAMES;
            }
            return r;
        }
        with_vm(ctx, |vm| {
            // A completed instruction leaves the frames as they were pushed
            // (design-jsir.md §14.24); popping others would lose a frame.
            debug_assert_eq!(
                vm.jit_depth(),
                depth,
                "inlined instruction at pc {pc} changed the frame stack"
            );
            if vm.jit_depth() != depth {
                return EXIT_FRAMES;
            }
            vm.jit_pop_inlined(levels as usize);
            0
        })
    }
}

/// Finishes a call out of inlined code with lazy inlined frames
/// (design-jsir.md §14.25, `codegen::calls::call_lazy_fast`) whose callee
/// did not simply return (exit code `r`, `depth` frames with the callee's):
/// [`finish_call`] (the call runs to completion, nested), then the caller
/// frame's virtual-frames word is cleared and the frame limit gets the
/// `levels` virtual frames back. Returns 0 when the call
/// completed (the result in the accumulator; a handler in the callee's
/// frames that caught an exception included, see [`unwind_lazy`]), else the
/// exit code (an exception: the callee's frames are gone, the interpreter
/// unwinds from the compiled function's frame, the virtual frames having no
/// handlers).
extern "C" fn h_finish_lazy(ctx: *mut Ctx, depth: u64, r: i64, pc: u32, levels: u32) -> i64 {
    if crate::stats_enabled() {
        LAZY_FINISHED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    // SAFETY: only called by JSIR code, with its context block, right after
    // a call it pushed itself returned `r` with `depth` frames then.
    unsafe {
        let r = finish_call(ctx, depth as usize, pc, r);
        // An exception with the callee's frames still on the stack: their
        // handlers run here, while the virtual frames still exist.
        let r = unwind_lazy(ctx, (depth as usize).saturating_sub(1), r, pc);
        with_vm_light(ctx, |vm| {
            vm.jit_lazy_done((depth as usize).saturating_sub(2), levels as usize);
            0
        });
        if r == i64::from(pc) + 1 {
            return 0;
        }
        // The virtual frames exist nowhere else: an exit that continues a
        // frame (rather than unwinding) would skip the rest of the inlined
        // code. `finish_call` finishes calls nested, so only exceptions and
        // panics come back.
        debug_assert!(
            r < 0 && r != EXIT_FRAMES,
            "lazy call finished with exit code {r}"
        );
        r
    }
}

/// A call out of inlined code with lazy inlined frames that ended with
/// exit code `r` (the call at callee pc `pc`; the callee's frame was frame
/// `entry`): an exception that left frames of the callee on the stack is
/// unwound through them now ([`Vm::jit_unwind_nested`], design-jsir.md
/// §14.32.1), as the interpreter would only do once the compiled frame had
/// left, without its virtual frames: a handler among them finishes the call
/// (`pc + 1`), else the exception goes on from the compiled frame.
///
/// # Safety
///
/// As for [`with_vm`].
unsafe fn unwind_lazy(ctx: *mut Ctx, entry: usize, r: i64, pc: u32) -> i64 {
    // SAFETY: forwarded from the caller; no reference into the VM is held
    // while this short borrow exists.
    if r != EXIT_THROW || unsafe { (*(*ctx).vm).jit_depth() } <= entry {
        return r;
    }
    // SAFETY: as for `with_vm`.
    let r = unsafe { with_vm(ctx, |vm| vm.jit_unwind_nested(entry)) };
    if r >= 0 { i64::from(pc) + 1 } else { r }
}

/// The exit code of [`h_accessor_lazy`] for a store whose site does not
/// apply: compiled code materializes the frames instead.
pub(crate) const LAZY_UNHANDLED: i64 = 1;

/// A call out of inlined code with lazy frames (design-jsir.md §14.25) when
/// compiled code could not push the frame from the template of `site` (the
/// inlined callee's own site of the call): the callee in register `regs &
/// 0xffff_ffff` of the compiled frame, `this` and `argc = regs >> 32`
/// arguments after it, the compiled function's call at `pc_levels &
/// 0xffff_ffff`, `(pc_levels >> 32) & 0xffff` virtual frames described by
/// `virt`; `pc_levels >> 48` ways: `site` is then a [`LazySites`] (0: the
/// inlined callee's own site).
/// Runs the call as [`h_call`] does (refreshing the template of the site
/// or of a way), to completion, then clears the virtual frames. Returns 0
/// (the result in the accumulator) or an exception's exit code.
extern "C" fn h_call_lazy(
    ctx: *mut Ctx,
    site: *const CallSite,
    regs: u64,
    pc_levels: u64,
    virt: u64,
) -> i64 {
    let callee = regs as u32;
    let op = JitCallOp {
        pc: pc_levels as u32,
        callee,
        this: callee + 1,
        args: callee + 2,
        argc: (regs >> 32) as u32,
    };
    let levels = ((pc_levels >> 32) & 0xffff) as usize;
    let ways = (pc_levels >> 48) as usize;
    if crate::stats_enabled() {
        LAZY_SLOW.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    // SAFETY: only called by JSIR code, with its context block and a call
    // site the backend keeps as long as any code (one of an inlined
    // callee's baseline code), on its thread.
    unsafe {
        // SAFETY: the context block is live; no reference into the VM is
        // held while this short borrow exists.
        let depth = (*(*ctx).vm).jit_depth();
        // A WebAssembly callee: called directly (the first way's cache when
        // `site` is a `LazySites`, which starts with it).
        #[cfg(feature = "wasm")]
        if let Some(call) = wasm_direct(ctx, &*site, &op) {
            let r = with_vm(ctx, |vm| {
                vm.jit_lazy_begin(virt, levels);
                call.run(vm, &op)
            });
            let r = unwind_lazy(ctx, depth, r, op.pc);
            with_vm_light(ctx, |vm| {
                vm.jit_lazy_done(depth.saturating_sub(1), levels);
                0
            });
            return if r == i64::from(op.pc) + 1 { 0 } else { r };
        }
        let mut r = with_vm(ctx, |vm| vm.jit_call_lazy(&op, virt, levels));
        if r <= ENTER_BASE {
            let func = (ENTER_BASE - r) as u32;
            let jit = &*(*ctx).jit;
            if (*(*ctx).vm).jit_called_through(op.callee) {
                (*site).through.set(true);
            }
            let site = if ways > 0 {
                // SAFETY: compiled code passes a `LazySites` with `ways`.
                let g = &*site.cast::<LazySites>();
                // The callee's frame was just pushed (the top frame).
                g.way_for((*(*ctx).vm).jit_top_code().as_ref(), ways)
            } else {
                &*site
            };
            let entry = if site.func.get() == func {
                Some(site.entry.get())
            } else {
                if jit.entry(func).is_none() {
                    let _ = crate::JitBackend::ready(jit, func);
                }
                let e = jit.entry(func);
                if let Some(e) = e {
                    site.func.set(func);
                    site.entry.set(e);
                }
                e
            };
            if let (Some(e), Some(o)) = (entry, jit.layout()) {
                site.capture(ctx, &o, e, jit.opt_entry_addr(func));
            }
            r = enter_callee(ctx, op.pc, entry);
        } else if r == EXIT_FRAMES && (*(*ctx).vm).jit_depth() > depth {
            // A callee the interpreter runs: here, nested.
            r = with_vm(ctx, Vm::jit_run_top_nested);
        }
        // As in `h_finish_lazy`.
        let r = unwind_lazy(ctx, depth, r, op.pc);
        with_vm_light(ctx, |vm| {
            vm.jit_lazy_done(depth.saturating_sub(1), levels);
            0
        });
        if r == i64::from(op.pc) + 1 {
            return 0;
        }
        debug_assert!(
            r < 0 && r != EXIT_FRAMES,
            "lazy call ended with exit code {r}"
        );
        r
    }
}

/// A call of WebAssembly function `func` from inlined code with lazy
/// inlined frames, made by optimized code itself (`ir::Op::CallWasm`, after
/// its guard on the callee's word held and it converted the arguments into
/// `slots`, [`crate::wasm::jscall::MAX_ARGS`] words): the call `h_call_lazy`
/// makes through [`wasm_direct`], without looking at the callee or the
/// arguments again. The compiled function's call at `pc_levels &
/// 0xffff_ffff` is where `pc_levels >> 32` virtual frames described by
/// `virt` hang. The result (if any) replaces `slots[0]`. Returns 0, or an
/// exception's exit code (a trap included, as `call_exported` throws it).
#[cfg(feature = "wasm")]
extern "C" fn h_call_wasm(
    ctx: *mut Ctx,
    func: *const crate::wasm::jscall::WasmDirect,
    slots: *mut u64,
    pc_levels: u64,
    virt: u64,
) -> i64 {
    if crate::stats_enabled() {
        rt_count(|| "call wasm export from optimized code".to_string());
    }
    // SAFETY: only called by JSIR code with its context block, a
    // `WasmDirect` the backend keeps as long as any code, and a buffer of
    // `MAX_ARGS` words in its machine frame.
    unsafe {
        let d = &*func;
        // The guard compared the callee's word with the word `d` was made
        // for (a handle with its generation: one object for its whole
        // life), so that object is alive and holds the function. Held here
        // for the call (the object may die while JavaScript runs inside it).
        let Some(f) = d.func.upgrade() else {
            debug_assert!(false, "a WebAssembly function behind a guard is gone");
            return with_vm(ctx, |vm| {
                let e = vm.type_error("not a WebAssembly function");
                vm.jit_call_wasm(pc_levels as u32, virt, 0, d.realm, |_| Err(e))
            });
        };
        let slots = std::slice::from_raw_parts_mut(slots, crate::wasm::jscall::MAX_ARGS);
        with_vm(ctx, |vm| {
            vm.jit_call_wasm(
                pc_levels as u32,
                virt,
                (pc_levels >> 32) as usize,
                d.realm,
                |vm| {
                    oxide_js_wasm::runtime::call_func_checked(vm, &f, slots)
                        .map_err(|e| oxide_js_wasm::runtime::exit_to_throw(vm, e))
                },
            )
        })
    }
}

/// Bits of [`h_accessor_lazy`]'s `op`: a store, and one of strict code.
pub(crate) const LAZY_SET_BIT: u32 = 30;
pub(crate) const LAZY_STRICT_BIT: u32 = 31;

/// `GetNamed` / `SetNamed` of an inlined callee through its site `site`
/// with lazy inlined frames (design-jsir.md §14.25,
/// [`Vm::jit_lazy_accessor`]): the receiver and the stored value are the
/// words at `recv` and `value`, `op` holds the number of virtual frames
/// (bits 0..[`LAZY_SET_BIT`]), whether it is a store (bit
/// [`LAZY_SET_BIT`]) and of strict code (bit [`LAZY_STRICT_BIT`]), and the
/// pc of the compiled function's call the inlined frames hang from (the
/// high half); `name` is null or the address of the property name (a string
/// constant of the callee's pool). Returns 0, an exception's exit code, or [`LAZY_UNHANDLED`].
extern "C" fn h_accessor_lazy(
    ctx: *mut Ctx,
    site: *const InlineCache,
    recv: *const RawValue,
    value: *const RawValue,
    name: *const RawValue,
    virt: u64,
    op: u64,
) -> i64 {
    if crate::stats_enabled() {
        LAZY_ACCESSORS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    // SAFETY: only called by JSIR code, with its context block, the address
    // of an inline-cache site of an inlined callee's code block (kept alive
    // by the backend for as long as any code) and two scratch words of its
    // machine frame holding valid raw values, and null or a constant pool
    // word (kept by the backend).
    unsafe {
        let (site, recv, value) = (&*site, *recv, *value);
        let name = name.as_ref().copied().unwrap_or(RawValue::Undefined);
        let set = (op >> LAZY_SET_BIT) & 1 != 0;
        let strict = (op >> LAZY_STRICT_BIT) & 1 != 0;
        let levels = (op & ((1 << LAZY_SET_BIT) - 1)) as usize;
        let pc = (op >> 32) as u32;
        let r = with_vm(ctx, |vm| {
            vm.jit_lazy_accessor(site, recv, value, name, set, strict, virt, levels, pc)
                .unwrap_or(i64::MIN)
        });
        if r == i64::MIN { LAZY_UNHANDLED } else { r }
    }
}

/// Accessor sites of inlined code run with lazy frames (`OXJS_JIT_STATS`).
pub(crate) static LAZY_ACCESSORS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Calls out of inlined code with lazy frames that took [`h_call_lazy`]
/// (`OXJS_JIT_STATS`).
pub(crate) static LAZY_SLOW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Calls out of inlined code with lazy frames that compiled code started on
/// the direct path (`OXJS_JIT_STATS`; counted by code compiled with
/// statistics on).
pub(crate) static LAZY_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Calls out of inlined code with lazy frames that compiled code finished
/// through [`h_finish_lazy`] (`OXJS_JIT_STATS`).
pub(crate) static LAZY_FINISHED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Instructions of inlined code run by the VM (`OXJS_JIT_STATS`).
pub(crate) static EXEC_INLINED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

thread_local! {
    /// [`EXEC_INLINED`] by instruction kind (`OXJS_JIT_STATS`).
    pub(crate) static EXEC_KINDS: std::cell::RefCell<std::collections::HashMap<&'static str, u64>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// The most frequent kinds of [`EXEC_KINDS`], as text.
pub(crate) fn exec_kinds() -> String {
    EXEC_KINDS.with(|m| {
        let mut v: Vec<(&str, u64)> = m.borrow().iter().map(|(k, n)| (*k, *n)).collect();
        v.sort_by_key(|a| std::cmp::Reverse(a.1));
        v.iter()
            .take(6)
            .map(|(k, n)| format!("{k} {n}"))
            .collect::<Vec<_>>()
            .join(", ")
    })
}
/// Inlined frames pushed by JSIR code (`OXJS_JIT_STATS`).
pub(crate) static FRAMES_MATERIALIZED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// The reason of a forced exit of the deopt-everywhere test mode
/// (`OXJS_IR_DEOPT`, design-jsir.md §9.5): nothing is recorded.
pub(crate) const FORCED_EXIT: u32 = u32::MAX;

/// The countdown of the deopt-everywhere test mode: compiled code
/// decrements it at every check and takes the exit when it reaches 0
/// (then sets it back). Shared by all threads; races only shift the count.
pub(crate) static DEOPT_TICK: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// The address of [`DEOPT_TICK`] for compiled code.
pub(crate) fn deopt_tick_addr() -> i64 {
    std::ptr::from_ref(&DEOPT_TICK) as i64
}

/// The root check of `OXJS_IR_ROOT_CHECK` (design-jsir.md §9.4): `word`, a
/// tagged value JSIR code holds in a machine register after a safepoint
/// (at bytecode instruction `pc`), must still be valid. With the VM in GC
/// stress mode a value nothing kept alive was freed by that safepoint;
/// the process aborts with a message.
extern "C" fn h_check_root(ctx: *mut Ctx, word: u64, pc: u32) {
    // SAFETY: only called by JSIR code, with its context block; the VM is
    // only read.
    let ok = unsafe { (*(*ctx).vm).jit_check_root(word) };
    if !ok {
        eprintln!(
            "oxide-js: JSIR root check failed: stale value {word:#x} live after the safepoint at pc {pc}"
        );
        std::process::abort();
    }
}

/// Extends the frame of JSIR code by `n` extra root slots
/// ([`Vm::jit_reserve_roots`], design-jsir.md §6.2) at an entry; the stack
/// may move, so the context's frame pointers are refreshed. Returns 0 or
/// [`EXIT_PANIC`].
extern "C" fn h_reserve_roots(ctx: *mut Ctx, n: u64) -> i64 {
    // SAFETY: only called by JSIR code, with its context block, at an entry
    // (its frame is the top frame).
    unsafe {
        with_vm(ctx, |vm| {
            vm.jit_reserve_roots(n as usize);
            0
        })
    }
}

/// Finishes a call that compiled code pushed itself (see `codegen::calls`)
/// when the callee did not simply return: [`finish_call`].
extern "C" fn h_finish(ctx: *mut Ctx, site: *const CallSite, depth: u64, r: i64) -> i64 {
    // SAFETY: only called by compiled code, with its context block and one
    // of its call sites.
    unsafe { finish_call(ctx, depth as usize, (*site).op.pc, r) }
}

/// [`h_finish`] for a getter called by the `GetNamed` at `pc`.
extern "C" fn h_finish_getter(ctx: *mut Ctx, pc: u64, depth: u64, r: i64) -> i64 {
    // SAFETY: only called by compiled code, with its context block.
    unsafe { finish_call(ctx, depth as usize, pc as u32, r) }
}

/// The value raw storage at `p` stands for.
///
/// # Safety
///
/// `ctx` must be the context block of a live [`run`]; `p` must point to a
/// valid raw value of its VM. No `&mut Vm` may be live.
unsafe fn raw_val(ctx: *mut Ctx, p: *const RawValue) -> Value {
    // SAFETY: as documented; the VM is only read.
    unsafe { (*(*ctx).vm).val(&*p) }
}

/// Stores `v` into raw storage at `p` (entering a string, symbol or BigInt
/// in the VM's primitive table).
///
/// # Safety
///
/// As for [`raw_val`], with `p` writable.
unsafe fn set_raw(ctx: *mut Ctx, p: *mut RawValue, v: &Value) {
    // SAFETY: as documented; the `&mut Vm` lives for the call only.
    unsafe {
        let r = match RawValue::plain(v) {
            Some(r) => r,
            None => (*(*ctx).vm).raw(v),
        };
        p.write(r);
    }
}

/// Executes instruction `pc` in the VM ([`Vm::jit_exec`]).
extern "C" fn h_exec(ctx: *mut Ctx, pc: u32) -> i64 {
    if crate::stats_enabled() {
        count_exec(ctx, pc, "exec");
    }
    // SAFETY: only called by compiled code, with its context block.
    unsafe { vm_call(ctx, pc, |vm| vm.jit_exec(pc)) }
}

/// [`h_exec`] for instructions that never call into JavaScript, push a
/// frame or resize the VM's stacks (see `codegen::light`).
extern "C" fn h_exec_light(ctx: *mut Ctx, pc: u32) -> i64 {
    if crate::stats_enabled() {
        count_exec(ctx, pc, "light");
    }
    // SAFETY: only called by compiled code, with its context block, for
    // such instructions.
    unsafe { with_vm_light(ctx, |vm| vm.jit_exec(pc)) }
}

/// A [`light_op`](oxide_js_vm::jit::light_op) operation `op` (operands
/// `x`, `y`) of instruction `pc` ([`Vm::jit_light_op`]): an allocation or
/// a frame read, without decoding the instruction. The property helpers'
/// signature.
extern "C" fn h_light(ctx: *mut Ctx, op: u32, x: u32, y: u64, pc: u32) -> i64 {
    if crate::stats_enabled() {
        let name = oxide_js_vm::jit::light_op::NAMES
            .get(op as usize)
            .copied()
            .unwrap_or("?");
        rt_count(|| format!("light {name}"));
    }
    if op == oxide_js_vm::jit::light_op::LDA_ARGC {
        // SAFETY: only called by compiled code, with its context block,
        // whose `acc` is the VM's accumulator; nothing else refers to it
        // during the call.
        unsafe {
            *(*ctx).acc = RawValue::Number((*ctx).argc as f64);
        }
        return i64::from(pc) + 1;
    }
    // SAFETY: only called by compiled code, with its context block; the
    // operations never call into JavaScript, push a frame or resize the
    // stacks (as for `h_exec_light`).
    unsafe { with_vm_light(ctx, |vm| vm.jit_light_op(pc, op, x, y)) }
}

/// `GetArgKeyed` (`arguments[i]` of a function whose arguments object is
/// not made): the argument, read from the frame, when the accumulator
/// holds the index of one that was passed; else as [`h_exec`].
extern "C" fn h_get_arg_keyed(ctx: *mut Ctx, pc: u32) -> i64 {
    // SAFETY: only called by compiled code, with its context block: `acc`
    // is the VM's accumulator and `args` the first of the running frame's
    // `argc` arguments (compiled code and `refresh` keep them so); the
    // index is checked against `argc` before the read.
    unsafe {
        let c = &*ctx;
        if let Some(n) = (*c.acc).as_number()
            && n >= 0.0
            && n < c.argc as f64
            && n.trunc() == n
        {
            *c.acc = *c.args.add(n as usize);
            return i64::from(pc) + 1;
        }
    }
    h_exec(ctx, pc)
}

/// [`h_light`] for an operation with a value (an allocation or a frame
/// read; JSIR's `Op::LightV`): the value's word, the VM's accumulator
/// untouched. The hole if it cannot (the VM then runs the instruction).
extern "C" fn h_light_v(ctx: *mut Ctx, op: u32, x: u32, y: u64, pc: u32) -> u64 {
    if crate::stats_enabled() {
        let name = oxide_js_vm::jit::light_op::NAMES
            .get(op as usize)
            .copied()
            .unwrap_or("?");
        rt_count(|| format!("light value {name}"));
    }
    let mut out = RawValue::Empty;
    // SAFETY: as for `h_light`.
    let r = unsafe {
        with_vm_light(ctx, |vm| {
            out = vm.jit_light_value(pc, op, x, y);
            0
        })
    };
    if r == EXIT_PANIC {
        // The panic is resumed when compiled code returns; the hole sends
        // the instruction to the VM meanwhile.
        return raw_layout::EMPTY;
    }
    out.bits()
}

/// `ForInNext`: the loop's fast path ([`Vm::jit_for_in_next_light`])
/// without synchronizing the frame pointers and the step budget, else as
/// [`h_exec`].
extern "C" fn h_for_in_next(ctx: *mut Ctx, pc: u32) -> i64 {
    if crate::stats_enabled() {
        count_exec(ctx, pc, "exec");
    }
    // SAFETY: only called by compiled code, with its context block; the
    // fast path never calls into JavaScript or resizes the stacks.
    let r = unsafe { with_vm_light(ctx, |vm| vm.jit_for_in_next_light(pc)) };
    if r != EXEC_NOT_LIGHT {
        return r;
    }
    // SAFETY: as for `h_exec`.
    unsafe { vm_call(ctx, pc, |vm| vm.jit_exec(pc)) }
}

/// `GetIterator`, `IterStep`, `IterClose` and `IterCloseQuiet`: a lazy
/// array iteration's fast path ([`Vm::jit_iter_light`]) without
/// synchronizing the frame pointers and the step budget, else as
/// [`h_exec`].
extern "C" fn h_iter(ctx: *mut Ctx, pc: u32) -> i64 {
    // SAFETY: only called by compiled code, with its context block; the
    // fast path never calls into JavaScript, allocates or resizes the
    // stacks.
    let r = unsafe { with_vm_light(ctx, |vm| vm.jit_iter_light(pc)) };
    if r != EXEC_NOT_LIGHT {
        if crate::stats_enabled() {
            count_exec(ctx, pc, "light");
        }
        return r;
    }
    h_exec(ctx, pc)
}

thread_local! {
    /// Runtime entries from compiled code by what they did
    /// (`OXJS_JIT_STATS`): `call <callee>`, `exec <kind>`, `light <kind>`.
    static RT_COUNTS: std::cell::RefCell<std::collections::HashMap<String, u64>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Counts one runtime entry under the key `key` makes ([`RT_COUNTS`]);
/// every 2^18 entries, writes what was counted so far (renderers are
/// killed, not dropped).
fn rt_count(key: impl FnOnce() -> String) {
    let n = RT_COUNTS.with(|m| {
        let mut m = m.borrow_mut();
        *m.entry(key()).or_insert(0) += 1;
        m.values().sum::<u64>()
    });
    if n.is_multiple_of(1 << 18) {
        for l in rt_counts(false) {
            crate::stats_line(&format!("oxjs-jit-stats: rt {l}"));
        }
    }
}

/// Counts a bridge of instruction `pc` of the top frame ([`RT_COUNTS`]).
fn count_exec(ctx: *mut Ctx, pc: u32, what: &str) {
    // SAFETY: the context block is live; the VM is only read.
    let code = unsafe { (*(*ctx).vm).jit_top_code() };
    if let Some(insn) = code.as_ref().and_then(|c| c.insns.get(pc as usize)) {
        let k = crate::inline::vm_kind(insn);
        rt_count(|| format!("{what} {}", k.trim_start_matches("vm ")));
    }
}

/// The most frequent runtime entries of [`RT_COUNTS`], as lines (`take`:
/// and starts counting again).
pub(crate) fn rt_counts(take: bool) -> Vec<String> {
    let m = RT_COUNTS.with(|m| {
        if take {
            std::mem::take(&mut *m.borrow_mut())
        } else {
            m.borrow().clone()
        }
    });
    let total: u64 = m.values().sum();
    let mut v: Vec<(String, u64)> = m.into_iter().collect();
    v.sort_by_key(|a| std::cmp::Reverse(a.1));
    let mut out = vec![format!("{total} runtime entries counted")];
    out.extend(v.into_iter().take(60).map(|(k, n)| format!("{n} {k}")));
    out
}

/// The inline-cache site compiled code passes to a property helper.
///
/// # Safety
///
/// `site` must be the address of an inline-cache site of the code block
/// the compiled code was generated from (`codegen` embeds `&code.ics[i]`).
/// That code block is the running frame's code, which the frame keeps
/// alive while compiled code (and so the helper) runs.
unsafe fn site<'a>(site: *const InlineCache) -> &'a InlineCache {
    // SAFETY: see the function docs.
    unsafe { &*site }
}

/// `GetNamed` ([`Vm::jit_get_named`]).
extern "C" fn h_get_named(
    ctx: *mut Ctx,
    obj: u32,
    name: u32,
    ic: *const InlineCache,
    pc: u32,
) -> i64 {
    // SAFETY: only called by compiled code, with its context block and
    // one of its code block's sites.
    unsafe {
        let ic = site(ic);
        vm_call(ctx, pc, |vm| vm.jit_get_named(pc, obj, name, ic))
    }
}

/// `GetNamed` at a site that resolved to an accessor
/// ([`Vm::jit_get_accessor`]: a native getter is called directly).
extern "C" fn h_get_named_accessor(
    ctx: *mut Ctx,
    obj: u32,
    name: u32,
    ic: *const InlineCache,
    pc: u32,
) -> i64 {
    // SAFETY: as for `h_get_named`.
    unsafe {
        let ic = site(ic);
        vm_call(ctx, pc, |vm| vm.jit_get_accessor(pc, obj, name, ic))
    }
}

/// `GetNamed` at a prototype accessor site whose guards compiled code
/// checked ([`Vm::jit_call_getter`]): calls `getter`, the getter word
/// compiled code read from the holder, with the receiver in register `obj`.
extern "C" fn h_call_getter(ctx: *mut Ctx, obj: u32, name: u32, getter: u64, pc: u32) -> i64 {
    // SAFETY: only called by compiled code, with its context block; the
    // getter word was read from the holder's slot (a live object the
    // receiver's prototype chain keeps alive) after the guards.
    unsafe {
        let r = with_vm(ctx, |vm| vm.jit_call_getter(pc, obj, name, getter));
        if r > ENTER_BASE {
            return r;
        }
        let func = (ENTER_BASE - r) as u32;
        let jit = &*(*ctx).jit;
        let entry = jit.entry(func);
        // The getter's frame, just pushed, becomes its code's template.
        if let (Some(e), Some(o)) = (entry, jit.layout()) {
            capture_by_code(ctx, &o, &jit.getters, GETTER_SHIFT, func, e);
        }
        enter_callee(ctx, pc, entry)
    }
}

/// Records the top frame, just pushed for a call of a function with index
/// `func` and compiled entry `entry`, in the entry of `table`
/// ([`getter_sites`], [`callee_sites`]) that its code hashes to: `shift`
/// goes with the table's size.
///
/// # Safety
///
/// As for [`CallSite::capture`].
unsafe fn capture_by_code(
    ctx: *mut Ctx,
    o: &ObjLayout,
    table: &[CallSite],
    shift: u32,
    func: u32,
    entry: *const u8,
) {
    // SAFETY: the contract; the borrow of the backend is a shared one.
    unsafe {
        let i = top_code_word(ctx, o).wrapping_mul(GETTER_HASH) >> shift;
        if let Some(s) = table.get(i as usize) {
            s.func.set(func);
            s.capture(ctx, o, entry, (*(*ctx).jit).opt_entry_addr(func));
        }
    }
}

/// What the top frame's record holds for its code (as a function's
/// `fn_code`).
///
/// # Safety
///
/// As for [`CallSite::capture`].
unsafe fn top_code_word(ctx: *mut Ctx, o: &ObjLayout) -> u64 {
    // SAFETY: as in `CallSite::capture`: the frame vector is read in place
    // through the VM's offsets and the measured `Vec` layout, and the top
    // frame exists (it was just pushed).
    unsafe {
        let frames = (*ctx).vm.cast_const().cast::<u8>().add(o.f.frames);
        let fptr = frames.add(o.vec_ptr as usize).cast::<*const u8>().read();
        let flen = frames.add(o.vec_len as usize).cast::<usize>().read();
        fptr.add((flen - 1) * o.f.frame_size + o.f.frame_code)
            .cast::<u64>()
            .read()
    }
}

/// `SetNamed` ([`Vm::jit_set_named`]).
extern "C" fn h_set_named(
    ctx: *mut Ctx,
    obj: u32,
    name: u32,
    ic: *const InlineCache,
    pc: u32,
) -> i64 {
    // SAFETY: as for `h_get_named`.
    unsafe {
        let ic = site(ic);
        vm_call(ctx, pc, |vm| vm.jit_set_named(pc, obj, name, ic))
    }
}

/// `LdaGlobal` ([`Vm::jit_lda_global`]).
extern "C" fn h_lda_global(
    ctx: *mut Ctx,
    _unused: u32,
    name: u32,
    ic: *const InlineCache,
    pc: u32,
) -> i64 {
    // SAFETY: as for `h_get_named`.
    unsafe {
        let ic = site(ic);
        vm_call(ctx, pc, |vm| vm.jit_lda_global(pc, name, ic))
    }
}

/// `StaGlobal` ([`Vm::jit_sta_global`]).
extern "C" fn h_sta_global(
    ctx: *mut Ctx,
    _unused: u32,
    name: u32,
    ic: *const InlineCache,
    pc: u32,
) -> i64 {
    // SAFETY: as for `h_get_named`.
    unsafe {
        let ic = site(ic);
        vm_call(ctx, pc, |vm| vm.jit_sta_global(pc, name, ic))
    }
}

/// `GetKeyed` ([`Vm::jit_get_keyed`]); `site` is the instruction's
/// keyed-load cache site (passed in the inline-cache pointer argument).
extern "C" fn h_get_keyed(
    ctx: *mut Ctx,
    obj: u32,
    _ic: u32,
    site: *const InlineCache,
    pc: u32,
) -> i64 {
    // SAFETY: only called by compiled code, with its context block and the
    // address of a keyed site of its code block (see `Source::keyed_addr`),
    // which outlives the compiled code.
    unsafe {
        let site = &*site.cast::<oxide_js_bytecode::code::KeyedCache>();
        vm_call(ctx, pc, |vm| vm.jit_get_keyed(pc, obj, site))
    }
}

/// `SetKeyed` ([`Vm::jit_set_keyed`]).
extern "C" fn h_set_keyed(
    ctx: *mut Ctx,
    obj: u32,
    key: u32,
    _ic: *const InlineCache,
    pc: u32,
) -> i64 {
    // SAFETY: only called by compiled code, with its context block.
    unsafe { vm_call(ctx, pc, |vm| vm.jit_set_keyed(pc, obj, key)) }
}

/// `LdaEnv` ([`Vm::jit_lda_env`]); returns `pc + 1`.
extern "C" fn h_lda_env(
    ctx: *mut Ctx,
    depth: u32,
    slot: u32,
    _ic: *const InlineCache,
    pc: u32,
) -> i64 {
    // SAFETY: only called by compiled code, with its context block.
    unsafe {
        with_vm_light(ctx, |vm| {
            vm.jit_lda_env(depth, slot);
            i64::from(pc) + 1
        })
    }
}

/// `StaEnv` ([`Vm::jit_sta_env`]); returns `pc + 1`.
extern "C" fn h_sta_env(
    ctx: *mut Ctx,
    depth: u32,
    slot: u32,
    _ic: *const InlineCache,
    pc: u32,
) -> i64 {
    // SAFETY: only called by compiled code, with its context block.
    unsafe {
        with_vm_light(ctx, |vm| {
            vm.jit_sta_env(depth, slot);
            i64::from(pc) + 1
        })
    }
}

/// `OXJS_JIT_TRACE=<file>`: both baselines call [`h_trace`] at every
/// leader (design-template-baseline.md §10.3), so two runs of a
/// deterministic script, one per baseline, give identical files.
pub(crate) fn trace_enabled() -> bool {
    trace_file().is_some()
}

type TraceFile = std::sync::Mutex<std::io::BufWriter<std::fs::File>>;

fn trace_file() -> Option<&'static TraceFile> {
    static FILE: std::sync::OnceLock<Option<TraceFile>> = std::sync::OnceLock::new();
    FILE.get_or_init(|| {
        let path = std::env::var_os("OXJS_JIT_TRACE")?;
        let f = std::fs::File::create(path).ok()?;
        Some(std::sync::Mutex::new(std::io::BufWriter::new(f)))
    })
    .as_ref()
}

/// Writes out the leader trace's buffer (when a JIT is dropped).
pub(crate) fn trace_flush() {
    use std::io::Write as _;
    if let Some(f) = trace_file()
        && let Ok(mut f) = f.lock()
    {
        let _ = f.flush();
    }
}

/// The address of [`h_trace`].
pub(crate) fn trace_helper() -> i64 {
    h_trace as *const () as i64
}

/// One line of the leader trace: the running function (name and source
/// position), the leader's pc and the accumulator's word. Returns 0 (the
/// signature of [`h_exec`], so that both baselines call it as they call
/// that).
pub(crate) extern "C" fn h_trace(ctx: *mut Ctx, pc: u32) -> i64 {
    use std::io::Write as _;
    // SAFETY: only called by compiled code, with its context block; the VM
    // and the accumulator (a raw value) are only read.
    let (acc, code) = unsafe {
        let vm = &*(*ctx).vm;
        ((*(*ctx).acc).bits(), vm.jit_top_code())
    };
    let (name, at) = code.map_or_else(
        || (String::new(), 0),
        |c| (c.name.to_rust_string(), c.span.0),
    );
    if let Some(f) = trace_file()
        && let Ok(mut f) = f.lock()
    {
        let _ = writeln!(f, "{name}@{at}\t{pc}\t{acc:016x}");
    }
    0
}

/// A safepoint at a loop back-edge to `pc` ([`Vm::jit_safepoint`]):
/// returns 0 or an exit code.
extern "C" fn h_safepoint(ctx: *mut Ctx, pc: u32) -> i64 {
    // SAFETY: only called by compiled code, with its context block (the
    // budget is synchronized with the VM by `with_vm`).
    unsafe { with_vm(ctx, |vm| vm.jit_safepoint(pc)) }
}

/// ToBoolean of the accumulator (1 or 0).
extern "C" fn h_truthy(ctx: *mut Ctx) -> u32 {
    // SAFETY: only called by compiled code, with its context block; the
    // VM is only read.
    let vm = unsafe { &*(*ctx).vm };
    u32::from(vm.jit_truthy_acc())
}

/// Strict equality of two raw values (1 or 0); compiled code uses it for
/// strings, symbols and BigInts.
extern "C" fn h_strict_eq(ctx: *mut Ctx, a: *const RawValue, b: *const RawValue) -> u32 {
    // SAFETY: compiled code passes its context block and pointers to valid
    // raw values in the value stack or the accumulator; they are only read.
    unsafe { u32::from((*(*ctx).vm).jit_strict_eq(*a, *b)) }
}

/// The word a function object's code field (and a frame's) holds for
/// `code`: what the inlining guards compare (`fn_code`). Used for a
/// constructor found through `new` feedback, which has no frame template
/// to read the word from (design-jsir.md §14.24).
pub(crate) fn code_word(code: &std::rc::Rc<oxide_js_bytecode::code::CodeBlock>) -> u64 {
    // SAFETY: an `Rc` is a single non-null pointer (to its allocation),
    // the same bits the VM's `FunctionData::code` and `ActiveFrame::code`
    // fields hold for this code block (`layout_ok` checks the fields are
    // `Rc`s); the `Rc` is only read, its count is not touched.
    unsafe {
        std::mem::transmute_copy::<std::rc::Rc<oxide_js_bytecode::code::CodeBlock>, u64>(code)
    }
}

/// [`h_value_op`] operations (design-jsir.md §14.24: instructions of
/// inlined callees that need the callee's function, without a frame).
pub(crate) mod value_op {
    /// `LdaEnv`: `imm` = depth << 32 | slot, `a` the callee function.
    pub(crate) const ENV_GET: u32 = 0;
    /// `StaEnv`: as [`ENV_GET`], `b` the value. Returns `undefined`.
    pub(crate) const ENV_SET: u32 = 1;
    /// `CreateClosure`: `imm` the constant, `a` the callee function.
    pub(crate) const CLOSURE: u32 = 2;
    /// The receiver of a `new` run inline (`Vm::jit_construct_this`): `a`
    /// the constructor. Allocates.
    pub(crate) const NEW_THIS: u32 = 3;
    /// `InitFields` with nothing to do (`Vm::jit_no_instance_elements`):
    /// `a` the class constructor. Returns 1 / 0.
    pub(crate) const NO_FIELDS: u32 = 4;
    /// The prototype a receiver of `new` gets (`Vm::jit_ctor_proto`): `a`
    /// the constructor. Returns the object or the hole. May allocate.
    pub(crate) const CTOR_PROTO: u32 = 5;
    /// A sunk receiver materialized where compiled code leaves
    /// (`Vm::jit_materialize_receiver`, design-jsir.md §5.4): `imm` =
    /// slot words << 32 | shape, `a` the constructor, its prototype, then
    /// the slot words. Allocates.
    pub(crate) const MATERIALIZE: u32 = 6;
}

/// Sunk allocations materialized at exits (design-jsir.md §5.4), for
/// `OXJS_JIT_STATS` and tests.
pub(crate) static MATERIALIZED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
thread_local! {
    /// [`MATERIALIZED`] by this thread's code.
    pub(crate) static MATERIALIZED_HERE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// An operation of an inlined callee that needs its function object but
/// no frame ([`value_op`]): the result word. Reaches no safepoint (closure
/// creation allocates; allocation never collects).
extern "C" fn h_value_op(
    ctx: *mut Ctx,
    op: u32,
    imm: u64,
    a: *const RawValue,
    b: *const RawValue,
) -> u64 {
    // SAFETY: only called by JSIR code, with its context block and pointers
    // to valid raw values (scratch words of its machine frame; `b` only for
    // `ENV_SET`; for `MATERIALIZE`, `a` points at 2 + `imm >> 32` words of
    // the materialization buffer); they are only read.
    unsafe {
        let func = *a;
        let (depth, slot) = ((imm >> 32) as u32, imm as u32);
        let mut out = RawValue::Undefined;
        // No JavaScript runs and the stacks keep their size: the light
        // path (no frame refresh, no budget synchronization).
        let r = with_vm_light(ctx, |vm| {
            out = match op {
                value_op::ENV_GET => vm.jit_inlined_env_get(&func, depth, slot),
                value_op::ENV_SET => {
                    vm.jit_inlined_env_set(&func, depth, slot, *b);
                    RawValue::Undefined
                }
                value_op::NEW_THIS => vm.jit_construct_this(&func),
                value_op::NO_FIELDS => RawValue::Bool(vm.jit_no_instance_elements(&func)),
                value_op::CTOR_PROTO => vm.jit_ctor_proto(&func),
                value_op::MATERIALIZE => {
                    MATERIALIZED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    #[cfg(test)]
                    MATERIALIZED_HERE.with(|c| c.set(c.get() + 1));
                    let n = (imm >> 32) as usize;
                    let words = std::slice::from_raw_parts(a.add(2), n);
                    vm.jit_materialize_receiver(func, *a.add(1), imm as u32, words)
                }
                _ => vm.jit_inlined_closure(&func, imm as u32),
            };
            0
        });
        if r == EXIT_PANIC {
            // The panic is resumed when compiled code returns; the hole
            // sends the instruction to the VM meanwhile.
            return raw_layout::EMPTY;
        }
        out.bits()
    }
}

/// `GetNamed` of an inlined callee whose site is not one the field
/// operations take (design-jsir.md §14.24): [`h_get_named_fast`], then
/// [`h_get_named_mega`] if `name` is not null; the property's word, or
/// the hole (the VM then runs the instruction in the materialized frames).
/// The VM's accumulator is left as it was.
extern "C" fn h_named_get_v(
    ctx: *mut Ctx,
    obj: *const RawValue,
    site: *const InlineCache,
    layout: *const ObjLayout,
    name: *const RawValue,
) -> u64 {
    // SAFETY: only called by JSIR code, with its context block, a scratch
    // word of its machine frame, a site of an inlined callee's code block,
    // the backend's checked layout and the name's entry in that callee's
    // constant pool, or null (all live as long as the code). The
    // accumulator is a valid raw value of the VM, restored before return.
    unsafe {
        let saved = *(*ctx).acc;
        let hit = h_get_named_fast(ctx, obj, site, layout) != 0
            || (!name.is_null() && h_get_named_mega(ctx, obj, site, name) != 0);
        let r = if hit {
            (*(*ctx).acc).bits()
        } else {
            raw_layout::EMPTY
        };
        (*ctx).acc.write(saved);
        r
    }
}

/// `GetKeyed` of an inlined callee after a miss of the inline dense path
/// (`Vm::jit_inlined_get_keyed`; `site`: the keyed site, or null): the
/// value's word, or the hole (the VM then runs the instruction).
extern "C" fn h_keyed_get_v(
    ctx: *mut Ctx,
    obj: *const RawValue,
    key: *const RawValue,
    site: *const oxide_js_bytecode::code::KeyedCache,
) -> u64 {
    // SAFETY: only called by JSIR code, with its context block, scratch
    // words of its machine frame holding valid raw values and a keyed site
    // of an inlined callee's code block (live as long as the code) or null.
    unsafe {
        let (recv, key, site) = (*obj, *key, site.as_ref());
        let mut out = raw_layout::EMPTY;
        with_vm_light(ctx, |vm| {
            if let Some(v) = vm.jit_inlined_get_keyed(site, recv, key) {
                out = v.bits();
            }
            0
        });
        out
    }
}

/// `SetKeyed` of `*v` by an inlined callee after a miss of the inline
/// dense path (`Vm::jit_inlined_set_keyed`): 1 if stored, 0 (the VM then
/// runs the instruction).
extern "C" fn h_keyed_set_v(
    ctx: *mut Ctx,
    obj: *const RawValue,
    key: *const RawValue,
    v: *const RawValue,
) -> u64 {
    // SAFETY: as for `h_keyed_get_v`.
    unsafe {
        let (recv, key, v) = (*obj, *key, *v);
        let r = with_vm_light(ctx, |vm| i64::from(vm.jit_inlined_set_keyed(recv, key, v)));
        u64::from(r == 1)
    }
}

/// `SetNamed` of value `*v` by an inlined callee ([`h_set_named_fast`]:
/// an own data property or a cached transition): 1 if done, 0 (the VM
/// then runs the instruction). The VM's accumulator is left as it was.
extern "C" fn h_named_set_v(
    ctx: *mut Ctx,
    obj: *const RawValue,
    site: *const InlineCache,
    layout: *const ObjLayout,
    v: *const RawValue,
) -> u64 {
    // SAFETY: as for `h_named_get_v`; `v` is a scratch word of the machine
    // frame holding a valid raw value.
    unsafe {
        let saved = *(*ctx).acc;
        (*ctx).acc.write(*v);
        let r = h_set_named_fast(ctx, obj, site, layout);
        (*ctx).acc.write(saved);
        u64::from(r)
    }
}

/// `*dst = *src` for a string, symbol or BigInt stored into raw heap
/// storage (an environment slot): marks its primitive table entry escaped
/// (see `Vm::jit_escape`). The cell has passed the write barrier.
extern "C" fn h_escape(ctx: *mut Ctx, dst: *mut RawValue, src: *const RawValue) {
    // SAFETY: compiled code passes its context block, a raw heap storage
    // location (nothing else references it during the call) and a valid
    // raw value; the `&mut Vm` lives for the call only.
    unsafe {
        let r = *src;
        (*(*ctx).vm).jit_escape(&r);
        dst.write(r);
    }
}

/// What one optimized code object assumes about stable shapes
/// (design-jsir.md §7.4): the code is valid while none of `shapes` broke.
/// Owned by the JIT (`Jit::deps`) as long as the JIT; the code embeds its
/// address and compares [`Deps::epoch`] with the VM's stable epoch at its
/// entry and after every instruction that may run JavaScript
/// ([`h_revalidate`] on a mismatch).
#[derive(Debug)]
#[repr(C)]
pub(crate) struct Deps {
    /// The VM's stable epoch when the dependencies were last found valid.
    pub(crate) epoch: std::cell::Cell<u64>,
    /// False once one of the shapes broke.
    pub(crate) valid: std::cell::Cell<bool>,
    /// The code's entry once installed (an invalidation clears the slot's
    /// entry only if it is still this code).
    pub(crate) entry: std::cell::Cell<*const u8>,
    pub(crate) shapes: Vec<u32>,
    /// The function's slot (boxed by the JIT, as long as the JIT).
    pub(crate) slot: *const OptSlot,
}

/// Offset of [`Deps::epoch`] for the code generator.
pub(crate) const DEPS_EPOCH: i32 = offset_of!(Deps, epoch) as i32;

impl Deps {
    pub(crate) fn new(shapes: Vec<u32>, slot: &OptSlot, epoch: u64) -> Deps {
        Deps {
            epoch: std::cell::Cell::new(epoch),
            valid: std::cell::Cell::new(true),
            entry: std::cell::Cell::new(std::ptr::null()),
            shapes,
            slot: std::ptr::from_ref(slot),
        }
    }

    /// Records the entry of the code of the record at address `deps` (0:
    /// none) when it is installed.
    pub(crate) fn installed(deps: usize, entry: *const u8) {
        if deps == 0 {
            return;
        }
        // SAFETY: `deps` is the address of a record the JIT owns for as long
        // as itself (`Jit::deps`), and the JIT is installing code.
        let d = unsafe { &*(deps as *const Deps) };
        d.entry.set(entry);
    }

    /// Processes the stable shapes that broke (`broken`) at epoch `epoch`:
    /// a record depending on one becomes invalid and its function's code is
    /// dropped if it is still installed (the function is recompiled later,
    /// without assuming that shape: it is not stable any more); the others
    /// are valid at `epoch`.
    pub(crate) fn revalidate_all(records: &[Box<Deps>], broken: &[u32], epoch: u64) {
        for d in records {
            if !d.valid.get() {
                continue;
            }
            if d.shapes.iter().any(|s| broken.contains(s)) {
                d.valid.set(false);
                // SAFETY: slots are boxed by the JIT as long as its code
                // (and the records).
                let slot = unsafe { &*d.slot };
                let e = d.entry.get();
                if !e.is_null() && slot.entry.get() == e {
                    slot.entry.set(std::ptr::null());
                    crate::opt_retired();
                    if slot.state.get() == OPT_INSTALLED {
                        slot.state.set(OPT_IDLE);
                        slot.counter.set(slot.retry);
                    }
                }
                crate::OPT_DEOPTS.with(|c| c.set(c.get() + 1));
            } else {
                d.epoch.set(epoch);
            }
        }
    }
}

/// The stable epoch moved on since optimized code with dependency record
/// `deps` last checked (design-jsir.md §7.4): processes the broken stable
/// shapes for every record (`Jit::revalidate`). Returns 1 if this code is
/// still valid, else 0 (it leaves through the state of the instruction it
/// is at).
extern "C" fn h_revalidate(ctx: *mut Ctx, deps: *const Deps) -> i64 {
    // SAFETY: only called by JSIR code, with its context block and its
    // dependency record (owned by the JIT, which outlives the code); the VM
    // is only read (its broken-shape list is a cell).
    unsafe {
        let jit = &*(*ctx).jit;
        let vm = &*(*ctx).vm;
        jit.revalidate(vm);
        i64::from((*deps).valid.get())
    }
}

/// The optimizing tier's state of one baseline function (see
/// `docs/design-optjit.md`). The JIT keeps it boxed (at a fixed address,
/// embedded in the function's baseline code and its optimized code) as long
/// as the code; only the thread running the code uses it.
#[derive(Debug)]
#[repr(C)]
pub(crate) struct OptSlot {
    /// The optimized code's entry (null: none installed).
    pub(crate) entry: std::cell::Cell<*const u8>,
    /// Baseline calls plus back-edges until the next tier-up attempt.
    pub(crate) counter: std::cell::Cell<i64>,
    /// The baseline function index.
    pub(crate) func: u32,
    /// [`OPT_IDLE`], [`OPT_INSTALLED`] or [`OPT_DISABLED`].
    pub(crate) state: std::cell::Cell<u8>,
    /// How often the optimized code was invalidated.
    pub(crate) invalidations: std::cell::Cell<u32>,
    /// The counter after an invalidation.
    pub(crate) retry: i64,
    /// Deopt reasons recorded so far (see `opt::REASON_ENTRY`).
    pub(crate) failed: std::cell::RefCell<Vec<u32>>,
    /// The optimized code's entry points by pc.
    pub(crate) entries: std::cell::RefCell<Vec<bool>>,
    /// A loop header (pc + 1; 0: none) at which baseline code found the
    /// installed code without an entry once (see `Jit::tier_up`).
    pub(crate) osr_miss: std::cell::Cell<u32>,
    /// Recompilations for another OSR entry so far.
    pub(crate) osr_recompiles: std::cell::Cell<u32>,
    /// Invalidations after which the function stays in the baseline tier
    /// (`opt::max_recompiles` of its size).
    pub(crate) max_recompiles: u32,
    /// Whether the function waited for more heat once (generic code,
    /// `opt::generic_heat`).
    pub(crate) waited: std::cell::Cell<bool>,
    /// Deopts of this function's code while it ran inline in another
    /// function's optimized code (design-jsir.md §7.2: a deopt is recorded
    /// against the code block that contains the failed check); see
    /// `crate::inline` for what the optimizing tier does with them.
    pub(crate) inline_deopts: std::cell::Cell<u32>,
    /// When the function's JSIR request first waited for frame templates
    /// (design-jsir.md §14.32, `inline::template_wait`).
    pub(crate) template_since: std::cell::Cell<Option<std::time::Instant>>,
    /// Tier-up attempts deferred for templates so far.
    pub(crate) template_polls: std::cell::Cell<u32>,
    /// [`TEMPLATE_NONE`], [`TEMPLATE_ARMED`] or [`TEMPLATE_DONE`]: the
    /// compilation that refused waiting sites is redone once (design-jsir.md
    /// §14.32), from `template_code` with an entry at `template_osr`.
    pub(crate) template_retry: std::cell::Cell<u8>,
    pub(crate) template_code: std::cell::RefCell<std::rc::Weak<oxide_js_bytecode::code::CodeBlock>>,
    pub(crate) template_osr: std::cell::Cell<u32>,
    /// The arguments that were not Numbers in some call that asked for
    /// optimized code (`Vm::jit_top_args_not_numbers`, accumulated).
    pub(crate) args_not_numbers: std::cell::Cell<u64>,
}

/// Marks call site `site` as wanted by `slot`'s function (design-jsir.md
/// §14.32, [`CallSite::wanted`]).
pub(crate) fn want_template(site: *const CallSite, slot: &OptSlot) {
    // SAFETY: `site` is one of the backend's call sites, which live as
    // long as the backend (compiled code embeds their addresses) and are
    // only used on its thread.
    unsafe { (*site).wanted.set(std::ptr::from_ref(slot)) };
}

/// `slot` without the borrow of the backend's slot vector it came from,
/// so the backend can compile for it (as `h_tier_up` does with the
/// address compiled code passes).
pub(crate) fn slot_unbound<'a>(slot: &OptSlot) -> &'a OptSlot {
    // SAFETY: slots are boxed and kept for the backend's life (compiled
    // code embeds their addresses); callers use the reference only while
    // the backend is alive.
    unsafe { &*std::ptr::from_ref(slot) }
}

/// No redo for templates planned ([`OptSlot::template_retry`]).
pub(crate) const TEMPLATE_NONE: u8 = 0;
/// A redo planned for when a site it refused gets its template.
pub(crate) const TEMPLATE_ARMED: u8 = 1;
/// Redone (or given up): never again.
pub(crate) const TEMPLATE_DONE: u8 = 2;

pub(crate) const OPT_IDLE: u8 = 0;
pub(crate) const OPT_INSTALLED: u8 = 1;
pub(crate) const OPT_DISABLED: u8 = 2;
/// Compiling in the background.
pub(crate) const OPT_COMPILING: u8 = 3;

/// Field offsets of [`OptSlot`] for the code generator.
pub(crate) const SLOT_OPT_ENTRY: i32 = offset_of!(OptSlot, entry) as i32;
pub(crate) const SLOT_COUNTER: i32 = offset_of!(OptSlot, counter) as i32;

impl OptSlot {
    pub(crate) fn new(func: u32, threshold: u32) -> OptSlot {
        OptSlot {
            entry: std::cell::Cell::new(std::ptr::null()),
            counter: std::cell::Cell::new(i64::from(threshold)),
            func,
            state: std::cell::Cell::new(OPT_IDLE),
            invalidations: std::cell::Cell::new(0),
            retry: i64::from(threshold).max(1) * 2,
            failed: std::cell::RefCell::new(Vec::new()),
            entries: std::cell::RefCell::new(Vec::new()),
            osr_miss: std::cell::Cell::new(0),
            osr_recompiles: std::cell::Cell::new(0),
            max_recompiles: crate::opt::MAX_RECOMPILES,
            waited: std::cell::Cell::new(false),
            inline_deopts: std::cell::Cell::new(0),
            template_since: std::cell::Cell::new(None),
            template_polls: std::cell::Cell::new(0),
            template_retry: std::cell::Cell::new(TEMPLATE_NONE),
            template_code: std::cell::RefCell::new(std::rc::Weak::new()),
            template_osr: std::cell::Cell::new(0),
            args_not_numbers: std::cell::Cell::new(0),
        }
    }

    /// The optimized entry, if one is installed with an entry point at
    /// `pc`.
    pub(crate) fn entry_at(&self, pc: u32) -> Option<*const u8> {
        let e = self.entry.get();
        (!e.is_null() && self.entries.borrow().get(pc as usize).copied() == Some(true)).then_some(e)
    }
}

/// The baseline code of `slot`'s function ran out of its tier-up counter at
/// `pc` (0: function entry, else a loop header): compiles the optimized
/// code if there is none yet. Returns 1 if the baseline should continue in
/// the optimized code at `pc`, else 0.
extern "C" fn h_tier_up(ctx: *mut Ctx, slot: *const OptSlot, pc: u32) -> i64 {
    // SAFETY: only called by baseline code, with its context block and its
    // function's slot (owned by the backend, alive as long as the code).
    // The VM is only read (the top frame's code block), and no reference to
    // it is live while a helper runs.
    unsafe {
        let slot = &*slot;
        let jit = &*(*ctx).jit;
        let vm = &*(*ctx).vm;
        match catch_unwind(AssertUnwindSafe(|| jit.tier_up(slot, vm, pc))) {
            Ok(go) => i64::from(go),
            Err(p) => {
                slot.state.set(OPT_DISABLED);
                slot.counter.set(i64::MAX / 2);
                (*ctx).panic = Some(p);
                0
            }
        }
    }
}

/// `OXJS_IR_BACKOFF=<f>` (default [`DEOPT_BACKOFF`]; 1: off): after its
/// `n`-th invalidation by a deopt, a function waits `f^(n-1)` times
/// [`OptSlot::retry`] baseline calls plus loop iterations before it is
/// recompiled (design-multitier.md §13): a function that keeps deopting
/// costs a JSIR compilation less and less often.
fn deopt_backoff() -> i64 {
    static F: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *F.get_or_init(|| {
        std::env::var("OXJS_IR_BACKOFF")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .filter(|&f: &i64| f >= 1)
            .unwrap_or(DEOPT_BACKOFF)
    })
}

/// See [`deopt_backoff`].
pub(crate) const DEOPT_BACKOFF: i64 = 2;

/// `OXJS_IR_DEOPT_CAP=<n>` (default [`DEOPT_CAP`]; 0: no cap besides
/// `opt::max_recompiles`): invalidations by deopts after which a function
/// keeps its baseline code.
fn deopt_cap() -> u32 {
    static N: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        match std::env::var("OXJS_IR_DEOPT_CAP")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(DEOPT_CAP)
        {
            0 => u32::MAX,
            n => n,
        }
    })
}

/// See [`deopt_cap`].
pub(crate) const DEOPT_CAP: u32 = 0;

/// The tier-up counter after the `n`-th invalidation (`n` ≥ 1) of a
/// function whose first retry waits `retry` (see [`deopt_backoff`]).
pub(crate) fn retry_after(retry: i64, n: u32) -> i64 {
    let mut c = retry.max(1);
    for _ in 1..n {
        c = c.saturating_mul(deopt_backoff()).min(i64::MAX / 4);
    }
    c
}

/// A guard of optimized code failed (`reason`: see `opt::REASON_ENTRY`):
/// records it and invalidates the optimized code (it is recompiled later
/// with less speculation, or never after `opt::MAX_RECOMPILES`). The
/// compiled code then returns the pc to the interpreter.
extern "C" fn h_deopt(ctx: *mut Ctx, slot: *const OptSlot, reason: u32) {
    // SAFETY: only called by optimized code with its function's slot.
    let slot = unsafe { &*slot };
    let had_code = !slot.entry.get().is_null();
    crate::OPT_DEOPTS.with(|c| c.set(c.get() + 1));
    if oxide_js_vm::evlog::enabled() {
        oxide_js_vm::evlog::event(
            "deopt",
            format_args!(
                "func={}\treason={reason:#x}\tinvalidations={}",
                slot.func,
                slot.invalidations.get()
            ),
        );
    }
    if crate::stats_enabled() {
        crate::stats_line(&format!(
            "oxjs-jit-stats: deopt in function {} at {reason:#x} t {}",
            slot.func,
            crate::unix_ms()
        ));
    }
    if let Ok(mut f) = slot.failed.try_borrow_mut()
        && !f.contains(&reason)
    {
        f.push(reason);
    }
    if !slot.entry.get().is_null() {
        slot.entry.set(std::ptr::null());
        crate::opt_retired();
        let n = slot.invalidations.get() + 1;
        slot.invalidations.set(n);
        if n >= slot.max_recompiles.min(deopt_cap()) {
            slot.state.set(OPT_DISABLED);
            slot.counter.set(i64::MAX / 2);
        } else {
            slot.state.set(OPT_IDLE);
            slot.counter.set(retry_after(slot.retry, n));
        }
    }
    if crate::jitmap::enabled() {
        // SAFETY: compiled code passes its context block, whose JIT
        // outlives the code; the JIT is only read (its id).
        let jit = unsafe { (*(*ctx).jit).id };
        crate::jitmap::line(format_args!(
            "deopt\t{jit}\t{}\t{reason:#x}\t{}\t{}",
            slot.func,
            slot.invalidations.get(),
            u8::from(had_code && slot.state.get() == OPT_DISABLED)
        ));
    }
}

/// Register 0 of the frame `depth` frames deep (optimized code writing its
/// frame back at an exit, when a helper may have pushed frames above it).
extern "C" fn h_frame_regs(ctx: *mut Ctx, depth: u64) -> *mut RawValue {
    // SAFETY: only called by compiled code with its context block; no
    // other reference to the VM is live while a helper runs.
    let vm = unsafe { &mut *(*ctx).vm };
    vm.jit_regs_of((depth as usize).saturating_sub(1))
}

/// The number of frames (optimized code records its frame's depth).
extern "C" fn h_depth(ctx: *mut Ctx) -> u64 {
    // SAFETY: as for `h_frame_regs`; the VM is only read.
    let vm = unsafe { &*(*ctx).vm };
    vm.jit_depth() as u64
}

/// A `Math` function optimized code calls (`op`: see `opt::MathOp`),
/// computed exactly like the built-in.
extern "C" fn h_math(op: u32, x: f64, y: f64) -> f64 {
    crate::opt::MathOp::from_u32(op).map_or(f64::NAN, |m| m.eval(x, y))
}

/// `s.charCodeAt(i)` for optimized code: the code unit, or -1 when `*s`
/// is not a string or `i` not an index of it (the caller deoptimizes).
extern "C" fn h_char_code_at(ctx: *mut Ctx, s: *const RawValue, i: f64) -> i32 {
    // SAFETY: compiled code passes its context block and a pointer to a
    // valid value in the value stack (the call's `this` register); both
    // are only read.
    let (vm, s) = unsafe { (&*(*ctx).vm, &*s) };
    let Some(s) = vm.raw_str(s) else {
        return -1;
    };
    // `i` is an integer in range (no -0 subtlety: -0 is index 0, as in
    // ToIntegerOrInfinity).
    if !(i >= 0.0 && i.fract() == 0.0) {
        return -1;
    }
    s.units().get(i as usize).map_or(-1, |&u| i32::from(u))
}

/// `String.fromCharCode(x)` for optimized code: stores the one-unit
/// string into `*dst` (the accumulator).
extern "C" fn h_from_char_code(ctx: *mut Ctx, dst: *mut RawValue, x: f64) {
    let u = oxide_js_vm::conv::f64_to_int32(x) as u16;
    // SAFETY: compiled code passes its context block and the accumulator's
    // address; nothing else references it during the call.
    unsafe {
        set_raw(
            ctx,
            dst,
            &Value::String(oxide_js_vm::value::JsStr::from_unit(u)),
        );
    }
}

/// `a.push(v)` for optimized code ([`Vm::jit_array_push`]): the new
/// length, or -1 if it is not a plain append.
extern "C" fn h_array_push(ctx: *mut Ctx, this: *const RawValue, v: *const RawValue) -> i32 {
    // SAFETY: only called by optimized code with its context block and the
    // addresses of two registers of its frame, read (decoded) before the VM
    // is borrowed mutably; the helper does not call into JavaScript or
    // resize the VM's stacks.
    unsafe {
        let (this, v) = (raw_val(ctx, this), raw_val(ctx, v));
        with_vm_light(ctx, |vm| vm.jit_array_push(&this, &v)) as i32
    }
}

/// A primitive string's `length` for optimized code, or -1 when `*s` is
/// not a string (or too long for an int32).
extern "C" fn h_str_length(ctx: *mut Ctx, s: *const RawValue) -> i32 {
    // SAFETY: as for `h_char_code_at`.
    let (vm, s) = unsafe { (&*(*ctx).vm, &*s) };
    match vm.raw_str(s) {
        Some(s) => i32::try_from(s.len()).unwrap_or(-1),
        None => -1,
    }
}

/// ToInt32 of a double (the cases optimized code does not convert inline).
extern "C" fn h_to_int32(x: f64) -> i32 {
    oxide_js_vm::conv::f64_to_int32(x)
}

/// `x % y` on doubles (JavaScript's `%` is C's `fmod`).
extern "C" fn h_fmod(x: f64, y: f64) -> f64 {
    x % y
}

/// Checks the [`RawValue`] layout the code generator assumes (see
/// [`raw_layout`]; this guards against an accidental change).
pub(crate) fn layout_ok() -> bool {
    use oxide_js_vm::value::PrimRef;
    // In memory, a raw value is its bits (`repr(transparent)` over `u64`).
    let in_memory = |r: RawValue| {
        // SAFETY: a `RawValue` is 8 initialized bytes.
        unsafe { std::ptr::from_ref(&r).cast::<u64>().read_unaligned() }
    };
    let obj = RawValue::Object(ObjRef::from_bits(0x0000_1234_9abc_def0));
    let s = RawValue::String(PrimRef::from_index(0xdead_beef));
    std::mem::size_of::<RawValue>() == raw_layout::SIZE
        && in_memory(obj) == obj.bits()
        && obj.bits() == (raw_layout::TAG_OBJECT << raw_layout::TAG_SHIFT) | 0x1234_9abc_def0
        && s.bits() == (raw_layout::TAG_STRING << raw_layout::TAG_SHIFT) | 0xdead_beef
        && RawValue::Number(1.5).bits() == 1.5f64.to_bits()
        && RawValue::Number(f64::NAN).bits() == raw_layout::CANONICAL_NAN
        && RawValue::Bool(true).bits() == raw_layout::TRUE
        && RawValue::Bool(false).bits() == raw_layout::FALSE
        && RawValue::Undefined.bits() == raw_layout::UNDEFINED
        && RawValue::Null.bits() == raw_layout::NULL
        && RawValue::Empty.bits() == raw_layout::EMPTY
        // An int32 word: the tag, the int32 in the low 32 bits.
        && RawValue::Int32(-2).bits()
            == (raw_layout::TAG_INT32 << raw_layout::TAG_SHIFT) | 0xFFFF_FFFE
        && RawValue::Int32(-2).as_number() == Some(-2.0)
        // Machine NaNs (x86's default NaN, Rust's) stay doubles.
        && 0xFFF8_0000_0000_0000 < raw_layout::FIRST_TAGGED
        && f64::NAN.to_bits() < raw_layout::FIRST_TAGGED
}

/// Everything compiled code needs to read objects in place: the VM's
/// [`JitLayout`] plus the layouts of `Vec` and `Option<ObjRef>`, which
/// Rust does not define and [`probe`] measures.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ObjLayout {
    pub(crate) l: JitLayout,
    /// Offset of a `Vec`'s buffer pointer.
    pub(crate) vec_ptr: i32,
    /// Offset of a `Vec`'s length.
    pub(crate) vec_len: i32,
    /// Offset of the discriminant byte of an `Option<ObjRef>`.
    pub(crate) opt_tag: i32,
    /// That byte for `Some`.
    pub(crate) opt_some: u8,
    /// Offsets of a `Some`'s handle index and generation (`u32`s).
    pub(crate) opt_index: i32,
    pub(crate) opt_generation: i32,
    /// Offset of a `Vec`'s capacity.
    pub(crate) vec_cap: i32,
    /// The frame stack layout (calls in compiled code).
    pub(crate) f: oxide_js_vm::jit::JitFrameLayout,
    /// What the inline caches read (`None`: they use the helpers).
    pub(crate) ic: Option<IcLayout>,
    /// The built-ins calls recognize (see [`Intrinsics`]).
    pub(crate) intr: Intrinsics,
    /// Where string lengths are (`None`: equality leaves strings to the
    /// VM).
    pub(crate) strs: Option<StrLayout>,
}

/// How compiled code reads the length of a string word in place (see
/// `oxide_js_vm::jit::JitStringLayout`): the primitive table's entries
/// `Vec` at offset `entries` of the `Vm`, `entry_size` bytes per entry, a
/// string entry's `Rc` pointer at `entry_str`, and the length (`u32`,
/// `lazy` for a lazy string not produced yet) at `len` from that pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StrLayout {
    pub(crate) entries: i32,
    pub(crate) entry_size: i64,
    pub(crate) entry_str: i32,
    pub(crate) len: i32,
    pub(crate) lazy: u32,
    /// A string's `JsStr::addr` minus its `Rc` pointer.
    pub(crate) addr: i64,
    /// The keyed megamorphic cache ([`keyed_probe`]).
    pub(crate) keyed: Option<oxide_js_vm::jit::JitKeyedLayout>,
}

/// The keyed megamorphic cache's layout, if an entry's key is the string's
/// `Rc` pointer (0: none), as compiled code compares it.
fn keyed_probe(vm: &Vm) -> Option<oxide_js_vm::jit::JitKeyedLayout> {
    use oxide_js_vm::value::JsStr;
    if std::mem::size_of::<Option<JsStr>>() != 8 {
        return None;
    }
    let word = |s: &Option<JsStr>| {
        // SAFETY: an `Option<JsStr>` is 8 bytes (checked above), the `Rc`
        // pointer or its niche: initialized in both variants.
        unsafe { std::mem::transmute_copy::<Option<JsStr>, usize>(s) }
    };
    let s = JsStr::from("ab");
    // SAFETY: as in `str_probe`: a `JsStr` is one `Rc` pointer (8 bytes).
    let rc = unsafe { std::mem::transmute_copy::<JsStr, usize>(&s) };
    (word(&None) == 0 && word(&Some(s.clone())) == rc).then(|| vm.jit_keyed_layout())
}

/// Measures [`StrLayout`] and checks it on the empty string's entry of
/// `vm`; `None` if anything does not match.
fn str_probe(vm: &Vm, vec_ptr: i32) -> Option<StrLayout> {
    use oxide_js_vm::value::JsStr;
    let sl = vm.jit_string_layout();
    let (len_off, align) = JsStr::jit_len_layout();
    if std::mem::size_of::<JsStr>() != 8 || align != 8 || !str_len_enabled() {
        return None;
    }
    // The `Rc` pointer of a `JsStr` and the address of its string header.
    let rc_word = |s: &JsStr| {
        // SAFETY: a `JsStr` is one `Rc` (8 bytes, checked above), a
        // non-null pointer: copying it as a `usize` reads that pointer.
        unsafe { std::mem::transmute_copy::<JsStr, usize>(s) }
    };
    let probe = JsStr::from("ab");
    let delta = probe.addr().checked_sub(rc_word(&probe))?;
    if delta > 64 {
        return None;
    }
    let len = i32::try_from(delta + len_off).ok()?;
    // The live table: entry 0, the empty string.
    let (s, at) = vm.jit_string_entry(0)?;
    let vm_addr = std::ptr::from_ref(vm).cast::<u8>();
    // SAFETY: `entries + vec_ptr` is the offset of the entries `Vec`'s
    // buffer pointer in `Vm` (from `offset_of!` and the measured `Vec`
    // layout), read while `vm` is borrowed.
    let buf = unsafe {
        vm_addr
            .add(sl.entries + vec_ptr as usize)
            .cast::<usize>()
            .read()
    };
    if buf + sl.entry_str != at || rc_word(s) + delta != s.addr() {
        return None;
    }
    // SAFETY: `s` is alive (borrowed from `vm`) and its header holds the
    // `u32` length at `len_off` (`offset_of!`), `delta` bytes after the
    // `Rc` pointer (measured above).
    let n = unsafe {
        (rc_word(s) as *const u8)
            .add(delta + len_off)
            .cast::<u32>()
            .read()
    };
    if n != 0 || !s.is_empty() {
        return None;
    }
    Some(StrLayout {
        entries: i32::try_from(sl.entries).ok()?,
        entry_size: i64::try_from(sl.entry_size).ok()?,
        entry_str: i32::try_from(sl.entry_str).ok()?,
        len,
        lazy: JsStr::JIT_LAZY_LEN,
        addr: delta as i64,
        keyed: keyed_probe(vm),
    })
}

/// `OXJS_JIT_STR_LEN=0`: equality does not compare string lengths in
/// compiled code (for A/B runs).
fn str_len_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_JIT_STR_LEN").is_none_or(|v| v != "0"))
}

/// The native behaviours (`NativeData::f` as addresses) of the built-ins
/// of `oxide_js_vm::jit::intrinsic`, read from the first realm when the
/// layout is probed (before any script ran), and the offset of the
/// behaviour in a native function's data: a `Call` whose callee is a
/// native function with one of these behaviours runs through
/// [`h_call_intrinsic`]. All 0 (none recognized) unless every one was
/// found and they are distinct. Function pointers are the same in every
/// VM of the process, so the stubs embed them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Intrinsics {
    pub(crate) off: usize,
    pub(crate) f: [usize; oxide_js_vm::jit::intrinsic::COUNT],
}

impl Intrinsics {
    /// Reads them from `vm` (see the type's docs).
    fn probe(vm: &Vm) -> Intrinsics {
        use oxide_js_vm::jit::intrinsic::{BUILTINS, COUNT};
        let mut out = Intrinsics::default();
        for (k, (holder, name)) in BUILTINS.iter().enumerate() {
            let Some((f, off)) = vm.jit_builtin(holder, name) else {
                return Intrinsics::default();
            };
            if f == 0 || (k > 0 && off != out.off) || out.f[..k].contains(&f) {
                return Intrinsics::default();
            }
            out.off = off;
            out.f[k] = f;
        }
        debug_assert!(out.f.iter().all(|&f| f != 0) && out.f.len() == COUNT);
        out
    }

    /// Whether calls recognize them.
    pub(crate) fn on(&self) -> bool {
        self.f[0] != 0 && intrinsics_enabled()
    }
}

/// `OXJS_JIT_INTRINSICS=0`: calls do not recognize built-ins (for A/B
/// runs).
fn intrinsics_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OXJS_JIT_INTRINSICS").is_none_or(|v| v != "0"))
}

/// The VM's [`JitIcLayout`](oxide_js_vm::jit::JitIcLayout) plus the layouts
/// of `Option<usize>` and `Option<Vec<u8>>` (measured by [`probe`]).
#[derive(Debug, Clone, Copy)]
pub(crate) struct IcLayout {
    pub(crate) l: oxide_js_vm::jit::JitIcLayout,
    /// `Option<usize>`: offset of the discriminant byte, its value for
    /// `Some`, and the payload's offset.
    pub(crate) optu_tag: i32,
    pub(crate) optu_some: u8,
    pub(crate) optu_value: i32,
}

/// The `usize`-sized words of `v`.
fn words<T>(v: &T) -> Vec<usize> {
    let n = std::mem::size_of::<T>() / std::mem::size_of::<usize>();
    let p = std::ptr::from_ref(v).cast::<usize>();
    // SAFETY: only called below on `Vec`s, which consist of initialized,
    // pointer-aligned `usize`-sized fields (pointer, capacity, length) and
    // have no padding: `n` words are in bounds and initialized.
    (0..n).map(|i| unsafe { p.add(i).read() }).collect()
}

/// Finds the pointer and length words of a `Vec` with three elements and
/// a capacity of 7.
fn vec_offsets<T>(v: &Vec<T>) -> Option<(i32, i32)> {
    if std::mem::size_of::<Vec<T>>() != 3 * std::mem::size_of::<usize>()
        || v.len() != 3
        || v.capacity() == 3
    {
        return None;
    }
    let w = words(v);
    let ptr = w.iter().position(|&x| x == v.as_ptr() as usize)?;
    let len = w.iter().position(|&x| x == 3)?;
    let size = std::mem::size_of::<usize>();
    Some(((ptr * size) as i32, (len * size) as i32))
}

/// Measures the layouts compiled code relies on and checks them against
/// `vm` (reading its global object in place); `None` if anything does not
/// match, and compiled code then accesses objects only through the VM.
pub(crate) fn probe(vm: &Vm) -> Option<ObjLayout> {
    let l = vm.jit_layout()?;
    // `Vec`: measured on the two element types compiled code reads.
    let mut a: Vec<Value> = Vec::with_capacity(7);
    a.extend([Value::Undefined, Value::Null, Value::Undefined]);
    let mut b: Vec<RawValue> = Vec::with_capacity(7);
    b.extend((0..3).map(|_| RawValue::Undefined));
    let (vec_ptr, vec_len) = vec_offsets(&a)?;
    if vec_offsets(&b)? != (vec_ptr, vec_len) {
        return None;
    }
    // Frame records (`Vec<[u64; 15]>` stands in for them: `Vec`'s layout
    // does not depend on the element type).
    let mut c: Vec<[u64; 15]> = Vec::with_capacity(7);
    c.extend([[0; 15]; 3]);
    if vec_offsets(&c)? != (vec_ptr, vec_len) {
        return None;
    }
    let vec_cap = (0..3)
        .map(|i| i * 8)
        .find(|&w| w != vec_ptr && w != vec_len)?;
    if words(&c)[vec_cap as usize / 8] != c.capacity() {
        return None;
    }
    let f = vm.jit_frame_layout();
    if f.frame_size > TEMPLATE_WORDS * 8
        || !f.frame_size.is_multiple_of(8)
        || f.kind_box != 8
        || !rc_ok()
    {
        return None;
    }
    // `Option<ObjRef>`: three `u32`s, the handle's index and generation
    // and a discriminant word.
    if std::mem::size_of::<Option<ObjRef>>() != 12 {
        return None;
    }
    let some = Some(ObjRef::from_bits(0x1111_2222_3333_4444));
    let none: Option<ObjRef> = None;
    let sp = std::ptr::from_ref(&some).cast::<u32>();
    // SAFETY: a `Some(ObjRef)` of 12 bytes is three initialized `u32`s
    // (the handle's two and the discriminant, no padding), 4-aligned.
    let sw: Vec<u32> = (0..3).map(|i| unsafe { sp.add(i).read() }).collect();
    let index = sw.iter().position(|&x| x == 0x3333_4444)?;
    let generation = sw.iter().position(|&x| x == 0x1111_2222)?;
    let tag = (0..3).find(|i| *i != index && *i != generation)?;
    let tag_byte = |o: &Option<ObjRef>| {
        // SAFETY: the discriminant is initialized in every value; its first
        // byte is at the start of the word that is not the handle.
        unsafe { std::ptr::from_ref(o).cast::<u8>().add(tag * 4).read() }
    };
    let (opt_some, opt_none) = (tag_byte(&some), tag_byte(&none));
    if opt_some == opt_none {
        return None;
    }
    let layout = ObjLayout {
        l,
        vec_ptr,
        vec_len,
        opt_tag: (tag * 4) as i32,
        opt_some,
        opt_index: (index * 4) as i32,
        opt_generation: (generation * 4) as i32,
        vec_cap,
        f,
        ic: vm.jit_ic_layout().and_then(ic_probe),
        intr: Intrinsics::probe(vm),
        strs: str_probe(vm, vec_ptr),
    };
    check(vm, &layout).then_some(layout)
}

/// Measures the option layouts the inline caches need on top of the VM's
/// description: an `Option<EnvRef>` like an `Option<ObjRef>`, an
/// `Option<Vec<u8>>` that is a `Vec` when present (its absence is told by
/// the niche in the buffer pointer or the capacity, which compiled code
/// checks both: a present `Vec` has a non-null pointer and a capacity of
/// at most `isize::MAX`), and an `Option<usize>` with a tag.
fn ic_probe(l: oxide_js_vm::jit::JitIcLayout) -> Option<IcLayout> {
    use oxide_js_vm::value::EnvRef;
    if std::mem::size_of::<Option<EnvRef>>() != std::mem::size_of::<Option<ObjRef>>()
        || std::mem::size_of::<Option<Vec<u8>>>() != std::mem::size_of::<Vec<u8>>()
    {
        return None;
    }
    let v: Option<Vec<u8>> = Some(Vec::with_capacity(3));
    let at = std::ptr::from_ref(v.as_ref()?) as usize - std::ptr::from_ref(&v) as usize;
    if at != 0 {
        return None;
    }
    let some: Option<usize> = Some(0x5a5a);
    let none: Option<usize> = None;
    let value = std::ptr::from_ref(some.as_ref()?) as usize - std::ptr::from_ref(&some) as usize;
    if std::mem::size_of::<Option<usize>>() != 16 || (value != 0 && value != 8) {
        return None;
    }
    let tag = 8 - value;
    let byte = |o: &Option<usize>| {
        // SAFETY: the discriminant of an `Option<usize>` (16 bytes, the
        // payload at `value`) is in the other word; its first byte is
        // initialized in both variants.
        unsafe { std::ptr::from_ref(o).cast::<u8>().add(tag).read() }
    };
    let (s, n) = (byte(&some), byte(&none));
    if s == n {
        return None;
    }
    Some(IcLayout {
        l,
        optu_tag: tag as i32,
        optu_some: s,
        optu_value: value as i32,
    })
}

/// Whether an `Rc`'s strong count is the first word of what it points to
/// (compiled code increments and decrements frame records' code counts,
/// see [`oxide_js_vm::jit::JitFrameLayout`]).
fn rc_ok() -> bool {
    use std::rc::Rc;
    if std::mem::size_of::<Rc<[u64; 4]>>() != 8 {
        return false;
    }
    let a = Rc::new([7u64; 4]);
    // SAFETY: an `Rc` is one non-null pointer (checked by size); reading it
    // as a `usize` copies that pointer.
    let p = unsafe { std::mem::transmute_copy::<Rc<[u64; 4]>, usize>(&a) } as *const usize;
    // SAFETY: the pointer refers to the live allocation of `a`, whose
    // first word is initialized (the strong count, as checked).
    let count = || unsafe { p.read() };
    let one = count() == 1;
    let b = a.clone();
    let two = count() == 2;
    drop(b);
    one && two && count() == 1
}

/// Reads the global object's prototype in place, the way compiled code
/// does, and compares it with the VM's answer.
fn check(vm: &Vm, o: &ObjLayout) -> bool {
    let Some(global) = vm.jit_global() else {
        return false;
    };
    let l = &o.l;
    let vm_addr = std::ptr::from_ref(vm).cast::<u8>();
    // SAFETY: `heap_base` is the offset of a `usize` field of `Vm` (from
    // `offset_of!`), read while `vm` is borrowed.
    let base = unsafe { vm_addr.add(l.heap_base).cast::<usize>().read() };
    if base != vm.jit_heap_base() {
        return false;
    }
    // SAFETY: as above, for the flag array's address.
    let flags = unsafe { vm_addr.add(l.heap_flags).cast::<usize>().read() };
    if flags != vm.jit_heap_flags() {
        return false;
    }
    // SAFETY: as above, for the number of cell slots.
    let len = unsafe { vm_addr.add(l.heap_len).cast::<usize>().read() };
    if len != vm.jit_heap_len() {
        return false;
    }
    // SAFETY: as above, for the compact space's chunk table and length.
    let table = unsafe {
        (
            vm_addr.add(l.compact_table).cast::<usize>().read(),
            vm_addr.add(l.compact_len).cast::<usize>().read(),
        )
    };
    if table != vm.jit_compact_table() {
        return false;
    }
    let bits = global.to_bits();
    let (index, generation) = (bits as u32 as usize, (bits >> 32) as u32);
    let slot = (base + index * l.stride) as *const u8;
    // SAFETY: `global` is a live object, so cell `index` exists in the
    // cell array at `base` (measured by the VM on a live cell), and the
    // offsets come from the VM's measurements of the same types; the cell
    // is not mutated while `vm` is borrowed.
    unsafe {
        let tag = slot.add(l.slot_tag).cast::<u32>().read();
        let g = slot.add(l.slot_generation).cast::<u32>().read();
        let cell = slot.add(l.cell);
        if tag != l.slot_occupied || g != generation || cell.read() != CELL_OBJECT {
            return false;
        }
        let obj = cell.add(l.object);
        let proto = obj.add(l.proto);
        let is_some = proto.add(o.opt_tag as usize).read() == o.opt_some;
        let found = is_some.then(|| {
            let i = proto.add(o.opt_index as usize).cast::<u32>().read();
            let g = proto.add(o.opt_generation as usize).cast::<u32>().read();
            ObjRef::from_bits((u64::from(g) << 32) | u64::from(i))
        });
        if found != vm.jit_proto_of(global) {
            return false;
        }
    }
    named_ok(vm, o, base)
}

/// Checks the layout of shaped named storage (the shape, the number of
/// slot words, the inline words and the overflow buffer) by reading a
/// shaped object of the VM in place and comparing with what the VM says
/// it holds. True also when the VM has no such object to offer.
fn named_ok(vm: &Vm, o: &ObjLayout, base: usize) -> bool {
    let Some((probe, shape, words)) = vm.jit_named_probe() else {
        return true;
    };
    let l = &o.l;
    if l.inline_slots == 0 || std::mem::size_of::<RawValue>() != 8 {
        return false;
    }
    let bits = probe.to_bits();
    let (index, generation) = (bits as u32 as usize, (bits >> 32) as u32);
    let slot = (base + index * l.stride) as *const u8;
    // SAFETY: `probe` is a live object, so its cell is in the cell array
    // at `base` (as in `check`); the offsets come from the VM's
    // measurements of the same types, the storage is read only if its tag
    // says it is shaped, an inline word only below `inline_slots`, the
    // overflow buffer only if its address is not null and within its
    // length; nothing is mutated while `vm` is borrowed.
    unsafe {
        if slot.add(l.slot_tag).cast::<u32>().read() != l.slot_occupied
            || slot.add(l.slot_generation).cast::<u32>().read() != generation
            || slot.add(l.cell).read() != CELL_OBJECT
        {
            return false;
        }
        let named = slot.add(l.cell + l.object + l.named);
        if named.read() != NAMED_SHAPED
            || named.add(l.named_shape).cast::<u32>().read() != shape
            || usize::from(named.add(l.named_len).cast::<u16>().read()) != words.len()
        {
            return false;
        }
        let ov = named.add(l.named_overflow).cast::<*const u8>().read();
        let (optr, olen) = if ov.is_null() {
            (std::ptr::null::<u64>(), 0)
        } else {
            (
                ov.add(o.vec_ptr as usize).cast::<*const u64>().read(),
                ov.add(o.vec_len as usize).cast::<usize>().read(),
            )
        };
        if olen != words.len().saturating_sub(l.inline_slots) {
            return false;
        }
        words.iter().enumerate().all(|(i, w)| {
            let got = if i < l.inline_slots {
                named.add(l.named_inline + 8 * i).cast::<u64>().read()
            } else {
                optr.add(i - l.inline_slots).read()
            };
            got == *w
        })
    }
}

/// The GC write barrier for an in-place store of the accumulator into the
/// object referenced by the value at `obj`, if it is one (see
/// [`JitLayout`]): if the object is old and not remembered and the
/// accumulator is a young object or a string, symbol or BigInt (raw
/// storage: the next minor collection must trace the object to find the
/// primitive table entry), tells the VM. A string, symbol or BigInt is
/// also marked escaped (`docs/design-optjit.md` §16.5).
///
/// # Safety
///
/// `ctx` must be the context block of a live [`run`] and `o` the checked
/// layout of its VM; `obj` must point to a valid value. No pointer into
/// the heap may be held across the call (derive them afterwards).
unsafe fn write_barrier(ctx: *mut Ctx, o: &ObjLayout, obj: *const RawValue) {
    // SAFETY: as documented (the accumulator is a valid value).
    unsafe { write_barrier_of(ctx, o, obj, *(*ctx).acc) }
}

/// [`write_barrier`] for the store of value `stored`.
///
/// # Safety
///
/// As for [`write_barrier`].
unsafe fn write_barrier_of(ctx: *mut Ctx, o: &ObjLayout, obj: *const RawValue, stored: RawValue) {
    // SAFETY: as documented. A handle the VM handed out has an index below
    // the cell count, which is the length of the flag array; a compact
    // handle names a cell in the chunk table (`Raw::compact` checks the
    // chunk index), whose header is read only.
    unsafe {
        let Some(r) = (*obj).as_object() else {
            return;
        };
        if stored.prim().is_some() {
            (*(*ctx).vm).jit_escape(&stored);
        }
        let flags = (*ctx)
            .vm
            .cast::<u8>()
            .add(o.l.heap_flags)
            .cast::<*const u8>()
            .read();
        let raw = Raw::new(ctx, o);
        let mut r = r;
        if r.is_compact()
            && let Some(c) = raw.compact(r.to_bits())
            && c.read() as u32 == oxide_js_vm::COMPACT_FORWARDED
        {
            // A forwarded compact object: the store goes to its slot-table
            // cell (`Raw::obj`), which gets the barrier.
            match c.add(1).cast::<RawValue>().read().as_object() {
                Some(fat) => r = fat,
                None => return,
            }
        }
        let needed = if r.is_compact() {
            // A compact object (stage 4b): its header's flags; any object
            // or primitive-table entry then (`Vm::c_store`).
            match raw.compact(r.to_bits()) {
                Some(c) => {
                    let f = (c.read() >> compact_header::FLAGS_SHIFT) as u8;
                    f & (compact_header::OLD | compact_header::REMEMBERED) == compact_header::OLD
                        && (stored.as_object().is_some() || stored.prim().is_some())
                }
                None => true,
            }
        } else {
            let f = flags.add(r.to_bits() as u32 as usize).read();
            if f & o.l.barrier_mask != o.l.barrier_value {
                return;
            }
            match stored.as_object() {
                // A compact value is young unless its header says old; an
                // old one may not be marked yet by an incremental marking
                // in progress, which the VM knows.
                Some(v) if v.is_compact() => {
                    let young = raw.compact(v.to_bits()).is_none_or(|c| {
                        (c.read() >> compact_header::FLAGS_SHIFT) as u8 & compact_header::OLD == 0
                    });
                    if !young {
                        with_vm_light(ctx, |vm| {
                            vm.jit_value_barrier(r, v);
                            0
                        });
                        return;
                    }
                    true
                }
                // Young, or white while an incremental marking runs.
                Some(v) => {
                    flags.add(v.to_bits() as u32 as usize).read() & o.l.young_mask != o.l.old_flag
                }
                None => stored.prim().is_some(),
            }
        };
        if needed {
            with_vm_light(ctx, |vm| {
                vm.jit_write_barrier(r);
                0
            });
        }
    }
}

/// An object read in place by the fast helpers: a slot-table object (its
/// `JsObject`) or a compact cell (its header word; stage 4b, see
/// [`JitLayout`]).
#[derive(Clone, Copy)]
enum Obj {
    Fat(*mut u8),
    Compact(*mut u64),
}

/// A view of the VM's heap for the property and element fast paths: the
/// helpers below read objects in place like compiled code does (see
/// [`ObjLayout`]) and leave everything else to the VM.
struct Raw<'a> {
    o: &'a ObjLayout,
    base: *const u8,
    /// The number of cell slots at `base`.
    len: usize,
    /// The compact space's chunk table and its number of entries.
    table: *const usize,
    tlen: usize,
}

impl Raw<'_> {
    /// # Safety
    ///
    /// `ctx` must be the context block of a live [`run`] and `o` the
    /// checked layout of its VM (see [`probe`]); the view must not outlive
    /// the helper call (the cell array moves when the heap grows, and
    /// shrinks when a collection releases slots).
    unsafe fn new(ctx: *mut Ctx, o: &ObjLayout) -> Raw<'_> {
        // SAFETY: see the function docs: `heap_base` and `heap_len` are the
        // offsets of the cell array's address and length within the VM,
        // `compact_table` and `compact_len` those of the chunk table.
        let (base, len, table, tlen) = unsafe {
            let vm = (*ctx).vm.cast::<u8>();
            (
                vm.add(o.l.heap_base).cast::<*const u8>().read(),
                vm.add(o.l.heap_len).cast::<usize>().read(),
                vm.add(o.l.compact_table).cast::<*const usize>().read(),
                vm.add(o.l.compact_len).cast::<usize>().read(),
            )
        };
        Raw {
            o,
            base,
            len,
            table,
            tlen,
        }
    }

    /// The compact cell named by handle bits `bits` (index with
    /// `COMPACT_BIT`), if its chunk exists.
    ///
    /// # Safety
    ///
    /// As for [`Raw::new`] (the view is current).
    unsafe fn compact(&self, bits: u64) -> Option<*mut u64> {
        let w = (bits as u32 & !oxide_js_vm::COMPACT_BIT) as usize;
        let c = w >> oxide_js_vm::CHUNK_SHIFT;
        if c >= self.tlen {
            return None;
        }
        // SAFETY: entry `c` of the chunk table exists (checked above) and
        // is the address of a live chunk of `CHUNK_WORDS` words, which the
        // offset stays within.
        unsafe {
            let chunk = self.table.add(c).read() as *mut u64;
            Some(chunk.add(w & (oxide_js_vm::CHUNK_WORDS - 1)))
        }
    }

    /// The object named by handle bits `bits` (`ObjRef::to_bits`) if it is
    /// live: a slot-table cell of the generation, or a compact cell (with
    /// `epoch`, of the handle's epoch: for handles nothing keeps alive).
    ///
    /// # Safety
    ///
    /// As for [`Raw::new`].
    unsafe fn obj(&self, bits: u64, epoch: bool) -> Option<Obj> {
        // SAFETY: as documented; `compact` and `object` check the handle.
        unsafe {
            if bits as u32 & oxide_js_vm::COMPACT_BIT != 0 {
                let c = self.compact(bits)?;
                if epoch
                    && (c.read() >> compact_header::EPOCH_SHIFT) & 0xFFFF != (bits >> 32) & 0xFFFF
                {
                    return None;
                }
                if c.read() as u32 == oxide_js_vm::COMPACT_FORWARDED {
                    // A forwarded compact object: its slot-table cell
                    // (an object value in word 1) holds it.
                    let fat = c.add(1).cast::<RawValue>().read().as_object()?.to_bits();
                    return self.object(fat as u32, (fat >> 32) as u32).map(Obj::Fat);
                }
                return Some(Obj::Compact(c));
            }
            self.object(bits as u32, (bits >> 32) as u32).map(Obj::Fat)
        }
    }

    /// The object referenced by the value at `v`, if it is a live object
    /// (either representation).
    ///
    /// # Safety
    ///
    /// `v` must point to a valid value.
    unsafe fn value_obj(&self, v: *const RawValue) -> Option<Obj> {
        // SAFETY: as documented.
        unsafe { self.obj((*v).as_object()?.to_bits(), false) }
    }

    /// The kind tag of object `ob` (a compact object is ordinary).
    ///
    /// # Safety
    ///
    /// `ob` must come from this view in this helper call.
    unsafe fn kind_of(&self, ob: Obj) -> u8 {
        match ob {
            // SAFETY: as documented.
            Obj::Fat(p) => unsafe { self.kind(p) },
            Obj::Compact(_) => kind_tags::ORDINARY,
        }
    }

    /// The shape of object `ob` in shaped mode (a forwarded or dead
    /// compact cell has none).
    ///
    /// # Safety
    ///
    /// As for [`Raw::kind_of`].
    unsafe fn shape_of(&self, ob: Obj) -> Option<u32> {
        match ob {
            // SAFETY: as documented.
            Obj::Fat(p) => unsafe { self.shape(p) },
            Obj::Compact(c) => {
                // SAFETY: as documented: the header word.
                let s = unsafe { c.read() } as u32;
                (s < oxide_js_vm::COMPACT_FORWARDED).then_some(s)
            }
        }
    }

    /// Slot word `slot` of shaped object `ob` (see [`Raw::data_slot`]); for
    /// a compact cell, a word below its capacity (the caller's site says
    /// that the shape has it).
    ///
    /// # Safety
    ///
    /// As for [`Raw::kind_of`], and `ob` must be in shaped mode.
    unsafe fn slot_of(&self, ob: Obj, slot: usize) -> Option<*mut RawValue> {
        match ob {
            // SAFETY: as documented.
            Obj::Fat(p) => unsafe { self.data_slot(p, slot) },
            Obj::Compact(c) => {
                // SAFETY: the header's capacity is the number of slot
                // words of the cell, which follow the header and the
                // prototype word.
                unsafe {
                    let cap = (c.read() >> compact_header::CAP_SHIFT) as usize;
                    (slot < cap).then(|| c.add(2 + slot).cast::<RawValue>())
                }
            }
        }
    }

    /// The object of handle `(index, generation)` if the handle is live.
    ///
    /// # Safety
    ///
    /// As for [`Raw::new`] (the view is current).
    unsafe fn object(&self, index: u32, generation: u32) -> Option<*mut u8> {
        let l = &self.o.l;
        // Only a stale handle is past the table (a collection may release
        // free slots at its end).
        if index as usize >= self.len {
            return None;
        }
        // SAFETY: cell `index` exists (checked above); offsets as measured.
        unsafe {
            let slot = self.base.add(index as usize * l.stride).cast_mut();
            let live = slot.add(l.slot_tag).cast::<u32>().read() == l.slot_occupied
                && slot.add(l.slot_generation).cast::<u32>().read() == generation
                && slot.add(l.cell).read() == CELL_OBJECT;
            live.then(|| slot.add(l.cell + l.object))
        }
    }

    /// The object referenced by the value at `v`, if it is an object.
    ///
    /// # Safety
    ///
    /// `v` must point to a valid value.
    unsafe fn value_object(&self, v: *const RawValue) -> Option<*mut u8> {
        // SAFETY: as documented.
        match unsafe { (*v).as_object() } {
            Some(r) => {
                let bits = r.to_bits();
                // SAFETY: a value holds a handle the VM handed out.
                unsafe { self.object(bits as u32, (bits >> 32) as u32) }
            }
            None => None,
        }
    }

    /// The kind tag of object `obj`.
    ///
    /// # Safety
    ///
    /// `obj` must come from [`Raw::object`] in this helper call.
    unsafe fn kind(&self, obj: *mut u8) -> u8 {
        // SAFETY: as documented.
        unsafe { obj.add(self.o.l.kind).read() }
    }

    /// The shape of object `obj`, if its named properties are shaped.
    ///
    /// # Safety
    ///
    /// As for [`Raw::kind`].
    unsafe fn shape(&self, obj: *mut u8) -> Option<u32> {
        let l = &self.o.l;
        // SAFETY: as documented; the shape is read only in shaped mode.
        unsafe {
            let named = obj.add(l.named);
            (named.read() == NAMED_SHAPED).then(|| named.add(l.named_shape).cast::<u32>().read())
        }
    }

    /// The buffer and length of the `Vec` at `v`.
    ///
    /// # Safety
    ///
    /// `v` must point to a live `Vec<T>`.
    unsafe fn vec<T>(&self, v: *mut u8) -> (*mut T, usize) {
        // SAFETY: as documented; offsets measured by `probe`.
        unsafe {
            (
                v.add(self.o.vec_ptr as usize).cast::<*mut T>().read(),
                v.add(self.o.vec_len as usize).cast::<usize>().read(),
            )
        }
    }

    /// Slot word `slot` of shaped object `obj`: the value of a data
    /// property when the caller's site says so for the object's shape (the
    /// words do not).
    ///
    /// # Safety
    ///
    /// As for [`Raw::kind`], and `obj` must be in shaped mode.
    unsafe fn data_slot(&self, obj: *mut u8, slot: usize) -> Option<*mut RawValue> {
        let l = &self.o.l;
        // SAFETY: as documented; the word is below the object's number of
        // words, inline or in bounds of the overflow buffer.
        unsafe {
            let named = obj.add(l.named);
            if slot >= usize::from(named.add(l.named_len).cast::<u16>().read()) {
                return None;
            }
            if slot < l.inline_slots {
                return Some(named.add(l.named_inline + 8 * slot).cast::<RawValue>());
            }
            let ov = named.add(l.named_overflow).cast::<*mut u8>().read();
            if ov.is_null() {
                return None;
            }
            let (ptr, len) = self.vec::<RawValue>(ov);
            let i = slot - l.inline_slots;
            (i < len).then(|| ptr.add(i))
        }
    }

    /// Level `i` of a site's prototype chain guard (see `ic` in the VM),
    /// after the guards of the receiver and of the levels before it
    /// passed: the site's object for that level if it has the site's
    /// shape. A shape implies the prototype (`docs/design-jsir.md` §15),
    /// so the level is the site's object and only its shape is compared.
    ///
    /// # Safety
    ///
    /// As for [`Raw::kind`].
    unsafe fn proto_step(&self, w: &[std::cell::Cell<u64>; 8], i: usize) -> Option<Obj> {
        // SAFETY: as documented; `obj` checks the handle (a compact
        // level's epoch too).
        unsafe {
            let bits = w[1 + i].get();
            let po = self.obj(bits, true)?;
            let shapes = w[5 + i / 2].get();
            let want = if i.is_multiple_of(2) {
                shapes as u32
            } else {
                (shapes >> 32) as u32
            };
            (self.shape_of(po)? == want).then_some(po)
        }
    }

    /// A site's `ADD` store (see `Vm::ic_store_add`; `chain`) or `DEFINE`
    /// (see `Vm::ic_define`; `!chain`): adds the accumulator as a new data
    /// property of `obj` by the cached shape transition, if the site's
    /// guards hold. A store also checks the site's prototype chain (no
    /// setter, no read-only property: the shapes it recorded, and nothing
    /// after them); a definition ignores the chain but needs an ordinary
    /// object. Returns whether it did.
    ///
    /// # Safety
    ///
    /// As for [`Raw::kind`]; `ctx` is the helper's context block and
    /// `value` the object value whose cell is `obj`.
    unsafe fn add_property(
        &self,
        ctx: *mut Ctx,
        value: *const RawValue,
        ob: Obj,
        w: &[std::cell::Cell<u64>; 8],
        h: u64,
        chain: bool,
    ) -> bool {
        let obj = match ob {
            Obj::Fat(p) => p,
            // SAFETY: as documented.
            Obj::Compact(c) => return unsafe { self.add_compact(ctx, c, w, h, chain) },
        };
        let l = &self.o.l;
        // SAFETY: as documented. The new word is word `named_len` of the
        // object's shaped storage (checked by `shape`): an inline word, or
        // the next element of the overflow buffer, an
        // `Option<Box<Vec<RawValue>>>` borrowed mutably only for the push;
        // no other reference to it exists. The VM call that creates or
        // grows the buffer runs while no reference into the heap is held,
        // and it does not move the cell array (it allocates no cells), so
        // `obj` is still the object's cell afterwards.
        unsafe {
            if self.shape(obj) != Some(ic::head_shape(h))
                || !receiver_ok(self.kind(obj), h)
                || obj.add(l.extensible).read() == 0
            {
                return false;
            }
            if chain {
                // The last level's shape (the receiver's at depth 0)
                // implies that the chain ends there.
                for i in 0..ic::head_depth(h) {
                    if self.proto_step(w, i).is_none() {
                        return false;
                    }
                }
            } else if self.kind(obj) != kind_tags::ORDINARY {
                return false;
            }
            let named = obj.add(l.named);
            // The site's slot is the word after the last one of the shape
            // it guards on.
            let slot = ic::head_slot(h) as usize;
            let len = named.add(l.named_len).cast::<u16>();
            if usize::from(len.read()) != slot || slot >= usize::from(u16::MAX) {
                return false;
            }
            if slot < l.inline_slots {
                // Escaped and through the barrier (`write_barrier`).
                let v = *(*ctx).acc;
                named
                    .add(l.named_inline + 8 * slot)
                    .cast::<RawValue>()
                    .write(v);
            } else {
                type Overflow = Option<Box<Vec<RawValue>>>;
                let full = {
                    let ov = &*named.add(l.named_overflow).cast::<Overflow>();
                    ov.as_ref().is_none_or(|v| v.len() == v.capacity())
                };
                if full {
                    // Create or grow the buffer through the VM's recycled
                    // ones. That changes only the object's overflow buffer,
                    // never the cell array, so `obj` stays valid; no
                    // reference into the heap is live during the call.
                    let Some(r) = (*value).as_object() else {
                        return false;
                    };
                    with_vm_light(ctx, |vm| {
                        vm.jit_reserve_named_slot(r);
                        0
                    });
                }
                // Escaped and through the barrier (`write_barrier`).
                let v = *(*ctx).acc;
                let ov = &mut *named.add(l.named_overflow).cast::<Overflow>();
                match ov {
                    Some(ov) if ov.len() == slot - l.inline_slots && ov.len() < ov.capacity() => {
                        ov.push(v);
                    }
                    _ => return false,
                }
            }
            len.write(slot as u16 + 1);
            named
                .add(l.named_shape)
                .cast::<u32>()
                .write(w[7].get() as u32);
            true
        }
    }

    /// [`Raw::add_property`] of compact cell `c` (stage 4b, see
    /// [`JitLayout`]): the new slot (the site's, the word after the last
    /// one of the shape it guards on) must be below the cell's capacity;
    /// the value goes there, then the new shape into the header. The old
    /// shape has the cached transition, so it is not a stable shape
    /// (`Shapes::mark_stable` refuses shapes with transitions, and a new
    /// transition breaks one): nothing else is due (as `Vm::c_add`, whose
    /// `Shapes::leave` is then a no-op). A compact object is ordinary and
    /// extensible.
    ///
    /// # Safety
    ///
    /// As for [`Raw::add_property`]; the barrier for the accumulator ran.
    unsafe fn add_compact(
        &self,
        ctx: *mut Ctx,
        c: *mut u64,
        w: &[std::cell::Cell<u64>; 8],
        h: u64,
        chain: bool,
    ) -> bool {
        // SAFETY: as documented; `c` is a compact cell of this view, its
        // slot words below the header's capacity.
        unsafe {
            if self.shape_of(Obj::Compact(c)) != Some(ic::head_shape(h)) {
                return false;
            }
            if chain {
                for i in 0..ic::head_depth(h) {
                    if self.proto_step(w, i).is_none() {
                        return false;
                    }
                }
            }
            let slot = ic::head_slot(h) as usize;
            let head = c.read();
            if slot >= (head >> compact_header::CAP_SHIFT) as usize {
                return false;
            }
            c.add(2 + slot).cast::<RawValue>().write(*(*ctx).acc);
            let to = u64::from(w[7].get() as u32);
            c.write((head & !compact_header::SHAPE_MASK) | to);
            true
        }
    }

    /// The dense elements of object `obj`: buffer and length.
    ///
    /// # Safety
    ///
    /// As for [`Raw::kind`].
    unsafe fn dense(&self, obj: *mut u8) -> Option<(*mut RawValue, usize)> {
        let l = &self.o.l;
        // SAFETY: as documented.
        unsafe {
            let e = obj.add(l.elements);
            (e.read() == ELEMENTS_DENSE).then(|| self.vec::<RawValue>(e.add(l.dense)))
        }
    }

    /// An Array's `length`.
    ///
    /// # Safety
    ///
    /// As for [`Raw::kind`], and `obj` must be an Array.
    unsafe fn array_length(&self, obj: *mut u8) -> u32 {
        // SAFETY: as documented.
        unsafe {
            obj.add(self.o.l.kind + self.o.l.array_length)
                .cast::<u32>()
                .read()
        }
    }
}

/// Whether an object of kind tag `k` passes a site's receiver check
/// (`ic::receiver_ok`, except for host objects, which are left to the VM).
fn receiver_ok(k: u8, head: u64) -> bool {
    k < 64
        && kind_tags::PLAIN_MASK & (1 << k) != 0
        && (k != kind_tags::ARRAY || head & FLAG_LENGTH == 0)
}

/// The array index held by `v`, if it is a Number holding one.
fn index_of(v: &RawValue) -> Option<usize> {
    let n = v.as_number()?;
    let i = n as usize;
    (i as f64 == n).then_some(i)
}

/// `GetNamed` fast path through the instruction's site (own data
/// properties, including the polymorphic entries, prototype data
/// properties, missing properties, Array `length`, primitive receivers):
/// returns 1 with the value in the accumulator, or 0 (the VM helper then
/// runs the instruction).
extern "C" fn h_get_named_fast(
    ctx: *mut Ctx,
    obj: *const RawValue,
    site: *const InlineCache,
    layout: *const ObjLayout,
) -> u32 {
    // SAFETY: only called by compiled code, with its context block, a
    // register of the frame, a site of its code block (see `site`) and the
    // backend's checked layout, which outlives compiled code. No
    // reference to the VM exists while compiled code runs; the value is
    // cloned out of the heap before the accumulator is overwritten.
    unsafe {
        let raw = Raw::new(ctx, &*layout);
        let Some(ob) = raw.value_obj(obj) else {
            let recv = *obj;
            if recv.as_object().is_some() {
                return 0;
            }
            // A primitive receiver: the VM's site check, without a lookup
            // and without a JavaScript call.
            let site = self::site(site);
            let hit = with_vm_light(ctx, |vm| i64::from(vm.jit_prim_hit(site, recv)));
            return u32::from(hit == 1);
        };
        let w = &(*site).0;
        let h = w[0].get();
        let k = raw.kind_of(ob);
        let v = match ob {
            Obj::Fat(p) if ic::head_kind(h) == ic::kind::ARRAY_LENGTH && k == kind_tags::ARRAY => {
                RawValue::uint(raw.array_length(p))
            }
            _ => {
                // The head, or a polymorphic own-data entry for the shape.
                let h = match raw.shape_of(ob) {
                    Some(s) if s == ic::head_shape(h) => h,
                    Some(s) => match ic::pic_find(&*site, s) {
                        Some(e) => e,
                        None => return 0,
                    },
                    None => return 0,
                };
                if !receiver_ok(k, h) {
                    return 0;
                }
                let holder = match ic::head_kind(h) {
                    ic::kind::OWN_DATA => ob,
                    ic::kind::MISSING => {
                        // Not on the receiver nor on its `depth` prototypes,
                        // the last of which has no prototype (guards as for
                        // `PROTO_DATA`; the last level's shape implies the
                        // end).
                        for i in 0..ic::head_depth(h) {
                            if raw.proto_step(w, i).is_none() {
                                return 0;
                            }
                        }
                        (*ctx).acc.write(RawValue::Undefined);
                        return 1;
                    }
                    ic::kind::PROTO_DATA => {
                        let mut cur = ob;
                        for i in 0..ic::head_depth(h) {
                            match raw.proto_step(w, i) {
                                Some(p) => cur = p,
                                None => return 0,
                            }
                        }
                        cur
                    }
                    _ => return 0,
                };
                match raw.slot_of(holder, ic::head_slot(h) as usize) {
                    Some(p) => *p,
                    None => return 0,
                }
            }
        };
        (*ctx).acc.write(v);
        1
    }
}

/// `GetNamed` after a miss of [`h_get_named_fast`]: a data property (own,
/// prototype or missing) the megamorphic cache answers for the receiver
/// and the name (`Vm::jit_mega_load`, design-js-perf-plan.md V1). No
/// JavaScript runs and nothing is allocated.
extern "C" fn h_get_named_mega(
    ctx: *mut Ctx,
    obj: *const RawValue,
    site: *const InlineCache,
    name: *const RawValue,
) -> u32 {
    // SAFETY: only called by compiled code, with its context block, a
    // register of the frame, a site of its code block and the address of
    // the name's entry in its constant pool (both live as long as the
    // code).
    unsafe {
        let (recv, name) = (*obj, *name);
        let site = self::site(site);
        let hit = with_vm_light(ctx, |vm| i64::from(vm.jit_mega_load(site, recv, name)));
        u32::from(hit == 1)
    }
}

/// [`h_get_named_mega`] for the shared stubs, which pass the index of the
/// name's constant in the top frame's code ([`Vm::jit_mega_load_name`]).
extern "C" fn h_get_named_mega_name(
    ctx: *mut Ctx,
    obj: *const RawValue,
    site: *const InlineCache,
    name: usize,
) -> u32 {
    // SAFETY: as for `h_get_named_mega`; the name is a constant index of
    // the running code (checked by the VM).
    unsafe {
        let recv = *obj;
        let site = self::site(site);
        let hit = with_vm_light(ctx, |vm| {
            i64::from(vm.jit_mega_load_name(site, recv, name as u32))
        });
        u32::from(hit == 1)
    }
}

/// `GetKeyed` after the inline element paths, without a frame
/// (`Vm::jit_inlined_get_keyed`, as JSIR's inlined keyed loads): a string
/// key's data property the keyed site or the keyed megamorphic cache
/// answers (design-js-perf-plan.md V2), an element (holes and indexes past
/// the elements of an object whose prototypes have none are `undefined`;
/// also for a key string that is an index), an in-bounds typed array
/// element. No JavaScript runs and nothing is allocated.
extern "C" fn h_get_keyed_str(
    ctx: *mut Ctx,
    obj: *const RawValue,
    site: *const oxide_js_bytecode::code::KeyedCache,
    key: *const RawValue,
) -> u32 {
    // SAFETY: only called by compiled code, with its context block, a
    // register of the frame, a keyed site of its code block and the
    // accumulator (read before the helper writes it).
    unsafe {
        let (recv, key) = (*obj, *key);
        let site = &*site;
        let mut out = None;
        with_vm_light(ctx, |vm| {
            out = vm.jit_inlined_get_keyed(Some(site), recv, key);
            0
        });
        match out {
            Some(v) => {
                (*ctx).acc.write(v);
                1
            }
            None => 0,
        }
    }
}

/// `OXJS_IC_VERIFY=1`: checks a hit of compiled code in the keyed
/// megamorphic cache ([`Vm::jit_verify_keyed`]). Returns 1, or 0 with the
/// panic kept for the caller of compiled code.
extern "C" fn h_verify_keyed(
    ctx: *mut Ctx,
    obj: *const RawValue,
    key: *const RawValue,
    v: u64,
    has: u64,
) -> i64 {
    // SAFETY: only called by compiled code, with its context block and two
    // registers of the frame (or the accumulator); the VM is only read.
    unsafe {
        let (recv, key) = (*obj, *key);
        with_vm_light(ctx, |vm| {
            vm.jit_verify_keyed(recv, key, v, has != 0);
            1
        })
    }
}

/// `SetNamed` fast path: an existing own data property, through the
/// site's head or a polymorphic entry, or the addition of a property by
/// a cached shape transition (1 if done).
extern "C" fn h_set_named_fast(
    ctx: *mut Ctx,
    obj: *const RawValue,
    site: *const InlineCache,
    layout: *const ObjLayout,
) -> u32 {
    // SAFETY: as for `h_get_named_fast`; the new value is cloned from the
    // accumulator before the old property value is dropped. The barrier
    // runs before any pointer into the heap is derived.
    unsafe {
        write_barrier(ctx, &*layout, obj);
        let raw = Raw::new(ctx, &*layout);
        let Some(ob) = raw.value_obj(obj) else {
            return 0;
        };
        let w = &(*site).0;
        let h = w[0].get();
        if ic::head_kind(h) == ic::kind::ADD {
            return u32::from(raw.add_property(ctx, obj, ob, w, h, true));
        }
        let h = match raw.shape_of(ob) {
            Some(s) if s == ic::head_shape(h) => h,
            Some(s) => match ic::pic_find(&*site, s) {
                Some(e) => e,
                None => return 0,
            },
            None => return 0,
        };
        if ic::head_kind(h) != ic::kind::OWN_DATA || !receiver_ok(raw.kind_of(ob), h) {
            return 0;
        }
        match raw.slot_of(ob, ic::head_slot(h) as usize) {
            Some(p) => {
                // Escaped and through the barrier (`write_barrier`).
                *p = *(*ctx).acc;
                1
            }
            None => 0,
        }
    }
}

/// `DefineNamed` fast path (object literals, class fields): a hit of the
/// site's cached transition adds the accumulator as the new property
/// (1 if done; 0: the VM runs the instruction).
extern "C" fn h_define_named_fast(
    ctx: *mut Ctx,
    obj: *const RawValue,
    site: *const InlineCache,
    layout: *const ObjLayout,
) -> u32 {
    // SAFETY: as for `h_set_named_fast`: the barrier runs before any
    // pointer into the heap is derived, and `add_property` writes only the
    // object's own shaped storage.
    unsafe {
        write_barrier(ctx, &*layout, obj);
        let raw = Raw::new(ctx, &*layout);
        let Some(ob) = raw.value_obj(obj) else {
            return 0;
        };
        let w = &(*site).0;
        let h = w[0].get();
        if ic::head_kind(h) != ic::kind::DEFINE {
            return 0;
        }
        u32::from(raw.add_property(ctx, obj, ob, w, h, false))
    }
}

/// `LdaGlobal` fast path: a hit of the instruction's site (1 if done).
/// Panics are not expected here; one is recorded and reported as a miss,
/// and compiled code then leaves through the VM helper's exit.
extern "C" fn h_lda_global_fast(
    ctx: *mut Ctx,
    site: *const InlineCache,
    _unused: *const Value,
    _layout: *const ObjLayout,
) -> u32 {
    // SAFETY: only called by compiled code, with its context block and a
    // site of its code block (see `site`).
    unsafe {
        let site = self::site(site);
        u32::from(with_vm_light(ctx, |vm| i64::from(vm.jit_lda_global_hit(site))) == 1)
    }
}

/// A binary operator instruction at `pc` on primitive operands
/// ([`Vm::jit_binary_prim`]; 1 if done).
extern "C" fn h_binary_fast(
    ctx: *mut Ctx,
    pc: usize,
    _unused: *const Value,
    _layout: *const ObjLayout,
) -> u32 {
    // SAFETY: only called by compiled code, with its context block; the VM
    // call runs no JavaScript and does not resize the stacks.
    unsafe { u32::from(with_vm_light(ctx, |vm| i64::from(vm.jit_binary_prim(pc as u32))) == 1) }
}

/// `StaGlobal` fast path (see [`h_lda_global_fast`]).
extern "C" fn h_sta_global_fast(
    ctx: *mut Ctx,
    site: *const InlineCache,
    _unused: *const Value,
    _layout: *const ObjLayout,
) -> u32 {
    // SAFETY: as for `h_lda_global_fast`.
    unsafe {
        let site = self::site(site);
        u32::from(with_vm_light(ctx, |vm| i64::from(vm.jit_sta_global_hit(site))) == 1)
    }
}

/// `SetKeyed` fast path: overwrites an existing dense element below
/// `length` of an extensible Array (1 if done).
extern "C" fn h_set_keyed_fast(
    ctx: *mut Ctx,
    obj: *const RawValue,
    key: *const RawValue,
    layout: *const ObjLayout,
) -> u32 {
    // SAFETY: as for `h_set_named_fast`.
    unsafe {
        write_barrier(ctx, &*layout, obj);
        let raw = Raw::new(ctx, &*layout);
        let Some(ob) = raw.value_object(obj) else {
            return 0;
        };
        if raw.kind(ob) != kind_tags::ARRAY || ob.add(raw.o.l.extensible).read() == 0 {
            return 0;
        }
        let Some(i) = index_of(&*key) else {
            return 0;
        };
        if i >= raw.array_length(ob) as usize {
            return 0;
        }
        let Some((ptr, len)) = raw.dense(ob) else {
            return 0;
        };
        if i >= len || matches!(*ptr.add(i), RawValue::Empty) {
            return 0;
        }
        // Escaped and through the barrier (`write_barrier`).
        *ptr.add(i) = *(*ctx).acc;
        1
    }
}

/// `SetKeyed` after the element paths, without a frame
/// (`Vm::jit_inlined_set_keyed`, as JSIR's inlined keyed stores): a string
/// key's own data property or cached transition the megamorphic cache's
/// store entries answer, an Array element (present, a hole below the
/// length, an append); 1 if done. No JavaScript runs and nothing collects.
extern "C" fn h_set_keyed_str(
    ctx: *mut Ctx,
    obj: *const RawValue,
    key: *const RawValue,
    _layout: *const ObjLayout,
) -> u32 {
    // SAFETY: only called by compiled code, with its context block and two
    // registers of the frame; the accumulator holds the value. The VM
    // stores through its own write barrier.
    unsafe {
        let (recv, key, v) = (*obj, *key, *(*ctx).acc);
        let hit = with_vm_light(ctx, |vm| i64::from(vm.jit_inlined_set_keyed(recv, key, v)));
        u32::from(hit == 1)
    }
}

/// Runs the start-up probe function (see `exec_memory_works`): compiled
/// code `() -> i64` returning 42.
pub(crate) fn run_probe(code: *const u8) -> i64 {
    // SAFETY: `code` is the finalized entry of a function the caller just
    // compiled with exactly this signature in the host's default calling
    // convention (`extern "C"`); its module is alive during the call.
    let f = unsafe { std::mem::transmute::<*const u8, extern "C" fn() -> i64>(code) };
    f()
}

/// Executable memory counters of one JIT (`OXJS_JIT_STATS`), shared
/// between its module's memory provider and the backend.
#[derive(Default)]
pub(crate) struct CodeMemStats {
    /// Allocations (one per installed function) and bytes requested.
    pub(crate) allocs: std::sync::atomic::AtomicU64,
    pub(crate) bytes: std::sync::atomic::AtomicU64,
    /// Operating-system mappings made and their committed bytes.
    pub(crate) mappings: std::sync::atomic::AtomicU64,
    pub(crate) mapped: std::sync::atomic::AtomicU64,
    /// Address space those mappings take (on Windows a mapping starts at a
    /// 64 KiB boundary).
    pub(crate) reserved: std::sync::atomic::AtomicU64,
    /// Protection changes and `finalize` calls.
    pub(crate) protects: std::sync::atomic::AtomicU64,
    pub(crate) finalizes: std::sync::atomic::AtomicU64,
    /// Code freed (count, bytes) and chunk bytes unmapped (arena only).
    pub(crate) frees: std::sync::atomic::AtomicU64,
    pub(crate) freed: std::sync::atomic::AtomicU64,
    pub(crate) unmapped: std::sync::atomic::AtomicU64,
}

impl CodeMemStats {
    fn add(c: &std::sync::atomic::AtomicU64, n: u64) {
        c.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    }

    fn get(c: &std::sync::atomic::AtomicU64) -> u64 {
        c.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// One line for the statistics.
    pub(crate) fn summary(&self) -> String {
        let bytes = Self::get(&self.bytes);
        let mapped = Self::get(&self.mapped);
        format!(
            "{} allocations, {} bytes requested, {} mappings, {} bytes mapped ({:.1}% not requested), {} bytes of address space, {} protection changes, {} finalizes, {} frees ({} bytes), {} bytes unmapped",
            Self::get(&self.allocs),
            bytes,
            Self::get(&self.mappings),
            mapped,
            100.0 * mapped.saturating_sub(bytes) as f64 / mapped.max(1) as f64,
            Self::get(&self.reserved),
            Self::get(&self.protects),
            Self::get(&self.finalizes),
            Self::get(&self.frees),
            Self::get(&self.freed),
            Self::get(&self.unmapped),
        )
    }
}

/// The page size assumed by the counters (4 KiB on the supported hosts).
const PAGE: usize = 4096;

/// Address-space granularity of a mapping.
const MAP_GRANULE: usize = if cfg!(windows) { 64 << 10 } else { PAGE };

fn round_up(n: usize, to: usize) -> usize {
    n.div_ceil(to) * to
}

/// `cranelift_jit`'s own provider with counters: it maps a new page-rounded
/// region for an allocation that does not fit the current one, and every
/// `finalize` closes the current region (`memory/system.rs`), so the
/// counters model exactly that.
struct CountingMemory {
    inner: cranelift_jit::SystemMemoryProvider,
    /// Position in and length of the current executable region.
    pos: usize,
    len: usize,
    stats: std::sync::Arc<CodeMemStats>,
}

impl cranelift_jit::JITMemoryProvider for CountingMemory {
    fn allocate(
        &mut self,
        size: usize,
        align: u64,
        kind: cranelift_jit::JITMemoryKind,
    ) -> std::io::Result<*mut u8> {
        if matches!(kind, cranelift_jit::JITMemoryKind::Executable) {
            let st = &self.stats;
            CodeMemStats::add(&st.allocs, 1);
            CodeMemStats::add(&st.bytes, size as u64);
            let at = round_up(self.pos, usize::try_from(align).unwrap_or(1).max(1));
            if at + size <= self.len {
                self.pos = at + size;
            } else {
                let m = round_up(size.max(1), PAGE);
                CodeMemStats::add(&st.mappings, 1);
                CodeMemStats::add(&st.mapped, m as u64);
                CodeMemStats::add(&st.reserved, round_up(m, MAP_GRANULE) as u64);
                (self.pos, self.len) = (size, m);
            }
        }
        self.inner.allocate(size, align, kind)
    }

    unsafe fn free_memory(&mut self) {
        // SAFETY: forwarded from the caller (the module's owner).
        unsafe { self.inner.free_memory() }
    }

    fn finalize(
        &mut self,
        branch_protection: cranelift_jit::BranchProtection,
    ) -> cranelift_module::ModuleResult<()> {
        CodeMemStats::add(&self.stats.finalizes, 1);
        if self.len > 0 {
            // One protection change per region made since the last one
            // (counted as one: regions are mapped one per allocation that
            // did not fit, almost always one per finalize).
            CodeMemStats::add(&self.stats.protects, 1);
        }
        (self.pos, self.len) = (0, 0);
        self.inner.finalize(branch_protection)
    }
}

/// `OXJS_JIT_ARENA=0`: `cranelift_jit`'s own provider (one mapping per
/// installation) instead of the [`Arena`].
fn arena_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("OXJS_JIT_ARENA").map_or(true, |v| v.trim() != "0"))
}

/// `OXJS_JIT_CODE_LIMIT=<MiB>`: executable memory one JIT may map (default
/// 1 GiB); past it installations fail and the functions stay interpreted.
fn code_limit() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("OXJS_JIT_CODE_LIMIT")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map_or(1 << 30, |m| m << 20)
    })
}

/// The executable memory provider of a JIT's module, and the handle the
/// backend frees code through (`None` with `OXJS_JIT_ARENA=0`).
pub(crate) fn code_memory(
    stats: std::sync::Arc<CodeMemStats>,
) -> (
    Box<dyn cranelift_jit::JITMemoryProvider + Send>,
    Option<ArenaHandle>,
) {
    if arena_enabled() {
        let state = std::sync::Arc::new(std::sync::Mutex::new(ArenaState {
            chunks: Vec::new(),
            live: std::collections::HashMap::new(),
            dirty: Vec::new(),
            mapped: 0,
            limit: code_limit(),
            stats,
        }));
        let handle = ArenaHandle(state.clone());
        let arena = Arena {
            state,
            data: cranelift_jit::SystemMemoryProvider::new(),
        };
        return (Box::new(arena), Some(handle));
    }
    let m = CountingMemory {
        inner: cranelift_jit::SystemMemoryProvider::new(),
        pos: 0,
        len: 0,
        stats,
    };
    (Box::new(m), None)
}

/// Executable memory of one JIT (design-template-baseline.md §5.5, owner's
/// answer Q7): chunks mapped read-write, functions packed into them by a
/// bump pointer and a free list, the pages written since the last
/// `finalize` switched to read-execute there (W^X: no page is ever
/// writable and executable at once, and there is one view of the memory).
///
/// A page that already holds code becomes writable again while a later
/// function is copied next to it. That is sound because a JIT's code runs
/// only on its VM's thread, installations happen on that thread between
/// instructions (in `Inner::compile` and `Inner::poll`, never while
/// compiled code executes: suspended frames resume only after the
/// installation returned), and every path that allocates ends with
/// `finalize` before control returns to compiled code (`Inner` calls
/// `finalize_definitions` also after a failed definition, and
/// [`ArenaHandle::seal`] covers the rest).
///
/// Freed code (optimized code that was replaced, see `Inner::sweep`) goes
/// back to the chunk's free list (adjacent blocks coalesce); a chunk with
/// no live code left is unmapped.
struct Arena {
    state: std::sync::Arc<std::sync::Mutex<ArenaState>>,
    /// Non-executable data (the backend defines none).
    data: cranelift_jit::SystemMemoryProvider,
}

/// The backend's handle on its [`Arena`].
pub(crate) struct ArenaHandle(std::sync::Arc<std::sync::Mutex<ArenaState>>);

struct Chunk {
    mem: region::Allocation,
    /// Bump offset: bytes from here on were never allocated.
    top: usize,
    /// Pages below this offset may be read-execute; above, read-write.
    rx_top: usize,
    /// Free blocks below `top`: offset -> length.
    free: std::collections::BTreeMap<usize, usize>,
    /// Live bytes.
    used: usize,
}

struct ArenaState {
    chunks: Vec<Chunk>,
    /// Live allocations: address -> (chunk base, size).
    live: std::collections::HashMap<usize, (usize, usize)>,
    /// Page-aligned ranges written since the last `finalize`.
    /// (chunk base, address, length); ranges of different chunks are
    /// never merged (one protection call may not span two mappings: on
    /// Windows two adjacent `VirtualAlloc` regions are separate).
    dirty: Vec<(usize, usize, usize)>,
    /// Bytes mapped and the limit.
    mapped: usize,
    limit: usize,
    stats: std::sync::Arc<CodeMemStats>,
}

// SAFETY: the raw addresses in the state are owned by its allocations,
// which are only reached through the mutex.
#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Send for ArenaState {}

/// Size of the first chunk; later ones double up to [`CHUNK_MAX`].
const CHUNK_MIN: usize = 64 << 10;
const CHUNK_MAX: usize = 1 << 20;

fn align_up(n: usize, a: usize) -> usize {
    (n + a - 1) & !(a - 1)
}

impl Chunk {
    fn base(&self) -> usize {
        self.mem.as_ptr::<u8>() as usize
    }

    /// First fit in the free list, else the bump region: the offset.
    fn fit(&mut self, size: usize, align: usize) -> Option<usize> {
        let mut found = None;
        for (&off, &len) in &self.free {
            let at = align_up(self.base() + off, align) - self.base();
            if at + size <= off + len {
                found = Some((off, len, at));
                break;
            }
        }
        if let Some((off, len, at)) = found {
            self.free.remove(&off);
            if at > off {
                self.free.insert(off, at - off);
            }
            if at + size < off + len {
                self.free.insert(at + size, off + len - (at + size));
            }
            return Some(at);
        }
        let at = align_up(self.base() + self.top, align) - self.base();
        if at + size > self.mem.len() {
            return None;
        }
        if at > self.top {
            self.free.insert(self.top, at - self.top);
        }
        self.top = at + size;
        Some(at)
    }

    /// Returns block `[off, off + size)` to the free list, coalescing.
    fn release(&mut self, off: usize, size: usize) {
        let (mut off, mut size) = (off, size);
        if let Some((&p, &plen)) = self.free.range(..off).next_back()
            && p + plen == off
        {
            self.free.remove(&p);
            off = p;
            size += plen;
        }
        if let Some(&nlen) = self.free.get(&(off + size)) {
            self.free.remove(&(off + size));
            size += nlen;
        }
        if off + size == self.top {
            self.top = off;
        } else {
            self.free.insert(off, size);
        }
    }
}

impl ArenaState {
    fn allocate(&mut self, size: usize, align: usize) -> std::io::Result<*mut u8> {
        let size = size.max(1);
        let align = align.max(16);
        let found = self
            .chunks
            .iter_mut()
            .rev()
            .find_map(|c| c.fit(size, align).map(|off| (c.base(), off)));
        let (base, off) = match found {
            Some(f) => f,
            None => {
                let next = self
                    .chunks
                    .last()
                    .map_or(CHUNK_MIN, |c| (c.mem.len() * 2).min(CHUNK_MAX));
                let len = align_up(next.max(size + align), CHUNK_MIN);
                if self.mapped + len > self.limit {
                    return Err(std::io::Error::other("JIT code memory limit reached"));
                }
                let mem = region::alloc(len, region::Protection::READ_WRITE)
                    .map_err(std::io::Error::other)?;
                self.mapped += len;
                if oxide_js_vm::evlog::enabled() {
                    oxide_js_vm::evlog::event(
                        "code_map",
                        format_args!(
                            "bytes={len}\tmapped={}\tchunks={}",
                            self.mapped,
                            self.chunks.len() + 1
                        ),
                    );
                }
                CodeMemStats::add(&self.stats.mappings, 1);
                CodeMemStats::add(&self.stats.mapped, len as u64);
                CodeMemStats::add(&self.stats.reserved, round_up(len, MAP_GRANULE) as u64);
                let mut c = Chunk {
                    mem,
                    top: 0,
                    rx_top: 0,
                    free: std::collections::BTreeMap::new(),
                    used: 0,
                };
                let off = c
                    .fit(size, align)
                    .ok_or_else(|| std::io::Error::other("chunk"))?;
                let base = c.base();
                self.chunks.push(c);
                (base, off)
            }
        };
        let c = self
            .chunks
            .iter_mut()
            .find(|c| c.base() == base)
            .ok_or_else(|| std::io::Error::other("chunk"))?;
        c.used += size;
        // Pages of this block that may hold finalized code become writable
        // until the next `finalize` (see `Arena`).
        let lo = off / PAGE * PAGE;
        let hi = align_up(off + size, PAGE).min(c.mem.len());
        if lo < c.rx_top {
            let end = hi.min(c.rx_top);
            // SAFETY: the range lies in this chunk's mapping, and no code of
            // it runs until `finalize` makes it executable again (see
            // `Arena`).
            unsafe {
                region::protect(
                    (base + lo) as *const u8,
                    end - lo,
                    region::Protection::READ_WRITE,
                )
                .map_err(std::io::Error::other)?;
            }
            CodeMemStats::add(&self.stats.protects, 1);
        }
        c.rx_top = c.rx_top.max(hi);
        self.dirty.push((base, base + lo, hi - lo));
        let ptr = base + off;
        self.live.insert(ptr, (base, size));
        CodeMemStats::add(&self.stats.allocs, 1);
        CodeMemStats::add(&self.stats.bytes, size as u64);
        Ok(ptr as *mut u8)
    }

    /// Makes everything written since the last call executable.
    fn finalize(&mut self) -> std::io::Result<()> {
        let logged = oxide_js_vm::evlog::enabled().then(std::time::Instant::now);
        let r = self.finalize_dirty();
        if let Some(start) = logged {
            oxide_js_vm::evlog::event(
                "code_finalize",
                format_args!(
                    "ms={:.3}\tmapped={}",
                    oxide_js_vm::evlog::ms(start.elapsed()),
                    self.mapped
                ),
            );
        }
        r
    }

    /// See [`Self::finalize`].
    fn finalize_dirty(&mut self) -> std::io::Result<()> {
        CodeMemStats::add(&self.stats.finalizes, 1);
        let mut dirty = std::mem::take(&mut self.dirty);
        dirty.sort_unstable();
        // Merge overlapping and adjacent ranges of one chunk: one call each.
        let mut merged: Vec<(usize, usize, usize)> = Vec::new();
        for (c, a, len) in dirty {
            match merged.last_mut() {
                Some((mc, b, blen)) if *mc == c && a <= *b + *blen => {
                    *blen = (*blen).max(a + len - *b);
                }
                _ => merged.push((c, a, len)),
            }
        }
        let mut err = None;
        for (c, a, len) in merged {
            // SAFETY: `a..a + len` lies in the mapping of chunk `c` (dirty
            // ranges are clipped to their chunk and chunks are only unmapped
            // when no code in them is live or dirty); the cache is cleared
            // before the code becomes executable.
            let r = unsafe {
                wasmtime_internal_jit_icache_coherence::clear_cache(
                    a as *const std::ffi::c_void,
                    len,
                )
                .map_err(|e| std::io::Error::other(e.to_string()))
                .and_then(|()| {
                    region::protect(a as *const u8, len, region::Protection::READ_EXECUTE)
                        .map_err(std::io::Error::other)
                })
            };
            match r {
                Ok(()) => CodeMemStats::add(&self.stats.protects, 1),
                Err(e) => {
                    // Kept for `ArenaHandle::seal` to retry: a page left
                    // writable may hold code that runs.
                    self.dirty.push((c, a, len));
                    err = Some(e);
                }
            }
        }
        if let Some(e) = err {
            return Err(e);
        }
        wasmtime_internal_jit_icache_coherence::pipeline_flush_mt()
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(())
    }

    /// Frees the allocation at `ptr` (see [`ArenaHandle::release`]).
    fn release(&mut self, ptr: usize) -> bool {
        let Some((base, size)) = self.live.remove(&ptr) else {
            return false;
        };
        let Some(i) = self.chunks.iter().position(|c| c.base() == base) else {
            return false;
        };
        CodeMemStats::add(&self.stats.frees, 1);
        CodeMemStats::add(&self.stats.freed, size as u64);
        let c = &mut self.chunks[i];
        c.release(ptr - base, size);
        c.used -= size;
        // An empty chunk that is not the newest is unmapped (dropping the
        // allocation); its pages are not in `dirty` (nothing live in it).
        let in_dirty = self.dirty.iter().any(|&(cb, _, _)| cb == base);
        if c.used == 0 && i + 1 != self.chunks.len() && !in_dirty {
            let c = self.chunks.remove(i);
            self.mapped -= c.mem.len();
            CodeMemStats::add(&self.stats.unmapped, c.mem.len() as u64);
        }
        true
    }
}

impl ArenaHandle {
    /// Frees the code at `ptr` (an address `get_finalized_function`
    /// returned). The caller guarantees that no frame runs that code and
    /// that nothing will jump to it again; the memory is reused by later
    /// installations.
    pub(crate) fn release(&self, ptr: *const u8) -> bool {
        self.0.lock().is_ok_and(|mut s| s.release(ptr as usize))
    }

    /// Makes pending writes executable (after a failed installation that
    /// skipped `finalize_definitions`).
    pub(crate) fn seal(&self) {
        if let Ok(mut s) = self.0.lock()
            && !s.dirty.is_empty()
        {
            let _ = s.finalize();
        }
    }

    /// Free-list bytes, the largest free block (fragmentation) and the
    /// bytes of the pages ever written (what the arena's mappings cost in
    /// physical memory; the rest of a chunk is committed but untouched).
    pub(crate) fn fragmentation(&self) -> (usize, usize, usize) {
        self.0.lock().map_or((0, 0, 0), |s| {
            let mut total = 0;
            let mut max = 0;
            let mut touched = 0;
            for c in &s.chunks {
                touched += c.rx_top;
                for &len in c.free.values() {
                    total += len;
                    max = max.max(len);
                }
            }
            (total, max, touched)
        })
    }
}

impl cranelift_jit::JITMemoryProvider for Arena {
    fn allocate(
        &mut self,
        size: usize,
        align: u64,
        kind: cranelift_jit::JITMemoryKind,
    ) -> std::io::Result<*mut u8> {
        match kind {
            cranelift_jit::JITMemoryKind::Executable => {
                let align = usize::try_from(align).unwrap_or(16);
                self.state
                    .lock()
                    .map_err(|_| std::io::Error::other("poisoned"))?
                    .allocate(size, align)
            }
            k => self.data.allocate(size, align, k),
        }
    }

    unsafe fn free_memory(&mut self) {
        if let Ok(mut s) = self.state.lock() {
            s.live.clear();
            s.dirty.clear();
            // Dropping the allocations unmaps them.
            s.chunks.clear();
            s.mapped = 0;
        }
        // SAFETY: forwarded from the caller (the module's owner).
        unsafe { self.data.free_memory() }
    }

    fn finalize(
        &mut self,
        branch_protection: cranelift_jit::BranchProtection,
    ) -> cranelift_module::ModuleResult<()> {
        // Branch target identification (arm64) is not applied: the backend
        // does not enable it (its ISA flags leave `use_bti` off).
        let _ = branch_protection;
        self.state
            .lock()
            .map_err(|_| std::io::Error::other("poisoned"))
            .and_then(|mut s| s.finalize())
            .map_err(|e| cranelift_module::ModuleError::Backend(e.into()))?;
        self.data.finalize(branch_protection)
    }
}

/// Releases the executable memory of a module.
pub(crate) fn free(module: cranelift_jit::JITModule) {
    // SAFETY: called when the backend is dropped: no compiled code is
    // running (running it borrows the backend) and no function pointer of
    // the module is used afterwards (they are owned by the backend).
    unsafe { module.free_memory() };
}

/// The GC write barrier for JSIR's in-place store (`StoreField`) of the
/// value at `val` into the object referenced by the value at `obj` (see
/// [`write_barrier`]); compiled code then stores the word. Not a safepoint.
extern "C" fn h_field_barrier(ctx: *mut Ctx, obj: *const RawValue, val: *const RawValue) {
    // SAFETY: only called by JSIR code, with its context block and two
    // valid values in its scratch slot; the layout is the checked one of
    // the context's VM; no heap pointer is held across the call.
    unsafe {
        let Some(o) = (*(*ctx).jit).layout() else {
            return;
        };
        write_barrier_of(ctx, &o, obj, *val);
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod arena_tests {
    use super::*;

    fn state() -> ArenaState {
        ArenaState {
            chunks: Vec::new(),
            live: std::collections::HashMap::new(),
            dirty: Vec::new(),
            mapped: 0,
            limit: 64 << 20,
            stats: std::sync::Arc::new(CodeMemStats::default()),
        }
    }

    /// Writes `mov eax, v; ret` at a fresh allocation and returns it.
    fn put(a: &mut ArenaState, v: u32, size: usize) -> *mut u8 {
        let p = a.allocate(size, 16).expect("allocate");
        let mut code = vec![0xB8];
        code.extend_from_slice(&v.to_le_bytes());
        code.push(0xC3);
        // SAFETY: `p` is a fresh writable allocation of at least 6 bytes.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), p, code.len()) };
        p
    }

    #[test]
    fn packs_frees_and_reuses_executable_memory() {
        let mut a = state();
        let p1 = put(&mut a, 1, 100);
        let p2 = put(&mut a, 2, 100);
        assert_eq!(p2 as usize - p1 as usize, 112, "packed after alignment");
        a.finalize().expect("finalize");
        assert_eq!(run_probe(p1), 1);
        assert_eq!(run_probe(p2), 2);
        // The first block is freed and reused on an executable page: the
        // page is writable while the new code is copied, executable after.
        assert!(a.release(p1 as usize));
        let p3 = put(&mut a, 3, 64);
        assert_eq!(p3, p1, "first fit reuses the freed block");
        a.finalize().expect("finalize");
        assert_eq!(run_probe(p3), 3);
        assert_eq!(run_probe(p2), 2);
        // Coalescing: freeing everything returns the chunk to empty.
        assert!(a.release(p3 as usize));
        assert!(a.release(p2 as usize));
        assert!(!a.release(p2 as usize), "double free is refused");
        assert_eq!(a.chunks.len(), 1);
        assert_eq!(a.chunks[0].top, 0);
        assert!(a.chunks[0].free.is_empty());
        assert_eq!(a.chunks[0].used, 0);
    }

    #[test]
    fn grows_by_chunks_and_unmaps_empty_ones() {
        let mut a = state();
        let big = put(&mut a, 7, CHUNK_MIN - 64);
        let next = put(&mut a, 8, 4096);
        a.finalize().expect("finalize");
        assert_eq!(a.chunks.len(), 2);
        assert_eq!(run_probe(big), 7);
        assert_eq!(run_probe(next), 8);
        assert!(a.release(big as usize));
        assert_eq!(a.chunks.len(), 1, "the empty older chunk is unmapped");
        assert_eq!(run_probe(next), 8);
        // A request larger than a chunk gets a chunk of its own.
        let huge = put(&mut a, 9, 3 * CHUNK_MAX);
        a.finalize().expect("finalize");
        assert_eq!(run_probe(huge), 9);
        // The limit.
        a.limit = a.mapped;
        assert!(a.allocate(4 * CHUNK_MAX, 16).is_err());
    }
}
