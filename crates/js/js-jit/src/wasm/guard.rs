//! Guard-page linear memories: compiled code accesses memory 0 without
//! bounds checks, and an access out of bounds faults in the guard region
//! and becomes a trap.
//!
//! # Layout
//!
//! A guarded memory is an address-space reservation of
//! [`RESERVATION`] bytes: the 4 GiB a 32-bit index can reach plus a
//! [`GUARD`] region, which covers the static offsets compiled code folds
//! into its accesses ([`folds_offset`]; accesses with larger offsets keep
//! an explicit check). Only the memory's current length is committed;
//! `memory.grow` commits more in place, so the base never moves. Nothing
//! past the length is ever committed, so every out-of-bounds access of a
//! folded access lands on inaccessible pages.
//!
//! # Traps
//!
//! [`enter`] runs compiled code through a small assembly stub that saves
//! the callee-saved registers and its stack pointer in an [`Activation`]
//! (a stack record linked from a thread-local). The fault handler (a
//! vectored exception handler on Windows, a `SIGSEGV` handler on Linux)
//! redirects a fault only if all of this holds, and otherwise passes it on
//! (to the next handler, or the previous `SIGSEGV` action: a crash as
//! before):
//!
//! * the faulting thread is running compiled WebAssembly (an activation is
//!   linked);
//! * the faulting instruction is a heap access of the activation's code
//!   (Cranelift records the offset of every access that may trap, see
//!   [`CodeMap`]);
//! * the faulting address is inside the reservation of the activation's
//!   memory.
//!
//! It then resumes at the stub's exit with the stack pointer the stub
//! saved: the compiled frames are dropped (they hold nothing to release:
//! no Rust frames run between the stub and a faulting access), the stub
//! restores the callee-saved registers and returns 1, and [`enter`]'s
//! caller reports `MemoryOutOfBounds` like any other trap.
//!
//! Supported hosts: x86-64 Windows and Linux. Elsewhere, with
//! `OXJS_WASM_GUARD_PAGES=0`, past the reservation budget
//! ([`MAX_MEMORIES`], `OXJS_WASM_GUARD_MEMORIES`) or when a reservation
//! fails, memories are heap vectors and compiled code checks bounds.
//!
//! This module and `rt` hold the tier's `unsafe` code.

#![allow(unsafe_code)]

use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use oxide_js_vm::object::ExternalBytes;

/// Bytes a 32-bit index reaches.
const INDEX_SPAN: usize = 1 << 32;
/// Inaccessible bytes after the index span.
pub(crate) const GUARD: usize = 2 << 30;
/// Address space of one guarded memory.
pub(crate) const RESERVATION: usize = INDEX_SPAN + GUARD;
/// Guarded memories that may exist at once by default (about 1 TiB of
/// address space; `OXJS_WASM_GUARD_MEMORIES` changes it).
pub(crate) const MAX_MEMORIES: usize = 170;
/// Commit granularity (a WebAssembly page).
const COMMIT_UNIT: usize = 64 << 10;

/// Whether an access of `size` bytes at static offset `offset` from a
/// 32-bit index needs no bounds check in a guarded memory: its last byte
/// is below the end of the reservation for every index.
pub(crate) fn folds_offset(offset: u32, size: u32) -> bool {
    (offset as usize).saturating_add(size as usize) <= GUARD
}

/// Whether the host supports guard pages at all.
const HOST: bool = cfg!(all(
    target_arch = "x86_64",
    any(windows, target_os = "linux")
));

/// Guarded memories alive.
static LIVE: AtomicUsize = AtomicUsize::new(0);

/// The budget of guarded memories (`OXJS_WASM_GUARD_MEMORIES`).
fn budget() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("OXJS_WASM_GUARD_MEMORIES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(MAX_MEMORIES)
    })
}

/// Whether new memories get guard pages (and modules are compiled for
/// them): a supported host, `OXJS_WASM_GUARD_PAGES` not `0`, and the
/// fault handler installed.
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        HOST && std::env::var("OXJS_WASM_GUARD_PAGES").map_or(true, |v| v != "0")
            && sys::install_handler()
    })
}

/// The storage of a guarded memory.
#[derive(Debug)]
pub(crate) struct GuardMemory {
    base: *mut u8,
    /// Accessible bytes (the memory's length).
    len: usize,
    /// Committed bytes (`len` rounded up to [`COMMIT_UNIT`]).
    committed: usize,
    /// The most bytes the memory may grow to.
    max: usize,
}

