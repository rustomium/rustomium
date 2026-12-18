//! The runtime side of compiled WebAssembly: the per-instance context
//! block compiled code works on, the entry, and the helpers compiled code
//! calls.
//!
//! This module and `guard` (guard-page memories and their fault handler)
//! hold the `unsafe` code of the WebAssembly tier. Its invariants:
//!
//! * Compiled code is entered only through [`Instance::call`], which points
//!   the instance's context block at the `&mut Vm` and the instance it was
//!   given for the duration of the call (saving and restoring the previous
//!   values: calls nest through JS). Helpers re-borrow the VM from that
//!   pointer for one runtime call each, so at most one `&mut Vm` is live at
//!   a time.
//! * `mem_base` / `mem_len` describe the bytes of memory 0 (in its
//!   `ArrayBuffer`): [`Instance::call`] sets them, and every helper that
//!   may run other code (which may grow or move the memory) sets them again
//!   before returning; compiled code reloads them after every helper and
//!   call, and checks every access against `mem_len` (except for guarded
//!   memories, see `guard`).
//! * `poll` points at a byte that is non-zero when compiled code must call
//!   [`h_poll`] at its next loop back-edge or function entry: the VM's
//!   interrupt flag (set by the watchdog, the profiler, `Halt` requests),
//!   or `poll_always` while the VM counts steps (see [`Instance::call`]).
//! * The `globals` and `globals_hi` arrays hold pointers to the value cells
//!   (low and high halves) of the instance's globals, which the instance
//!   keeps alive.
//! * `tab0_base` / `tab0_len` describe the elements of table 0, set like
//!   `mem_base` / `mem_len` (by [`Instance::call`] and after every helper:
//!   only code that runs inside a helper or a call out changes a table).
//!   `icache` points at the instance's [`IndirectCache`], which only
//!   [`h_call_indirect`] writes.
//! * The entries of `funcs` are null or the finalized code of the module,
//!   which the compiled module keeps alive as long as any instance of it
//!   exists. Lazy code (see `lazy`) sets entries on the VM's thread
//!   while compiled code of the module is suspended (in a helper or below
//!   a call out), never while it runs.
//! * Panics never unwind through compiled frames: helpers catch them and
//!   [`Instance::call`] resumes them once compiled code has returned.

#![allow(unsafe_code)]

use std::any::Any;
use std::cell::{Cell, UnsafeCell};
use std::mem::offset_of;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::ptr::null_mut;
use std::rc::Rc;

use oxide_js_vm::Vm;
use oxide_js_wasm::runtime::{
    Exit, FUEL, FuncKind, InstanceRt, Trap, call_func, func_from_ref, memory_init, memory_ptr,
    run_interpreted, safepoint, table_init,
};

use super::{CompiledWasm, guard};

/// Most result slots a compiled function returns through the context.
pub(crate) const MAX_RET: usize = 64;

/// `trap` value: an exception or halt is in `exit`.
pub(crate) const TRAP_EXIT: u64 = 100;
/// `trap` value: a helper panicked.
pub(crate) const TRAP_PANIC: u64 = 101;

/// The context block of an instance (the first parameter of compiled
/// functions).
#[repr(C)]
pub(crate) struct WasmCtx {
    mem_base: *mut u8,
    mem_len: u64,
    fuel: i64,
    poll: *const u8,
    /// 0, a [`Trap`] code, [`TRAP_EXIT`] or [`TRAP_PANIC`].
    trap: u64,
    stack_limit: u64,
    funcs: *const *const u8,
    globals: *const *mut u64,
    /// The high halves of the globals (`v128`).
    globals_hi: *const *mut u64,
    ret: [u64; MAX_RET],
    /// The function a direct call of lazy code calls (stored by the
    /// caller for the lazy thunk, see `codegen::lazy_thunk`).
    callee: u32,
    /// The elements of table 0 (see the module docs).
    tab0_base: *const u64,
    tab0_len: u64,
    /// The dispatch cache of `call_indirect` ([`IndirectCache`]).
    icache: *const Cell<u64>,
    // ---- not read by compiled code
    vm: *mut Vm,
    inst: *const Rc<InstanceRt>,
    exit: Option<Exit>,
    panic: Option<Box<dyn Any + Send>>,
    root_mark: usize,
    /// The `MemoryInst::epoch` of memory 0 that `mem_base` / `mem_len`
    /// were read in (`u64::MAX`: none yet).
    mem_epoch: u64,
    /// Always 1: what `poll` points at while the VM counts steps.
    poll_always: u8,
}

