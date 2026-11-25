//! The hook interface between the interpreter and a baseline JIT (D-07).
//!
//! The VM itself contains no compiler and no `unsafe` code. A JIT (the
//! `oxide-js-jit` crate) implements [`JitBackend`] and is installed with
//! [`Vm::set_jit`]. The interpreter then counts calls and loop back-edges
//! per code block ([`oxide_js_bytecode::code::JitInfo`]); once a block is
//! hot it asks the backend to compile it and from then on enters the
//! compiled code whenever it (re)starts executing a frame of that block.
//!
//! # Contract
//!
//! Compiled code runs *one* frame: the top frame of the frame stack, from
//! a given pc. It keeps the interpreter's frame layout (see [`interp`]):
//! registers and arguments stay in the VM's value stack (so the garbage
//! collector sees them), the accumulator stays in the VM, and the code
//! holds no other state across instructions. Leaving compiled code is
//! therefore always possible at an instruction boundary. Compiled code
//! returns one of:
//!
//! * a pc `>= 0`: the interpreter continues the frame at that pc (an
//!   instruction the compiled code does not execute, such as `Return`);
//! * [`EXIT_FRAMES`]: the frame stack changed (a call pushed a frame), the
//!   interpreter continues with the new top frame;
//! * [`EXIT_THROW`]: an instruction threw; the interpreter unwinds from the
//!   frame's pc (stored by [`Vm::jit_exec`]).
//!
//! Helpers that may push a frame (calls, `new`, getters) can also return
//! [`ENTER_BASE`] minus a function index: the backend then runs that
//! callee's compiled code directly and finishes the call with
//! [`Vm::jit_return`].
//!
//! Compiled code charges the step budget ([`Vm::jit_budget`]) for every
//! instruction it runs; the budget is shared by all compiled activations
//! and charged to the VM's step limit at safepoints ([`Vm::jit_safepoint`]).
//! [`JitLayout`] tells a backend where objects live in the GC heap, so it
//! can read and write properties in place.
//!
//! The VM-side entry points a backend uses ([`Vm::jit_frame`],
//! [`Vm::jit_exec`], [`Vm::jit_safepoint`], [`Vm::jit_truthy_acc`] and the
//! other `jit_*` methods) are safe methods: everything that needs `unsafe`
//! (executable memory, raw pointers into the value stack and the heap)
//! lives in the backend crate.
//!
//! [`interp`]: crate::interp

use std::rc::Rc;

use oxide_js_bytecode::code::{CodeBlock, JitInfo};

use crate::value::Value;
use crate::vm::{JsResult, Throw, Vm};

/// Exit code: the frame stack changed; continue with the top frame.
pub const EXIT_FRAMES: i64 = -1;
/// Exit code: an exception is pending (see the module docs).
pub const EXIT_THROW: i64 = -2;
/// Helper results `r <= ENTER_BASE` (never returned to compiled code): an
/// instruction pushed a frame whose code the running backend compiled as
/// function `ENTER_BASE - r`; the backend runs it directly (nested) and
/// then calls [`Vm::jit_return`].
pub const ENTER_BASE: i64 = -(1 << 32);

/// A baseline JIT backend (see the module docs).
pub trait JitBackend {
    /// A process-unique id of this backend instance (never 0 or
    /// `u32::MAX`); it tags the code blocks it compiled.
    fn id(&self) -> u32;

    /// Compiles `code`, returning the backend's function index, or `None`
    /// if the code cannot be compiled (it then stays interpreted).
    fn compile(&self, code: &CodeBlock) -> Option<u32>;

    /// Runs compiled function `func` for the VM's top frame (whose code is
    /// the block `func` was compiled from) from instruction `pc`. Returns
    /// an exit code (see the module docs).
    fn enter(&self, vm: &mut Vm, func: u32, pc: u32) -> i64;

    /// Whether compiled function `func` can run: `Some(true)` if it can,
    /// `Some(false)` while it is still being compiled (in the background;
    /// the interpreter keeps running the code meanwhile), `None` if its
    /// compilation failed (the code then stays interpreted).
    fn ready(&self, func: u32) -> Option<bool> {
        let _ = func;
        Some(true)
    }
}

