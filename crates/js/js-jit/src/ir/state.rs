//! Frame states (design-jsir.md §3.6): how to rebuild the interpreter's
//! frame where compiled code leaves.
//!
//! Stage (a) form. Inlined frames are one level deep (a leaf callee, see
//! [`InlinedFrame`]) and there are no sunk allocations. A state lists only
//! the caller's values that are *not* already in their frame slot: with stage (a)'s rooting every tagged value assigned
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
    /// The frame of a call run inline at `pc` (stage (a): one level, a
    /// leaf callee): leaving compiled code pushes it (`h_push_virtual`),
    /// writes its registers and accumulator, and runs it from its pc.
    pub(crate) inlined: Option<Box<InlinedFrame>>,
}

/// An inlined callee's frame in a [`FrameState`] (design-jsir.md §3.6's
/// `parent` chain, one level): the caller's part is the state itself, at
/// the call (its pc names the call site).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct InlinedFrame {
    /// The callee instruction the interpreter runs again.
    pub(crate) pc: u32,
    /// The callee's accumulator (tagged).
    pub(crate) acc: ValueId,
    /// Every callee register (tagged).
    pub(crate) regs: Vec<ValueId>,
}

impl FrameState {
    /// The values the state refers to.
    pub(crate) fn values(&self) -> impl Iterator<Item = ValueId> + '_ {
        let inl = self
            .inlined
            .iter()
            .flat_map(|f| std::iter::once(f.acc).chain(f.regs.iter().copied()));
        self.acc
            .iter()
            .copied()
            .chain(self.regs.iter().map(|&(_, v)| v))
            .chain(inl)
    }
}