/// Field offsets for the code generator.
pub(crate) const OFF_MEM_BASE: i32 = offset_of!(WasmCtx, mem_base) as i32;
pub(crate) const OFF_MEM_LEN: i32 = offset_of!(WasmCtx, mem_len) as i32;
pub(crate) const OFF_FUEL: i32 = offset_of!(WasmCtx, fuel) as i32;
pub(crate) const OFF_POLL: i32 = offset_of!(WasmCtx, poll) as i32;
pub(crate) const OFF_TRAP: i32 = offset_of!(WasmCtx, trap) as i32;
pub(crate) const OFF_STACK_LIMIT: i32 = offset_of!(WasmCtx, stack_limit) as i32;
pub(crate) const OFF_FUNCS: i32 = offset_of!(WasmCtx, funcs) as i32;
pub(crate) const OFF_GLOBALS: i32 = offset_of!(WasmCtx, globals) as i32;
pub(crate) const OFF_GLOBALS_HI: i32 = offset_of!(WasmCtx, globals_hi) as i32;
pub(crate) const OFF_RET: i32 = offset_of!(WasmCtx, ret) as i32;
pub(crate) const OFF_CALLEE: i32 = offset_of!(WasmCtx, callee) as i32;
pub(crate) const OFF_TAB0_BASE: i32 = offset_of!(WasmCtx, tab0_base) as i32;
pub(crate) const OFF_TAB0_LEN: i32 = offset_of!(WasmCtx, tab0_len) as i32;
pub(crate) const OFF_ICACHE: i32 = offset_of!(WasmCtx, icache) as i32;

/// Entries of an [`IndirectCache`] (a power of two).
pub(crate) const ICACHE_ENTRIES: usize = 256;

/// The `call_indirect` dispatch cache of an instance: [`ICACHE_ENTRIES`]
/// entries of two words, indexed by the low bits of a table element (a
/// function reference): the reference, and `type << 32 | function index`
/// of a compiled function of this instance whose type matches module type
/// `type` (the expected type of a `call_indirect`). Compiled code calls
/// such a function directly when the element it loaded and the site's type
/// equal an entry's (`codegen::Tx::indirect_fast`); [`h_call_indirect`]
/// fills it. A cached reference is the instance's own Exported Function
/// object of that function (`InstanceRt::func_ref`), which lives as long
/// as the instance, and a handle never names another object (its
/// generation never wraps): equal references are the same function.
/// Empty entries hold reference 0 (null) with type `u32::MAX`, which no
/// module type index equals: a null element never matches.
type IndirectCache = Box<[Cell<u64>]>;

/// Addresses of the helpers, embedded in compiled code.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Helpers {
    /// [`h_call`]: `(ctx, func, buf) -> status`.
    pub(crate) call: i64,
    /// [`h_call_indirect`]: `(ctx, table, type, index, buf) -> status`.
    pub(crate) call_indirect: i64,
    /// [`h_fuel`]: `(ctx) -> status`.
    pub(crate) fuel: i64,
    /// [`h_poll`]: `(ctx) -> status`.
    pub(crate) poll: i64,
    /// [`h_memory_grow`]: `(ctx, delta: i64) -> old pages or -1 (i64)`.
    pub(crate) memory_grow: i64,
    /// [`h_memory_fill`]: `(ctx, d: i64, v: i32, n: i64) -> status`.
    pub(crate) memory_fill: i64,
    /// [`h_memory_copy`]: `(ctx, d: i64, s: i64, n: i64) -> status`.
    pub(crate) memory_copy: i64,
    /// [`h_memory_init`]: `(ctx, seg, d: i64, s, n) -> status`.
    pub(crate) memory_init: i64,
    /// [`h_data_drop`], [`h_elem_drop`]: `(ctx, seg)`.
    pub(crate) data_drop: i64,
    pub(crate) elem_drop: i64,
    /// [`h_table_size`]: `(ctx, table) -> size`.
    pub(crate) table_size: i64,
    /// [`h_table_copy`]: `(ctx, dt, st, d, s, n) -> status`.
    pub(crate) table_copy: i64,
    /// [`h_table_init`]: `(ctx, table, seg, d, s, n) -> status`.
    pub(crate) table_init: i64,
    /// [`h_tail_target`]: `(ctx, table, type, index) -> entry, 0 or 1`.
    pub(crate) tail_target: i64,
}