impl GuardMemory {
    /// A guarded memory of `len` zero bytes that may grow to `max`; `None`
    /// if guard pages are off, the budget is used up or the reservation
    /// or commit fails.
    pub(crate) fn new(len: usize, max: usize) -> Option<GuardMemory> {
        if !enabled() || len > max || max > INDEX_SPAN || !len.is_multiple_of(COMMIT_UNIT) {
            return None;
        }
        if LIVE.fetch_add(1, Ordering::Relaxed) >= budget() {
            LIVE.fetch_sub(1, Ordering::Relaxed);
            return None;
        }
        let Some(base) = sys::reserve(RESERVATION) else {
            LIVE.fetch_sub(1, Ordering::Relaxed);
            return None;
        };
        let mut m = GuardMemory {
            base,
            len: 0,
            committed: 0,
            max,
        };
        // Dropping `m` releases the reservation.
        m.resize(len).then_some(m)
    }

    /// Whether `addr` is inside the reservation starting at `base`.
    fn covers(base: usize, addr: usize) -> bool {
        base != 0 && addr.wrapping_sub(base) < RESERVATION
    }
}

impl ExternalBytes for GuardMemory {
    fn as_slice(&self) -> &[u8] {
        // SAFETY: the first `len` bytes of the reservation are committed
        // read-write and owned by `self`; `&self` borrows them shared.
        unsafe { std::slice::from_raw_parts(self.base, self.len) }
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: as above; `&mut self` borrows them exclusively.
        unsafe { std::slice::from_raw_parts_mut(self.base, self.len) }
    }

    fn resize(&mut self, len: usize) -> bool {
        // Whole commit units only, so that every byte past the length is
        // inaccessible (WebAssembly lengths are whole pages).
        if len > self.max || !len.is_multiple_of(COMMIT_UNIT) {
            return false;
        }
        if len <= self.len {
            // Shrinking (not done by WebAssembly): the cut bytes must read
            // as zero if the memory grows again.
            self.as_mut_slice()[len..].fill(0);
            self.len = len;
            return true;
        }
        let want = len.div_ceil(COMMIT_UNIT) * COMMIT_UNIT;
        if want > self.committed {
            // SAFETY: `committed..want` lies within the reservation
            // (`want` <= `max` rounded up <= 4 GiB).
            if !unsafe { sys::commit(self.base.add(self.committed), want - self.committed) } {
                return false;
            }
            self.committed = want;
        }
        // Newly committed pages are zero, and so are bytes cut by a
        // shrink.
        self.len = len;
        true
    }

