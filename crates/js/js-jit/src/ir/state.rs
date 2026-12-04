//! Frame states (design-jsir.md §3.6): how to rebuild the interpreter's
//! frame where compiled code leaves.
//!
//! Stage (a) form. There are no inlined frames (no `parent`) and no sunk
//! allocations. A state lists only the values that are *not* already in
//! their frame slot: with stage (a)'s rooting every tagged value assigned
//! to a register or the accumulator is stored there when it is defined
//! (design-jsir.md §6.2, "stage (a) simplification"), so the values listed
//! are the unboxed ones (opt1's unboxed registers and an unboxed
//! accumulator). Every other live slot already holds its word.

use super::graph::ValueId;

/// Where the interpreter continues.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Mode {
    /// It runs instruction `pc` again (an eager guard of `pc`: guards come
    /// before the instruction's effects).
    Before,
    /// The instruction at `pc` ran (an exit of the bridge, or of a back-edge
    /// safepoint): the exit code decides where the interpreter continues.
    After,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct FrameState {
    pub(crate) pc: u32,
    pub(crate) mode: Mode,
    /// The deopt reason recorded for a `Before` state (`rt::h_deopt`): the
    /// pc, or the entry check of a register (`opt::REASON_ENTRY | r`).
    pub(crate) reason: u32,
    /// The accumulator, if it is not in the VM's accumulator.
    pub(crate) acc: Option<ValueId>,
    /// Registers that are not in their frame slot, with their values.
    pub(crate) regs: Vec<(u32, ValueId)>,
}

impl FrameState {
    /// The values the state refers to.
    pub(crate) fn values(&self) -> impl Iterator<Item = ValueId> + '_ {
        self.acc
            .iter()
            .copied()
            .chain(self.regs.iter().map(|&(_, v)| v))
    }
}