impl Helpers {
    pub(crate) fn new() -> Helpers {
        Helpers {
            call: h_call as *const () as i64,
            call_indirect: h_call_indirect as *const () as i64,
            fuel: h_fuel as *const () as i64,
            poll: h_poll as *const () as i64,
            memory_grow: h_memory_grow as *const () as i64,
            memory_fill: h_memory_fill as *const () as i64,
            memory_copy: h_memory_copy as *const () as i64,
            memory_init: h_memory_init as *const () as i64,
            data_drop: h_data_drop as *const () as i64,
            elem_drop: h_elem_drop as *const () as i64,
            table_size: h_table_size as *const () as i64,
            table_copy: h_table_copy as *const () as i64,
            table_init: h_table_init as *const () as i64,
            tail_target: h_tail_target as *const () as i64,
        }
    }
}

/// Signature of the per-function entry trampolines: `(ctx, slots)`.
type Trampoline = unsafe extern "C" fn(*mut WasmCtx, *mut u64);

thread_local! {
    /// The native stack limit of the outermost compiled activation on this
    /// thread (0: none).
    static STACK_LIMIT: Cell<usize> = const { Cell::new(0) };
}

#[inline(never)]
fn stack_position() -> usize {
    let probe = 0u8;
    std::hint::black_box(&probe) as *const u8 as usize
}

/// Compiled code bound to one instance.
pub(crate) struct Instance {
    module: Rc<CompiledWasm>,
    ctx: Box<UnsafeCell<WasmCtx>>,
    /// Storage of the `globals` and `globals_hi` arrays.
    _globals: Box<[*mut u64]>,
    _globals_hi: Box<[*mut u64]>,
    /// Storage of `icache`.
    _icache: IndirectCache,
}

impl Instance {
    pub(crate) fn new(module: Rc<CompiledWasm>, inst: &InstanceRt) -> Instance {
        let globals: Box<[*mut u64]> = inst.globals.iter().map(|g| g.lo.as_ptr()).collect();
        let globals_hi: Box<[*mut u64]> = inst.globals.iter().map(|g| g.hi.as_ptr()).collect();
        let icache: IndirectCache = (0..2 * ICACHE_ENTRIES)
            .map(|i| Cell::new(if i % 2 == 0 { 0 } else { u64::MAX }))
            .collect();
        let ctx = WasmCtx {
            mem_base: null_mut(),
            mem_len: 0,
            fuel: 0,
            poll: std::ptr::null(),
            trap: 0,
            stack_limit: 0,
            // `Cell<*const u8>` has the layout of `*const u8`.
            funcs: module.entries.as_ptr().cast(),
            globals: globals.as_ptr(),
            globals_hi: globals_hi.as_ptr(),
            ret: [0; MAX_RET],
            callee: 0,
            tab0_base: std::ptr::null(),
            tab0_len: 0,
            icache: icache.as_ptr(),
            vm: null_mut(),
            inst: std::ptr::null(),
            exit: None,
            panic: None,
            root_mark: 0,
            mem_epoch: u64::MAX,
            poll_always: 1,
        };
        Instance {
            module,
            ctx: Box::new(UnsafeCell::new(ctx)),
            _globals: globals,
            _globals_hi: globals_hi,
            _icache: icache,
        }
    }
}