    fn reserved(&self) -> usize {
        RESERVATION
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl Drop for GuardMemory {
    fn drop(&mut self) {
        // SAFETY: `base` is the reservation made in `new`, of
        // `RESERVATION` bytes; nothing refers to it any more (the buffer
        // owning `self` is being dropped, and compiled code only runs
        // while its instance, which keeps the buffer, is alive).
        unsafe { sys::release(self.base, RESERVATION) };
        LIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Where the heap accesses of a module's compiled code are: per function,
/// its code range and the sorted offsets of its trapping accesses.
///
/// Code is installed in batches over the module's life (lazy and
/// background compilation, see `super::lazy`), so the map is a list of
/// immutable segments, one per batch, that only grows: a new segment is
/// linked in front with one atomic store, and the fault handler (which may
/// interrupt compiled code at any point) only follows pointers to fully
/// built segments. Segments are freed with the map, when no code of the
/// module can run any more.
#[derive(Debug, Default)]
pub(crate) struct CodeMap {
    head: AtomicPtr<Segment>,
}

/// A function's code range and the sorted offsets of its heap accesses.
type FuncAccesses = (usize, usize, Box<[u32]>);

/// One batch of functions of a [`CodeMap`].
struct Segment {
    /// The lowest start and highest end of the batch's functions.
    lo: usize,
    hi: usize,
    /// `(start, end, offsets)`, sorted by `start`.
    funcs: Box<[FuncAccesses]>,
    next: *mut Segment,
}

impl CodeMap {
    /// Adds a batch of functions: `(start, len, access offsets)` each.
    pub(crate) fn add_batch(&self, batch: Vec<(usize, usize, Vec<u32>)>) {
        let mut funcs: Vec<FuncAccesses> = batch
            .into_iter()
            .filter(|f| !f.2.is_empty())
            .map(|(start, len, mut offsets)| {
                offsets.sort_unstable();
                (start, start + len, offsets.into_boxed_slice())
            })
            .collect();
        if funcs.is_empty() {
            return;
        }
        funcs.sort_unstable_by_key(|f| f.0);
        let lo = funcs[0].0;
        let hi = funcs.iter().map(|f| f.1).max().unwrap_or(lo);
        let seg = Box::into_raw(Box::new(Segment {
            lo,
            hi,
            funcs: funcs.into_boxed_slice(),
            next: std::ptr::null_mut(),
        }));
        let mut head = self.head.load(Ordering::Acquire);
        loop {
            // SAFETY: `seg` is ours until it is published below.
            unsafe { (*seg).next = head };
            match self
                .head
                .compare_exchange_weak(head, seg, Ordering::Release, Ordering::Acquire)
            {
                Ok(_) => break,
                Err(h) => head = h,
            }
        }
    }

    /// Whether `pc` is a heap access of this code.
    fn is_access(&self, pc: usize) -> bool {
        let mut p = self.head.load(Ordering::Acquire);
        while !p.is_null() {
            // SAFETY: published segments are complete and live as long as
            // the map (see the type's docs).
            let seg = unsafe { &*p };
            if (seg.lo..seg.hi).contains(&pc) {
                let i = seg.funcs.partition_point(|f| f.0 <= pc);
                if let Some((start, end, offsets)) = i.checked_sub(1).map(|i| &seg.funcs[i])
                    && pc < *end
                {
                    return offsets.binary_search(&((pc - start) as u32)).is_ok();
                }
            }
            p = seg.next;
        }
        false
    }
}

impl Drop for CodeMap {
    fn drop(&mut self) {
        let mut p = *self.head.get_mut();
        while !p.is_null() {
            // SAFETY: every segment was leaked from a box by `add_batch`
            // and is freed once, here (`&mut self`: no reader is left).
            let seg = unsafe { Box::from_raw(p) };
            p = seg.next;
        }
    }
}

/// A running entry into guarded compiled code (on the stack of
/// [`enter`]).
#[repr(C)]
struct Activation {
    /// The stub's stack pointer to resume with (written by the stub).
    saved_sp: usize,
    /// Base of the memory's reservation.
    mem_base: usize,
    code: *const CodeMap,
    prev: *const Activation,
}

thread_local! {
    /// The innermost activation of this thread (null: none).
    static ACTIVE: Cell<*const Activation> = const { Cell::new(std::ptr::null()) };
}

/// Where the handler resumes a fault at `pc` touching `addr`: the stub's
/// exit and stack pointer, if the fault is an out-of-bounds access of the
/// running activation.
///
/// # Safety
///
/// Called on the faulting thread (from its fault handler).
unsafe fn redirect(pc: usize, addr: usize) -> Option<(usize, usize)> {
    // A `const` thread-local without destructor: a plain TLS read, safe in
    // a fault handler.
    let a = ACTIVE.with(Cell::get);
    if a.is_null() {
        return None;
    }
    // SAFETY: a linked activation lives on this thread's stack until
    // `enter` unlinks it, and the fault interrupted code below `enter`.
    let a = unsafe { &*a };
    if !GuardMemory::covers(a.mem_base, addr) {
        return None;
    }
    // SAFETY: the code map belongs to the compiled module, which the
    // caller of `enter` keeps alive for the call.
    if !unsafe { &*a.code }.is_access(pc) {
        return None;
    }
    Some((sys::resume_address(), a.saved_sp))
}

/// Calls `tramp(ctx, slots)` (an entry trampoline of guarded compiled code
/// whose memory's reservation starts at `mem_base`; `code` describes the
/// module's accesses). Returns true if an access faulted out of bounds
/// (the compiled frames were abandoned).
///
/// # Safety
///
/// `tramp` must be a finalized trampoline of the module `code` describes,
/// called with valid arguments (see `rt::Instance::call`); `code` must
/// outlive the call.
pub(crate) unsafe fn enter(
    tramp: *const u8,
    ctx: *mut u8,
    slots: *mut u64,
    code: &CodeMap,
    mem_base: usize,
) -> bool {
    let mut act = Activation {
        saved_sp: 0,
        mem_base,
        code,
        prev: ACTIVE.with(Cell::get),
    };
    ACTIVE.with(|c| c.set(&raw const act));
    // SAFETY: the contract; the stub saves its stack pointer in
    // `act.saved_sp` before calling `tramp`, and returns normally or
    // through the handler's redirection.
    let r = unsafe { sys::call_stub(tramp, ctx, slots, &raw mut act.saved_sp) };
    ACTIVE.with(|c| c.set(act.prev));
    r != 0
}

#[cfg(all(target_arch = "x86_64", windows))]
mod sys {
    //! Windows: `VirtualAlloc` reservations, a vectored exception
    //! handler, and the Microsoft x64 stub.

    use windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH,
        EXCEPTION_POINTERS,
    };
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc,
        VirtualFree,
    };

    // `oxide_js_jit_wasm_enter(tramp, ctx, slots, saved_sp) -> u32`: saves
    // the callee-saved registers (with xmm6-15), stores its stack pointer
    // at `saved_sp`, calls `tramp(ctx, slots)` and returns 0; the fault
    // handler resumes at `oxide_js_jit_wasm_resume` with that stack
    // pointer, which returns 1 after restoring the registers. Entry: rsp
    // = 8 mod 16; 8 pushes and 200 bytes realign it, leaving 32 bytes of
    // shadow space below the 16-aligned xmm save area.
    std::arch::global_asm!(
        ".text",
        ".globl oxide_js_jit_wasm_enter",
        ".globl oxide_js_jit_wasm_resume",
        ".def oxide_js_jit_wasm_enter; .scl 2; .type 32; .endef",
        ".p2align 4",
        "oxide_js_jit_wasm_enter:",
        ".seh_proc oxide_js_jit_wasm_enter",
        "push rbp",
        ".seh_pushreg rbp",
        "push rbx",
        ".seh_pushreg rbx",
        "push rsi",
        ".seh_pushreg rsi",
        "push rdi",
        ".seh_pushreg rdi",
        "push r12",
        ".seh_pushreg r12",
        "push r13",
        ".seh_pushreg r13",
        "push r14",
        ".seh_pushreg r14",
        "push r15",
        ".seh_pushreg r15",
        "sub rsp, 200",
        ".seh_stackalloc 200",
        "movaps [rsp + 32], xmm6",
        ".seh_savexmm xmm6, 32",
        "movaps [rsp + 48], xmm7",
        ".seh_savexmm xmm7, 48",
        "movaps [rsp + 64], xmm8",
        ".seh_savexmm xmm8, 64",
        "movaps [rsp + 80], xmm9",
        ".seh_savexmm xmm9, 80",
        "movaps [rsp + 96], xmm10",
        ".seh_savexmm xmm10, 96",
        "movaps [rsp + 112], xmm11",
        ".seh_savexmm xmm11, 112",
        "movaps [rsp + 128], xmm12",
        ".seh_savexmm xmm12, 128",
        "movaps [rsp + 144], xmm13",
        ".seh_savexmm xmm13, 144",
        "movaps [rsp + 160], xmm14",
        ".seh_savexmm xmm14, 160",
        "movaps [rsp + 176], xmm15",
        ".seh_savexmm xmm15, 176",
        ".seh_endprologue",
        "mov [r9], rsp",
        "mov rax, rcx",
        "mov rcx, rdx",
        "mov rdx, r8",
        "call rax",
        "xor eax, eax",
        "jmp 2f",
        "oxide_js_jit_wasm_resume:",
        "mov eax, 1",
        "2:",
        "movaps xmm6, [rsp + 32]",
        "movaps xmm7, [rsp + 48]",
        "movaps xmm8, [rsp + 64]",
        "movaps xmm9, [rsp + 80]",
        "movaps xmm10, [rsp + 96]",
        "movaps xmm11, [rsp + 112]",
        "movaps xmm12, [rsp + 128]",
        "movaps xmm13, [rsp + 144]",
        "movaps xmm14, [rsp + 160]",
        "movaps xmm15, [rsp + 176]",
        "add rsp, 200",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rdi",
        "pop rsi",
        "pop rbx",
        "pop rbp",
        "ret",
        ".seh_endproc",
    );

    unsafe extern "C" {
        fn oxide_js_jit_wasm_enter(
            tramp: *const u8,
            ctx: *mut u8,
            slots: *mut u64,
            saved_sp: *mut usize,
        ) -> u32;
        fn oxide_js_jit_wasm_resume();
    }

    /// See [`super::enter`].
    pub(super) unsafe fn call_stub(
        tramp: *const u8,
        ctx: *mut u8,
        slots: *mut u64,
        saved_sp: *mut usize,
    ) -> u32 {
        // SAFETY: the caller's contract; the stub follows the Microsoft
        // x64 convention of `extern "C"` here.
        unsafe { oxide_js_jit_wasm_enter(tramp, ctx, slots, saved_sp) }
    }

    pub(super) fn resume_address() -> usize {
        oxide_js_jit_wasm_resume as *const () as usize
    }

    pub(super) fn reserve(size: usize) -> Option<*mut u8> {
        // SAFETY: reserves fresh address space (no access, nothing
        // committed); no existing memory is affected.
        let p = unsafe { VirtualAlloc(std::ptr::null(), size, MEM_RESERVE, PAGE_NOACCESS) };
        (!p.is_null()).then_some(p.cast())
    }

    /// # Safety
    ///
    /// `p..p + size` must lie in a reservation of [`reserve`].
    pub(super) unsafe fn commit(p: *mut u8, size: usize) -> bool {
        // SAFETY: the contract: committing pages of our own reservation.
        !unsafe { VirtualAlloc(p.cast(), size, MEM_COMMIT, PAGE_READWRITE) }.is_null()
    }

    /// # Safety
    ///
    /// `p` must be a reservation of [`reserve`] nothing refers to.
    pub(super) unsafe fn release(p: *mut u8, _size: usize) {
        // SAFETY: the contract.
        unsafe { VirtualFree(p.cast(), 0, MEM_RELEASE) };
    }

    /// Installs the vectored exception handler (first in the chain: it
    /// passes on every exception that is not an out-of-bounds access of
    /// compiled WebAssembly).
    pub(super) fn install_handler() -> bool {
        // SAFETY: registers a handler that lives for the whole process.
        !unsafe { AddVectoredExceptionHandler(1, Some(on_exception)) }.is_null()
    }

    unsafe extern "system" fn on_exception(info: *mut EXCEPTION_POINTERS) -> i32 {
        // SAFETY: the system passes valid exception and context records
        // of the faulting thread.
        unsafe {
            let rec = &*(*info).ExceptionRecord;
            if rec.ExceptionCode != EXCEPTION_ACCESS_VIOLATION || rec.NumberParameters < 2 {
                return EXCEPTION_CONTINUE_SEARCH;
            }
            let cx = &mut *(*info).ContextRecord;
            let addr = rec.ExceptionInformation[1];
            match super::redirect(cx.Rip as usize, addr) {
                Some((pc, sp)) => {
                    cx.Rip = pc as u64;
                    cx.Rsp = sp as u64;
                    EXCEPTION_CONTINUE_EXECUTION
                }
                None => EXCEPTION_CONTINUE_SEARCH,
            }
        }
    }
}

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
mod sys {
    //! Linux: `mmap` reservations, a `SIGSEGV` handler chaining to the
    //! previous action, and the System V stub.

    use std::sync::OnceLock;

    // As on Windows, for the System V convention (no callee-saved vector
    // registers): entry rsp = 8 mod 16, 6 pushes and 8 bytes realign it.
    std::arch::global_asm!(
        ".text",
        ".globl oxide_js_jit_wasm_enter",
        ".globl oxide_js_jit_wasm_resume",
        ".hidden oxide_js_jit_wasm_enter",
        ".hidden oxide_js_jit_wasm_resume",
        ".type oxide_js_jit_wasm_enter, @function",
        ".p2align 4",
        "oxide_js_jit_wasm_enter:",
        ".cfi_startproc",
        "push rbp",
        ".cfi_def_cfa_offset 16",
        ".cfi_offset rbp, -16",
        "push rbx",
        ".cfi_def_cfa_offset 24",
        ".cfi_offset rbx, -24",
        "push r12",
        ".cfi_def_cfa_offset 32",
        ".cfi_offset r12, -32",
        "push r13",
        ".cfi_def_cfa_offset 40",
        ".cfi_offset r13, -40",
        "push r14",
        ".cfi_def_cfa_offset 48",
        ".cfi_offset r14, -48",
        "push r15",
        ".cfi_def_cfa_offset 56",
        ".cfi_offset r15, -56",
        "sub rsp, 8",
        ".cfi_def_cfa_offset 64",
        "mov [rcx], rsp",
        "mov rax, rdi",
        "mov rdi, rsi",
        "mov rsi, rdx",
        "call rax",
        "xor eax, eax",
        "jmp 2f",
        "oxide_js_jit_wasm_resume:",
        "mov eax, 1",
        "2:",
        "add rsp, 8",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
        ".cfi_endproc",
        ".size oxide_js_jit_wasm_enter, . - oxide_js_jit_wasm_enter",
    );

    unsafe extern "C" {
        fn oxide_js_jit_wasm_enter(
            tramp: *const u8,
            ctx: *mut u8,
            slots: *mut u64,
            saved_sp: *mut usize,
        ) -> u32;
        fn oxide_js_jit_wasm_resume();
    }

    /// See [`super::enter`].
    pub(super) unsafe fn call_stub(
        tramp: *const u8,
        ctx: *mut u8,
        slots: *mut u64,
        saved_sp: *mut usize,
    ) -> u32 {
        // SAFETY: the caller's contract.
        unsafe { oxide_js_jit_wasm_enter(tramp, ctx, slots, saved_sp) }
    }

    pub(super) fn resume_address() -> usize {
        oxide_js_jit_wasm_resume as *const () as usize
    }

    pub(super) fn reserve(size: usize) -> Option<*mut u8> {
        // SAFETY: maps fresh, inaccessible address space.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        (p != libc::MAP_FAILED).then_some(p.cast())
    }

    /// # Safety
    ///
    /// `p..p + size` must lie in a reservation of [`reserve`].
    pub(super) unsafe fn commit(p: *mut u8, size: usize) -> bool {
        // SAFETY: the contract: making pages of our own mapping accessible.
        unsafe { libc::mprotect(p.cast(), size, libc::PROT_READ | libc::PROT_WRITE) == 0 }
    }

    /// # Safety
    ///
    /// `p` must be a reservation of [`reserve`] of `size` bytes nothing
    /// refers to.
    pub(super) unsafe fn release(p: *mut u8, size: usize) {
        // SAFETY: the contract.
        unsafe { libc::munmap(p.cast(), size) };
    }

    /// The `SIGSEGV` action before ours.
    static PREVIOUS: OnceLock<libc::sigaction> = OnceLock::new();

    pub(super) fn install_handler() -> bool {
        // SAFETY: plain C structures, filled before use; installs a
        // handler that lives for the whole process.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_NODEFER;
            libc::sigemptyset(&mut sa.sa_mask);
            let mut prev: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(libc::SIGSEGV, &sa, &mut prev) != 0 {
                return false;
            }
            let _ = PREVIOUS.set(prev);
        }
        true
    }

    unsafe extern "C" fn on_signal(
        sig: libc::c_int,
        info: *mut libc::siginfo_t,
        uctx: *mut libc::c_void,
    ) {
        // SAFETY: the kernel passes the fault's siginfo and the
        // interrupted thread's context.
        unsafe {
            let uc = &mut *uctx.cast::<libc::ucontext_t>();
            let gregs = &mut uc.uc_mcontext.gregs;
            let pc = gregs[libc::REG_RIP as usize] as usize;
            let addr = (*info).si_addr() as usize;
            if let Some((npc, sp)) = super::redirect(pc, addr) {
                gregs[libc::REG_RIP as usize] = npc as i64;
                gregs[libc::REG_RSP as usize] = sp as i64;
                return;
            }
            // Not ours: the previous action, as if we were not there.
            let Some(prev) = PREVIOUS.get() else {
                return;
            };
            if prev.sa_sigaction == libc::SIG_DFL || prev.sa_sigaction == libc::SIG_IGN {
                // Restore it and return: the access faults again and gets
                // the default action.
                libc::sigaction(sig, prev, std::ptr::null_mut());
            } else if prev.sa_flags & libc::SA_SIGINFO != 0 {
                let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                    std::mem::transmute(prev.sa_sigaction);
                f(sig, info, uctx);
            } else {
                let f: extern "C" fn(libc::c_int) = std::mem::transmute(prev.sa_sigaction);
                f(sig);
            }
        }
    }
}

#[cfg(not(all(target_arch = "x86_64", any(windows, target_os = "linux"))))]
mod sys {
    //! Unsupported hosts: no guarded memories are ever created.

    pub(super) unsafe fn call_stub(
        _tramp: *const u8,
        _ctx: *mut u8,
        _slots: *mut u64,
        _saved_sp: *mut usize,
    ) -> u32 {
        unreachable!("no guarded memories on this host")
    }

    pub(super) fn resume_address() -> usize {
        0
    }

    pub(super) fn reserve(_size: usize) -> Option<*mut u8> {
        None
    }

    pub(super) unsafe fn commit(_p: *mut u8, _size: usize) -> bool {
        false
    }

    pub(super) unsafe fn release(_p: *mut u8, _size: usize) {}

    pub(super) fn install_handler() -> bool {
        false
    }
}