/// Pointers into the VM for the top frame, valid until the value stack or
/// the frame stack is next resized (any call into the VM may do that).
#[derive(Debug, Clone, Copy)]
pub struct JitFrame {
    /// Register 0.
    pub regs: *mut Value,
    /// Argument 0.
    pub args: *mut Value,
    /// The frame's `this` value.
    pub this: *mut Value,
    /// Number of arguments passed.
    pub argc: u32,
}

/// Where compiled code finds things in memory (see [`Vm::jit_layout`]).
///
/// Objects live in the GC heap's cell array: the cell of handle `(i, g)`
/// is at `base + i * stride`, where `base` is the `usize` at offset
/// `heap_base` of the `Vm` (re-read after anything that may allocate). It
/// is live iff its `u32` at `slot_tag` is `slot_occupied` and its `u32` at
/// `slot_generation` is `g`. The [`Cell`](crate::heap::Cell) is at `cell`
/// within the slot: a tag byte ([`CELL_OBJECT`] for objects), the
/// [`JsObject`](crate::object::JsObject) at `object` within the cell. All
/// other offsets are relative to the object, or to the enum or field named:
///
/// * `kind`: the [`ObjectKind`](crate::object::ObjectKind), a tag byte
///   (see [`crate::object::kind_tags`]); `array_length`: an Array's
///   `length` (`u32`) within the kind.
/// * `proto`: the `Option<ObjRef>` prototype (its layout is not defined;
///   the backend measures it).
/// * `named`: the named-property storage, a tag byte ([`NAMED_SHAPED`]
///   for shaped storage) with the shape id (`u32`) at `named_shape` and
///   the slot vector (`Vec<Slot>`) at `named_slots`; a
///   [`Slot`](crate::shape::Slot) is `slot_size` bytes, a tag byte
///   ([`SLOT_DATA`] for data properties) with the value at `slot_value`.
/// * `elements`: the indexed storage, a tag byte ([`ELEMENTS_DENSE`] for
///   dense elements) with the `Vec<Value>` at `dense`.
///
/// `Vec`'s own layout is not defined either; the backend measures it.
///
/// **Write barrier.** The heap is generational (see `oxide_js_gc`): before
/// compiled code stores a value into object `(i, g)` in place, it must
/// read the cell's flag byte at `flags + i`, where `flags` is the `usize`
/// at offset `heap_flags` of the `Vm` (re-read like `heap_base`), and if
/// `flag & barrier_mask == barrier_value` and the stored value is a young
/// object (its own flag byte has no `old_flag` bit) call
/// [`Vm::jit_write_barrier`] for the object (or leave the store to the
/// VM).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct JitLayout {
    pub heap_base: usize,
    pub heap_flags: usize,
    pub barrier_mask: u8,
    pub barrier_value: u8,
    pub old_flag: u8,
    pub stride: usize,
    pub slot_tag: usize,
    pub slot_occupied: u32,
    pub slot_generation: usize,
    pub cell: usize,
    pub object: usize,
    pub proto: usize,
    pub extensible: usize,
    pub kind: usize,
    pub array_length: usize,
    pub named: usize,
    pub named_shape: usize,
    pub named_slots: usize,
    pub slot_size: usize,
    pub slot_value: usize,
    pub elements: usize,
    pub dense: usize,
}

/// Tag of a [`Cell`](crate::heap::Cell) holding an object.
pub const CELL_OBJECT: u8 = 0;
/// Tag of shaped named-property storage.
pub const NAMED_SHAPED: u8 = 0;
/// Tag of a data [`Slot`](crate::shape::Slot).
pub const SLOT_DATA: u8 = 0;
/// Tag of dense [`Elements`](crate::shape::Elements).
pub const ELEMENTS_DENSE: u8 = 0;

/// The default number of calls plus loop iterations before a code block
/// is compiled.
pub const DEFAULT_THRESHOLD: u32 = 500;

