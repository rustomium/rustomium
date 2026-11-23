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
//! * It holds no reference values (functions using references are not
//!   compiled), so garbage collection during calls out of compiled code
//!   needs no cooperation.
//! * It charges the VM's step budget and checks for interrupts at loop
//!   back-edges and function entries ([`crate::runtime::safepoint`]).
//! * Traps and exceptions come back as [`Exit`].

use std::rc::Rc;

use oxide_js_vm::Vm;

use crate::runtime::{Exit, InstanceRt, ModuleRt};

/// A compiled tier.
pub trait Backend {
    /// Compiles the functions of `m` (whose `compiled` field is not set
    /// yet). Returns `None` if nothing could be compiled.
    fn compile(&self, m: &ModuleRt) -> Option<Rc<dyn CompiledModule>>;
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
}