/// Points `ctx` at the bytes of the instance's memory 0 and the elements
/// of its table 0. The bytes are looked up in the memory's buffer only
/// when they may have changed since the context last did
/// (`MemoryInst::epoch`).
///
/// # Safety
///
/// `ctx.vm` and `ctx.inst` must be valid (inside a call).
unsafe fn refresh_mem(ctx: *mut WasmCtx) {
    // SAFETY: see the function's contract; the VM borrow ends here.
    let (vm, inst) = unsafe { (&mut *(*ctx).vm, &*(*ctx).inst) };
    let mem = match inst.mems.first() {
        // SAFETY: `ctx` is valid (contract); only plain fields are read.
        Some(m) if m.epoch.get() == unsafe { (*ctx).mem_epoch } => None,
        Some(m) => {
            let (p, n) = memory_ptr(vm, m);
            Some((p, n, m.epoch.get()))
        }
        None => Some((null_mut(), 0, u64::MAX)),
    };
    let (tb, tl) = match inst.tables.first() {
        Some(t) => {
            let e = t.elems.borrow();
            (e.as_ptr(), e.len() as u64)
        }
        None => (std::ptr::null(), 0),
    };
    // SAFETY: `ctx` is valid (contract).
    unsafe {
        if let Some((p, n, epoch)) = mem {
            (*ctx).mem_base = p;
            (*ctx).mem_len = n as u64;
            (*ctx).mem_epoch = epoch;
        }
        (*ctx).tab0_base = tb;
        (*ctx).tab0_len = tl;
    }
}

impl oxide_js_wasm::CompiledInstance for Instance {
    fn call(
        &self,
        vm: &mut Vm,
        inst: &Rc<InstanceRt>,
        index: u32,
        slots: &mut [u64],
    ) -> Result<(), Exit> {
        self.enter(vm, inst, index, slots, true)
    }

    fn call_checked(
        &self,
        vm: &mut Vm,
        inst: &Rc<InstanceRt>,
        index: u32,
        slots: &mut [u64],
    ) -> Result<(), Exit> {
        self.enter(vm, inst, index, slots, false)
    }
}