/// Largest code block (in instructions) the VM offers to the backend.
pub const MAX_INSNS: usize = 50_000;

/// How the interpreter continues after compiled code returned.
pub(crate) enum Resume {
    /// Interpret the frame from this pc.
    At(usize),
    /// Continue with the (new) top frame.
    Frames,
    /// Unwind this exception.
    Throw(Throw),
}

impl Vm {
    /// Installs (or with `None` removes) a JIT backend. Code blocks are
    /// compiled once they have run `threshold` calls plus loop iterations
    /// (0: on first execution).
    pub fn set_jit(&mut self, backend: Option<Rc<dyn JitBackend>>, threshold: u32) {
        self.jit = backend;
        self.jit_threshold = threshold;
    }

    /// The memory layout compiled code may rely on (see [`JitLayout`]).
    pub fn jit_layout(&self) -> Option<JitLayout> {
        use crate::heap::Cell;
        use crate::object::{JsObject, ObjectKind};
        use crate::shape::Slot;
        let heap = self.heap.raw_layout()?;
        let global = self.realms.first()?.global;
        let cell = self.heap.get(global.0);
        let object = match cell {
            Cell::Object(o) => std::ptr::from_ref(o) as usize - std::ptr::from_ref(cell) as usize,
            Cell::Env(_) => return None,
        };
        let kind = ObjectKind::Array {
            length: 0,
            length_writable: true,
        };
        let array_length = match &kind {
            ObjectKind::Array { length, .. } => {
                std::ptr::from_ref(length) as usize - std::ptr::from_ref(&kind) as usize
            }
            _ => return None,
        };
        let slot = Slot::Data(Value::Undefined);
        let slot_value = match &slot {
            Slot::Data(v) => std::ptr::from_ref(v) as usize - std::ptr::from_ref(&slot) as usize,
            Slot::Accessor(..) => return None,
        };
        let (named, named_shape, named_slots, elements, dense) = crate::shape::jit_offsets();
        let props = std::mem::offset_of!(JsObject, props);
        Some(JitLayout {
            heap_base: std::mem::offset_of!(Vm, heap) + heap.base_offset,
            heap_flags: std::mem::offset_of!(Vm, heap) + heap.flags_offset,
            barrier_mask: heap.barrier_mask,
            barrier_value: heap.barrier_value,
            old_flag: heap.old_flag,
            stride: heap.stride,
            slot_tag: heap.tag_offset,
            slot_occupied: heap.occupied,
            slot_generation: heap.generation_offset,
            cell: heap.value_offset,
            object,
            proto: std::mem::offset_of!(JsObject, proto),
            extensible: std::mem::offset_of!(JsObject, extensible),
            kind: std::mem::offset_of!(JsObject, kind),
            array_length,
            named: props + named,
            named_shape,
            named_slots,
            slot_size: std::mem::size_of::<Slot>(),
            slot_value,
            elements: props + elements,
            dense,
        })
    }

    /// The prototype of object `o` (for checking the backend's view of
    /// [`JitLayout::proto`]).
    pub fn jit_proto_of(&self, o: crate::value::ObjRef) -> Option<crate::value::ObjRef> {
        self.obj(o).proto
    }

    /// The current realm's global object (for checking the backend's view
    /// of [`JitLayout`]).
    pub fn jit_global(&self) -> Option<crate::value::ObjRef> {
        self.realms.get(self.realm as usize).map(|r| r.global)
    }

    /// The address of the GC heap's cell array (for checking the backend's
    /// view of [`JitLayout::heap_base`]).
    pub fn jit_heap_base(&self) -> usize {
        self.heap.raw_base()
    }

    /// The address of the GC heap's cell flag array (for checking the
    /// backend's view of [`JitLayout::heap_flags`]).
    pub fn jit_heap_flags(&self) -> usize {
        self.heap.raw_flags()
    }

    /// The write barrier for compiled code that stores into object `o` in
    /// place (see [`JitLayout`]): records that `o` may now refer to young
    /// objects. Allocates nothing and runs no JavaScript.
    pub fn jit_write_barrier(&mut self, o: crate::value::ObjRef) {
        self.heap.remember(o.0);
    }

