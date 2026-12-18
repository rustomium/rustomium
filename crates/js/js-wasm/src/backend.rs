//! The hook interface to a compiled tier (the Cranelift tier lives in
//! `oxide-js-jit`, which implements [`Backend`]; this crate has no
//! `unsafe` code).
//!
//! A backend compiles a validated module's functions from their internal
//! code ([`crate::ir`]) when the module is created, possibly declining
//! some functions (they are then interpreted; calls between the tiers go
//! through [`crate::runtime::call_func`]). Each instance of a compiled
//! module gets a [`CompiledInstance`], through which the runtime enters
//! compiled code.
//!
//! Contract for compiled code (see `oxide-js-jit`'s `wasm` module):
//!
//! * It reads and writes linear memory in place, in the `ArrayBuffer` of
//!   the instance's memory ([`crate::runtime::memory_ptr`]), and refreshes
//!   its view after anything that may run other code (calls, `memory.grow`).
//!   A memory whose storage came from [`Backend::new_memory`]
//!   ([`crate::runtime::MemoryInst::guarded`]) keeps its address when it
//!   grows, and compiled code may leave the bounds checks of its accesses
//!   to the guard pages.
//! * It holds no reference values (functions using references are not
//!   compiled), so garbage collection during calls out of compiled code
//!   needs no cooperation.
//! * It checks for interrupts (and charges the VM's step budget when one is
//!   set) at loop back-edges and function entries
//!   ([`crate::runtime::safepoint`]).
//! * Traps and exceptions come back as [`Exit`].

use std::rc::Rc;

use oxide_js_vm::Vm;
use oxide_js_vm::object::ExternalBytes;

use crate::runtime::{Exit, InstanceRt, ModuleRt};

/// A compiled tier.
pub trait Backend {
    /// Compiles the functions of `m` (whose `compiled` field is not set
    /// yet). Returns `None` if nothing could be compiled.
    fn compile(&self, m: &ModuleRt) -> Option<Rc<dyn CompiledModule>>;

    /// Storage for a new linear memory of `len` bytes that may grow to
    /// `max` bytes, which compiled code can access without bounds checks
    /// (an address-space reservation with guard pages); `None` (the
    /// default): the memory is a heap vector. The storage must keep its
    /// address for its whole life.
    fn new_memory(&self, len: usize, max: usize) -> Option<Box<dyn ExternalBytes>> {
        let _ = (len, max);
        None
    }
}

/// The compiled code of a module.
pub trait CompiledModule {
    /// Whether defined function `index` (counting from the first
    /// non-imported function) was compiled.
    fn is_compiled(&self, index: u32) -> bool;

    /// Per-instance state of compiled code for `inst`.
    fn instantiate(&self, inst: &InstanceRt) -> Box<dyn CompiledInstance>;
}

/// Compiled code bound to one instance.
pub trait CompiledInstance {
    /// Runs defined function `index` (which must be compiled). `slots`
    /// holds the arguments on entry and the results on return; it has
    /// room for both.
    fn call(
        &self,
        vm: &mut Vm,
        inst: &Rc<InstanceRt>,
        index: u32,
        slots: &mut [u64],
    ) -> Result<(), Exit>;

    /// [`CompiledInstance::call`] by a caller that has just checked the
    /// VM's stack (`Vm::check_stack`): compiled JavaScript calling an
    /// export directly. The default checks it again.
    fn call_checked(
        &self,
        vm: &mut Vm,
        inst: &Rc<InstanceRt>,
        index: u32,
        slots: &mut [u64],
    ) -> Result<(), Exit> {
        self.call(vm, inst, index, slots)
    }
}