impl Instance {
    /// Runs defined function `index` ([`oxide_js_wasm::CompiledInstance::call`]);
    /// `check`: the VM's stack is checked first (the caller has not).
    fn enter(
        &self,
        vm: &mut Vm,
        inst: &Rc<InstanceRt>,
        index: u32,
        slots: &mut [u64],
        check: bool,
    ) -> Result<(), Exit> {
        if index as usize >= self.module.trampolines.len() {
            return Err(Exit::Trap(Trap::Unreachable));
        }
        // Lazy code is compiled and installed here if it was not yet.
        let tramp = self.module.entry(index as usize);
        if tramp.is_null() {
            // The function failed to compile (in the variant that checks
            // bounds, see `Shared::instantiate`, or lazily).
            return run_interpreted(vm, inst, index, slots);
        }
        if check {
            vm.check_stack()?;
        }
        let ctx = self.ctx.get();
        let outer = STACK_LIMIT.with(Cell::get) == 0;
        if outer {
            let budget = (vm.stack_limit / 2).clamp(64 << 10, 1 << 20);
            STACK_LIMIT.with(|l| l.set(stack_position().saturating_sub(budget)));
        }
        let mark = vm.root_stack_mark();
        // SAFETY: `ctx` is this instance's context block; compiled code of
        // this instance runs only inside this function, which saves and
        // restores the fields it changes (calls nest through JS).
        let saved = unsafe {
            let c = &mut *ctx;
            let saved = (c.vm, c.inst, c.fuel, c.root_mark, c.stack_limit, c.poll);
            c.vm = &raw mut *vm;
            c.inst = std::ptr::from_ref(inst);
            c.fuel = i64::from(FUEL);
            // Polls see the interrupt flag; while the VM counts steps,
            // every poll calls `h_poll`, which charges them.
            c.poll = if vm.steps_left == u64::MAX {
                vm.interrupt_flag().as_ptr().cast::<u8>().cast_const()
            } else {
                &raw const c.poll_always
            };
            c.trap = 0;
            c.root_mark = mark;
            c.stack_limit = STACK_LIMIT.with(Cell::get) as u64;
            saved
        };
        // SAFETY: `vm` and `inst` were just stored in the context.
        unsafe { refresh_mem(ctx) };
        // SAFETY: `tramp` is the finalized trampoline of function `index`
        // of this module (alive: `self.module`), generated by
        // `codegen::trampoline` for the `Trampoline` signature in the
        // host's default calling convention (`extern "C"`). `slots` has
        // room for the arguments and results (the runtime's contract).
        let f = unsafe { std::mem::transmute::<*const u8, Trampoline>(tramp) };
        let faulted = if self.module.guarded {
            // SAFETY: as above; the module (and its code map) outlives the
            // call, and its code was compiled for the guarded memory 0
            // whose reservation starts at `mem_base` (guarded code is only
            // bound to instances with a guarded memory 0 or none).
            unsafe {
                let base = (*ctx).mem_base as usize;
                guard::enter(
                    tramp,
                    ctx.cast(),
                    slots.as_mut_ptr(),
                    &self.module.code_map,
                    base,
                )
            }
        } else {
            // SAFETY: see above; the context outlives the call.
            unsafe { f(ctx, slots.as_mut_ptr()) };
            false
        };
        // SAFETY: as above; compiled code has returned.
        let (trap, exit, panic) = unsafe {
            let c = &mut *ctx;
            if faulted {
                c.trap = u64::from(Trap::MemoryOutOfBounds.code());
            }
            let r = (c.trap, c.exit.take(), c.panic.take());
            c.trap = 0;
            (c.vm, c.inst, c.fuel, c.root_mark, c.stack_limit, c.poll) = saved;
            if !c.vm.is_null() {
                // An outer activation of this instance resumes in a helper,
                // which refreshes the memory view itself.
            }
            r
        };
        if outer {
            STACK_LIMIT.with(|l| l.set(0));
        }
        if let Some(p) = panic {
            resume_unwind(p);
        }
        match trap {
            0 => Ok(()),
            TRAP_EXIT => Err(exit.unwrap_or(Exit::Trap(Trap::Unreachable))),
            code => Err(Exit::Trap(
                Trap::from_code(code as u32).unwrap_or(Trap::Unreachable),
            )),
        }
    }
}

/// Runs a helper body with the VM and the instance, catching panics and
/// turning failures into a status (0 = ok).
///
/// # Safety
///
/// `ctx` must be the context block of a running call.
unsafe fn helper(
    ctx: *mut WasmCtx,
    f: impl FnOnce(&mut Vm, &Rc<InstanceRt>) -> Result<(), Exit>,
) -> u32 {
    // SAFETY: the contract; the borrows end with this call.
    let (vm, inst) = unsafe { (&mut *(*ctx).vm, &*(*ctx).inst) };
    let r = catch_unwind(AssertUnwindSafe(|| f(vm, inst)));
    let status = match r {
        Ok(Ok(())) => 0,
        Ok(Err(Exit::Trap(t))) => u64::from(t.code()),
        Ok(Err(e)) => {
            // SAFETY: as above.
            unsafe { (*ctx).exit = Some(e) };
            TRAP_EXIT
        }
        Err(p) => {
            // SAFETY: as above.
            unsafe { (*ctx).panic = Some(p) };
            TRAP_PANIC
        }
    };
    // SAFETY: as above.
    unsafe {
        if status != 0 {
            (*ctx).trap = status;
        }
        refresh_mem(ctx);
    }
    status as u32
}

/// Calls function `f` of the instance (an import, or a function that is
/// not compiled) with the arguments in `buf` (results replace them).
unsafe extern "C" fn h_call(ctx: *mut WasmCtx, f: u32, buf: *mut u64) -> u32 {
    // SAFETY: compiled code passes its context and a stack buffer with
    // room for the callee's arguments and results.
    unsafe {
        helper(ctx, |vm, inst| {
            let fi = inst.func(vm, f);
            let n = fi.ty.param_slots().max(fi.ty.result_slots()) as usize;
            let slots = std::slice::from_raw_parts_mut(buf, n.max(1));
            vm.truncate_roots((*ctx).root_mark);
            call_func(vm, &fi, slots)
        })
    }
}