    /// Whether the write barrier would record object `o` (it survived a
    /// collection and was not recorded since); for tests.
    pub fn jit_needs_barrier(&self, o: crate::value::ObjRef) -> bool {
        self.heap.is_old(o.0) && !self.heap.is_remembered(o.0)
    }

    /// Whether a JIT backend is installed.
    pub fn jit_enabled(&self) -> bool {
        self.jit.is_some()
    }

    /// Offset of the accumulator within `Vm`, for compiled code (the
    /// accumulator is a [`Value`], see [`crate::value::layout`]).
    pub fn jit_acc_offset() -> usize {
        std::mem::offset_of!(Vm, acc)
    }

    /// Offset within `Vm` of the flag (a `bool`) telling whether an object
    /// with `[[IsHTMLDDA]]` exists (see [`Vm::set_html_dda`]): while it is
    /// false, every object is truthy and loosely unequal to `null`.
    pub fn jit_html_dda_offset() -> usize {
        std::mem::offset_of!(Vm, html_dda_used)
    }

    /// Pointers into the VM for the top frame (for compiled code).
    pub fn jit_frame(&mut self) -> JitFrame {
        let p = self.stack.as_mut_ptr();
        match self.frames.last_mut() {
            Some(f) => JitFrame {
                regs: p.wrapping_add(f.regs),
                args: p.wrapping_add(f.base),
                this: &raw mut f.this,
                argc: f.argc,
            },
            None => JitFrame {
                regs: p,
                args: p,
                this: &raw mut self.acc,
                argc: 0,
            },
        }
    }

    /// The step budget of compiled code: `(budget, quantum)`, the
    /// instructions compiled code may run until its next safepoint and the
    /// budget at the last safepoint (so `quantum - budget` instructions ran
    /// since). One budget is shared by all compiled activations, nested or
    /// not, so step counting does not depend on how often compiled code is
    /// entered.
    pub fn jit_budget(&self) -> (i64, i64) {
        if self.heap.stress() {
            // Safepoint (and so collect) as often as possible.
            (self.jit_budget.min(1), self.jit_quantum)
        } else {
            (self.jit_budget, self.jit_quantum)
        }
    }

    /// Stores the budget of compiled code (see [`Vm::jit_budget`]).
    pub fn set_jit_budget(&mut self, budget: i64, quantum: i64) {
        self.jit_budget = budget;
        self.jit_quantum = quantum;
    }

    /// ToBoolean of the accumulator.
    pub fn jit_truthy_acc(&self) -> bool {
        self.truthy(&self.acc)
    }

    /// A safepoint reached by compiled code at instruction `pc` of the top
    /// frame: garbage collection, interrupts and the step budget (charging
    /// the instructions run since the last one, see [`Vm::jit_budget`]).
    /// Returns 0, or [`EXIT_THROW`].
    pub fn jit_safepoint(&mut self, pc: u32) -> i64 {
        if let Some(f) = self.frames.last_mut() {
            f.pc = pc as usize;
        }
        match self.jit_charge() {
            Ok(()) => 0,
            Err(e) => {
                self.jit_pending = Some(e);
                EXIT_THROW
            }
        }
    }

    /// Charges the budget used since the last safepoint at a safepoint and
    /// starts a new quantum.
    pub(crate) fn jit_charge(&mut self) -> JsResult<()> {
        let used = (self.jit_quantum - self.jit_budget).clamp(1, i64::from(u32::MAX)) as u32;
        // A failed safepoint leaves the budget exhausted, so the next
        // attempt (after a caught interrupt, say) charges again.
        let q = i64::from(self.safepoint(self.jit_roots_mark, used)?.max(1));
        self.jit_budget = q;
        self.jit_quantum = q;
        Ok(())
    }

    /// Records an exception raised for compiled code (see [`EXIT_THROW`]).
    pub(crate) fn jit_throw(&mut self, t: Throw) -> i64 {
        self.jit_pending = Some(t);
        EXIT_THROW
    }