/// `call_indirect` through table `table` with expected type `ty`.
unsafe extern "C" fn h_call_indirect(
    ctx: *mut WasmCtx,
    table: u32,
    ty: u32,
    index: u32,
    buf: *mut u64,
) -> u32 {
    // SAFETY: as for `h_call`.
    unsafe {
        helper(ctx, |vm, inst| {
            let bits = {
                let e = inst.tables[table as usize].elems.borrow();
                match e.get(index as usize) {
                    Some(&b) => b,
                    None => return Err(Exit::Trap(Trap::UndefinedElement)),
                }
            };
            if bits == 0 {
                return Err(Exit::Trap(Trap::UninitializedElement));
            }
            let Some(fi) = func_from_ref(vm, bits) else {
                return Err(Exit::Trap(Trap::UninitializedElement));
            };
            if !oxide_js_wasm::runtime::sig_matches(fi.sig, inst.module.sigs[ty as usize]) {
                return Err(Exit::Trap(Trap::IndirectCallTypeMismatch));
            }
            if table == 0 {
                remember_indirect(ctx, inst, bits, ty, &fi.kind);
            }
            let n = fi.ty.param_slots().max(fi.ty.result_slots()) as usize;
            let slots = std::slice::from_raw_parts_mut(buf, n.max(1));
            vm.truncate_roots((*ctx).root_mark);
            call_func(vm, &fi, slots)
        })
    }
}

/// Records in the instance's dispatch cache (see [`IndirectCache`]) that
/// table element `bits` is a function of kind `kind` matching module type
/// `ty`, if it is a compiled function of this instance whose Exported
/// Function object is the instance's own (anything else is never cached).
///
/// # Safety
///
/// `ctx` must be the context block of a running call of `inst`.
unsafe fn remember_indirect(
    ctx: *mut WasmCtx,
    inst: &Rc<InstanceRt>,
    bits: u64,
    ty: u32,
    kind: &FuncKind,
) {
    let FuncKind::Wasm { inst: owner, index } = kind else {
        return;
    };
    let Some(d) = index.checked_sub(inst.num_imported_funcs()) else {
        return;
    };
    let own = Rc::ptr_eq(owner, inst)
        && inst.module.compiled_mask.get(d as usize) == Some(&true)
        && inst
            .func_objs
            .borrow()
            .get(d as usize)
            .copied()
            .flatten()
            .map(|o| oxide_js_wasm::runtime::ref_bits(Some(o)))
            == Some(bits);
    if !own {
        return;
    }
    let h = (bits as usize) & (ICACHE_ENTRIES - 1);
    // SAFETY: the contract; `icache` points at the instance's
    // `2 * ICACHE_ENTRIES` cells, which nothing else borrows (compiled
    // code of the instance is suspended in this helper).
    unsafe {
        let e = (*ctx).icache.add(2 * h);
        (*e).set(bits);
        (*e.add(1)).set(u64::from(ty) << 32 | u64::from(*index));
    }
}

/// The target of a `return_call_indirect` through table `table` with
/// expected type `ty`: the function table entry if it is a compiled
/// function of this instance (the caller tail-calls it; the callee index is
/// stored for the lazy thunk), 0 for any other function (the caller calls
/// it with [`h_call_indirect`]), 1 after a trap.
unsafe extern "C" fn h_tail_target(ctx: *mut WasmCtx, table: u32, ty: u32, index: u32) -> usize {
    let mut entry = 0usize;
    // SAFETY: compiled code passes its context.
    let st = unsafe {
        helper(ctx, |vm, inst| {
            let bits = {
                let e = inst.tables[table as usize].elems.borrow();
                match e.get(index as usize) {
                    Some(&b) => b,
                    None => return Err(Exit::Trap(Trap::UndefinedElement)),
                }
            };
            if bits == 0 {
                return Err(Exit::Trap(Trap::UninitializedElement));
            }
            let Some(fi) = func_from_ref(vm, bits) else {
                return Err(Exit::Trap(Trap::UninitializedElement));
            };
            if !oxide_js_wasm::runtime::sig_matches(fi.sig, inst.module.sigs[ty as usize]) {
                return Err(Exit::Trap(Trap::IndirectCallTypeMismatch));
            }
            if let FuncKind::Wasm {
                inst: fi_inst,
                index,
            } = &fi.kind
                && Rc::ptr_eq(fi_inst, inst)
            {
                let d = (index - inst.num_imported_funcs()) as usize;
                if inst.module.compiled_mask[d] {
                    (*ctx).callee = *index;
                    entry = *(*ctx).funcs.add(d) as usize;
                }
            }
            Ok(())
        })
    };
    if st != 0 { 1 } else { entry }
}

/// The fuel ran out: charges the step budget, checks for interrupts.
unsafe extern "C" fn h_fuel(ctx: *mut WasmCtx) -> u32 {
    // SAFETY: compiled code passes its context.
    unsafe {
        (*ctx).fuel = i64::from(FUEL);
        helper(ctx, |vm, _| safepoint(vm, u64::from(FUEL.unsigned_abs())))
    }
}

/// A poll found its byte set: an interrupt is pending (the safepoint
/// handles it), or the VM counts steps (one per poll, charged every
/// [`FUEL`] polls).
unsafe extern "C" fn h_poll(ctx: *mut WasmCtx) -> u32 {
    // SAFETY: compiled code passes its context.
    unsafe {
        let steps = if (*ctx).poll == &raw const (*ctx).poll_always {
            (*ctx).fuel -= 1;
            if (*ctx).fuel > 0
                && !(*(*ctx).vm)
                    .interrupt_flag()
                    .load(std::sync::atomic::Ordering::Relaxed)
            {
                return 0;
            }
            let used = i64::from(FUEL) - (*ctx).fuel.max(0);
            (*ctx).fuel = i64::from(FUEL);
            used as u64
        } else {
            0
        };
        helper(ctx, |vm, _| safepoint(vm, steps))
    }
}

/// `memory.grow` of memory 0 (the delta and the result are zero-extended
/// for a 32-bit memory: the caller truncates the result).
unsafe extern "C" fn h_memory_grow(ctx: *mut WasmCtx, delta: u64) -> u64 {
    let mut r = u64::MAX;
    // SAFETY: compiled code passes its context.
    unsafe {
        helper(ctx, |vm, inst| {
            if let Some(m) = inst.mems.first() {
                r = m.grow(vm, delta, false).unwrap_or(u64::MAX);
            }
            Ok(())
        });
    }
    r
}

/// The bytes of memory 0.
///
/// # Safety
///
/// `ctx` must be the context block of a running call (nothing else runs
/// while the slice is used).
unsafe fn mem_slice<'a>(ctx: *mut WasmCtx) -> &'a mut [u8] {
    // SAFETY: the context describes the live bytes of memory 0 (see the
    // module docs).
    unsafe {
        let (p, n) = ((*ctx).mem_base, (*ctx).mem_len as usize);
        if p.is_null() {
            &mut []
        } else {
            std::slice::from_raw_parts_mut(p, n)
        }
    }
}

/// `start` as an index if `start + n <= len`.
fn span(start: u64, n: u64, len: usize) -> Option<usize> {
    match start.checked_add(n) {
        Some(end) if end <= len as u64 => Some(start as usize),
        _ => None,
    }
}

unsafe extern "C" fn h_memory_fill(ctx: *mut WasmCtx, d: u64, v: u32, n: u64) -> u32 {
    // SAFETY: compiled code passes its context.
    let m = unsafe { mem_slice(ctx) };
    let Some(d) = span(d, n, m.len()) else {
        return trap_now(ctx, Trap::MemoryOutOfBounds);
    };
    m[d..d + n as usize].fill(v as u8);
    0
}

unsafe extern "C" fn h_memory_copy(ctx: *mut WasmCtx, d: u64, s: u64, n: u64) -> u32 {
    // SAFETY: compiled code passes its context.
    let m = unsafe { mem_slice(ctx) };
    let (Some(d), Some(s)) = (span(d, n, m.len()), span(s, n, m.len())) else {
        return trap_now(ctx, Trap::MemoryOutOfBounds);
    };
    m.copy_within(s..s + n as usize, d);
    0
}