    fn jit_compile(&mut self, backend: &Rc<dyn JitBackend>, code: &CodeBlock) -> Option<u32> {
        let ok = !code.is_async && !code.is_generator && code.insns.len() <= MAX_INSNS;
        let traced = crate::trace::active().map(|h| (h, std::time::Instant::now()));
        let compiled = ok.then(|| backend.compile(code)).flatten();
        if let Some((h, start)) = traced {
            (h.record)(
                crate::trace::EngineWork::JitCompile,
                start,
                std::time::Instant::now(),
                &code.name.to_rust_string(),
                code.insns.len(),
            );
        }
        match compiled {
            Some(f) => {
                code.jit
                    .state
                    .set((u64::from(backend.id()) << 32) | u64::from(f));
                Some(f)
            }
            None => {
                code.jit.state.set(JitInfo::FAILED);
                None
            }
        }
    }

    /// The compiled function of `code` for the installed backend, compiling
    /// it if it became hot (`count`: one more call or iteration).
    pub(crate) fn jit_function(
        &mut self,
        code: &CodeBlock,
        count: bool,
    ) -> Option<(Rc<dyn JitBackend>, u32)> {
        let backend = self.jit.as_ref()?;
        let state = code.jit.state.get();
        if state == 0 {
            if !count {
                return None;
            }
            let h = code.jit.hotness.get().saturating_add(1);
            code.jit.hotness.set(h);
            if h < self.jit_threshold {
                return None;
            }
            let backend = backend.clone();
            let f = self.jit_compile(&backend, code)?;
            return Self::jit_ready(&backend, code, f).then_some((backend, f));
        }
        if (state >> 32) as u32 != backend.id() {
            return None;
        }
        let f = state as u32;
        Self::jit_ready(backend, code, f).then(|| (backend.clone(), f))
    }

    /// Whether compiled function `f` of `code` can run (see
    /// [`JitBackend::ready`]); marks the code as not compilable if its
    /// compilation failed.
    pub(crate) fn jit_ready(backend: &Rc<dyn JitBackend>, code: &CodeBlock, f: u32) -> bool {
        match backend.ready(f) {
            Some(r) => r,
            None => {
                code.jit.state.set(JitInfo::FAILED);
                false
            }
        }
    }

    /// Called by the interpreter when it starts (or resumes) running the
    /// top frame at `pc`: runs compiled code if there is (or now is) some.
    #[inline(never)]
    pub(crate) fn jit_frame_entry(
        &mut self,
        code: &CodeBlock,
        pc: usize,
        roots_mark: usize,
    ) -> Option<Resume> {
        let (backend, f) = self.jit_function(code, pc == 0)?;
        let saved = std::mem::replace(&mut self.jit_roots_mark, roots_mark);
        let saved_id = std::mem::replace(&mut self.jit_running, backend.id());
        let r = backend.enter(self, f, pc as u32);
        self.jit_roots_mark = saved;
        self.jit_running = saved_id;
        Some(match r {
            EXIT_FRAMES => Resume::Frames,
            EXIT_THROW => match self.jit_pending.take() {
                Some(t) => Resume::Throw(t),
                None => Resume::Throw(self.type_error("internal error: lost JIT exception")),
            },
            pc if pc >= 0 => {
                let pc = pc as usize;
                if let Some(f) = self.frames.last_mut() {
                    f.pc = pc;
                }
                Resume::At(pc)
            }
            _ => Resume::Throw(self.type_error("internal error: bad JIT exit")),
        })
    }

    /// Called by the interpreter at a loop back-edge to `target`: counts
    /// the iteration and returns true if the frame should continue in
    /// compiled code (its pc is then `target`).
    #[inline(never)]
    pub(crate) fn jit_backedge(&mut self, code: &CodeBlock, target: usize) -> bool {
        if self.jit_function(code, true).is_some() {
            if let Some(f) = self.frames.last_mut() {
                f.pc = target;
            }
            return true;
        }
        false
    }
}