unsafe extern "C" fn h_memory_init(ctx: *mut WasmCtx, seg: u32, d: u64, s: u32, n: u32) -> u32 {
    // SAFETY: compiled code passes its context.
    let (inst, m) = unsafe { (&*(*ctx).inst, mem_slice(ctx)) };
    let data = inst.datas.borrow()[seg as usize].clone();
    match memory_init(&data, m, d, s, n) {
        Ok(()) => 0,
        Err(t) => trap_now(ctx, t),
    }
}

unsafe extern "C" fn h_data_drop(ctx: *mut WasmCtx, seg: u32) {
    // SAFETY: compiled code passes its context.
    let inst = unsafe { &*(*ctx).inst };
    inst.datas.borrow_mut()[seg as usize] = Rc::from([]);
}

unsafe extern "C" fn h_elem_drop(ctx: *mut WasmCtx, seg: u32) {
    // SAFETY: compiled code passes its context.
    let inst = unsafe { &*(*ctx).inst };
    inst.elems.borrow_mut()[seg as usize] = Rc::from([]);
}

unsafe extern "C" fn h_table_size(ctx: *mut WasmCtx, t: u32) -> u32 {
    // SAFETY: compiled code passes its context.
    let inst = unsafe { &*(*ctx).inst };
    inst.tables[t as usize].size()
}

unsafe extern "C" fn h_table_copy(
    ctx: *mut WasmCtx,
    dt: u32,
    st: u32,
    d: u32,
    s: u32,
    n: u32,
) -> u32 {
    // SAFETY: compiled code passes its context.
    let inst = unsafe { &*(*ctx).inst };
    let (d, s, n) = (d as usize, s as usize, n as usize);
    let (td, ts) = (&inst.tables[dt as usize], &inst.tables[st as usize]);
    if Rc::ptr_eq(td, ts) {
        let mut e = td.elems.borrow_mut();
        if d + n > e.len() || s + n > e.len() {
            return trap_now(ctx, Trap::TableOutOfBounds);
        }
        e.copy_within(s..s + n, d);
    } else {
        let mut e = td.elems.borrow_mut();
        let f = ts.elems.borrow();
        if d + n > e.len() || s + n > f.len() {
            return trap_now(ctx, Trap::TableOutOfBounds);
        }
        e[d..d + n].copy_from_slice(&f[s..s + n]);
    }
    0
}

unsafe extern "C" fn h_table_init(
    ctx: *mut WasmCtx,
    t: u32,
    seg: u32,
    d: u32,
    s: u32,
    n: u32,
) -> u32 {
    // SAFETY: compiled code passes its context.
    let inst = unsafe { &*(*ctx).inst };
    match table_init(inst, t, seg, u64::from(d), s, n) {
        Ok(()) => 0,
        Err(tr) => trap_now(ctx, tr),
    }
}

/// Records a trap; returns its status.
fn trap_now(ctx: *mut WasmCtx, t: Trap) -> u32 {
    // SAFETY: helpers pass their (valid) context.
    unsafe { (*ctx).trap = u64::from(t.code()) };
    t.code()
}

/// Lowers the priority of the calling thread (a background compilation
/// thread, see `lazy`) below normal, so that it yields to the browser's
/// own threads and the rest of the machine.
pub(crate) fn lower_thread_priority() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        // SAFETY: changes the priority of the calling thread only (the
        // pseudo-handle needs no closing).
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `setpriority(PRIO_PROCESS, 0, ..)` changes the nice value
        // of the calling thread only (Linux keeps one per thread). Id 0
        // rather than the thread's own id: the renderer sandbox's seccomp
        // filter allows only that form.
        unsafe {
            libc::setpriority(libc::PRIO_PROCESS, 0, 10);
        }
    }
}

/// Releases the executable memory of a module.
pub(crate) fn free(module: cranelift_jit::JITModule) {
    // SAFETY: called when the compiled module is dropped: no instance of it
    // exists (each holds the module), so none of its code runs or is
    // referenced afterwards.
    unsafe { module.free_memory() };
}
