//! Frame states (design-jsir.md §3.6): how to rebuild the interpreter's
//! frames where compiled code leaves.
//!
//! A state lists the outermost frame's values that are *not* already in
//! their frame slot (the unboxed registers and accumulator, and with
//! home-slot store elision the dirty tagged registers), and the frames of
//! the calls the code runs inline at that point ([`InlinedFrame`],
//! design-jsir.md §3.6's `parent` chain, outermost first; stage (c): up to
//! `crate::inline::INLINE_MAX_DEPTH` levels), and the allocations escape
//! analysis removed that leaving there must build ([`SunkObj`],
//! design-jsir.md §5.4).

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
    /// The frames of the calls run inline at `pc` (outermost first; the
    /// first one is the callee of the `Call` at `pc`): leaving compiled
    /// code pushes them in order (`h_push_virtual`), writes each one's
    /// registers, and runs the innermost from its pc. The outermost
    /// frame's `mode` does not matter then: it continues after the call.
    pub(crate) inlined: Vec<InlinedFrame>,
    /// The removed allocations (`super::graph::Op::Virtual` values) the
    /// state refers to, in an order where an object comes after the objects
    /// its fields hold: leaving here allocates them first and binds each
    /// placeholder to its object (design-jsir.md §5.4).
    pub(crate) sunk: Vec<SunkObj>,
}

/// A removed allocation in a [`FrameState`] (design-jsir.md §5.4's
/// `StateVal::Sunk`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct SunkObj {
    /// The placeholder (`super::graph::Op::Virtual`) the state's values
    /// refer to the object by.
    pub(crate) v: ValueId,
    /// The object's shape: its prototype and property keys, in slot order.
    pub(crate) shape: u32,
    /// What builds it: the constructor and its `prototype` object, for a
    /// `new`'s receiver (`Vm::jit_materialize_receiver`).
    pub(crate) inputs: Vec<ValueId>,
    /// The property values by slot word (any representation; another
    /// sunk object's placeholder for a nested one): every slot of `shape`.
    pub(crate) fields: Vec<(u32, ValueId)>,
}

impl SunkObj {
    pub(crate) fn values_mut(&mut self) -> impl Iterator<Item = &mut ValueId> + '_ {
        self.inputs
            .iter_mut()
            .chain(self.fields.iter_mut().map(|f| &mut f.1))
    }

    /// The words of the slots the materialization passes (the highest slot
    /// word plus one).
    pub(crate) fn slot_words(&self) -> usize {
        self.fields
            .iter()
            .map(|f| f.0 as usize + 1)
            .max()
            .unwrap_or(0)
    }
}

/// An inlined callee's frame in a [`FrameState`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct InlinedFrame {
    /// The address of the call site (`rt::CallSite`) of the call that
    /// pushes this frame, in the code of the frame below; `None` for the
    /// first inlined frame (the site of the state's `Call` at `pc`).
    pub(crate) site: Option<i64>,
    /// The address of the callee's `rt::OptSlot` (0: none): a deopt in
    /// this frame (the innermost) is recorded against the callee
    /// (design-jsir.md §7.2), which then stops being inlined.
    pub(crate) callee_slot: i64,
    /// This frame's instruction: the call of the next frame, or for the
    /// innermost frame where the interpreter continues (`mode`).
    pub(crate) pc: u32,
    pub(crate) mode: Mode,
    /// The callee's accumulator (tagged); `None`: the VM's accumulator
    /// holds it (the innermost frame after an instruction the VM ran).
    /// Only the innermost frame's matters (a frame below continues with
    /// the result of its call).
    pub(crate) acc: Option<ValueId>,
    /// Every callee register (tagged).
    pub(crate) regs: Vec<ValueId>,
    /// For a `new` run inline (`site` is the `New`'s, design-jsir.md
    /// §14.24): the receiver; the frame is pushed as a construct frame.
    pub(crate) construct: Option<ValueId>,
    /// A frame no call site describes (design-jsir.md §14.26: a getter or
    /// setter, a function called through `apply` or `call`): pushed from
    /// these values (`site` is then unused).
    pub(crate) push: Option<PushValues>,
}

/// How to push an [`InlinedFrame`] that no call site describes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct PushValues {
    pub(crate) func: ValueId,
    pub(crate) this: ValueId,
    pub(crate) args: Vec<ValueId>,
    /// A setter's frame: its return gives the caller its argument (the
    /// stored value) instead of the returned value.
    pub(crate) setter: bool,
}

impl InlinedFrame {
    /// Every value the frame refers to, for rewriting.
    pub(crate) fn values_mut(&mut self) -> impl Iterator<Item = &mut ValueId> + '_ {
        self.acc
            .iter_mut()
            .chain(self.regs.iter_mut())
            .chain(self.construct.iter_mut())
            .chain(self.push.iter_mut().flat_map(|p| {
                [&mut p.func, &mut p.this]
                    .into_iter()
                    .chain(p.args.iter_mut())
            }))
    }

    /// The pc the interpreter continues this (innermost) frame at.
    pub(crate) fn resume_pc(&self) -> u32 {
        match self.mode {
            Mode::Before => self.pc,
            Mode::After => self.pc + 1,
        }
    }
}

impl FrameState {
    /// The values the state refers to.
    pub(crate) fn values(&self) -> impl Iterator<Item = ValueId> + '_ {
        let inl = self.inlined.iter().flat_map(|f| {
            f.acc
                .iter()
                .copied()
                .chain(f.regs.iter().copied())
                .chain(f.construct)
                .chain(
                    f.push
                        .iter()
                        .flat_map(|p| [p.func, p.this].into_iter().chain(p.args.iter().copied())),
                )
        });
        let sunk = self
            .sunk
            .iter()
            .flat_map(|o| o.inputs.iter().copied().chain(o.fields.iter().map(|f| f.1)));
        self.acc
            .iter()
            .copied()
            .chain(self.regs.iter().map(|&(_, v)| v))
            .chain(inl)
            .chain(sunk)
            .filter(move |v| !self.is_sunk(*v))
    }

    /// Whether `v` is one of the state's removed allocations (a placeholder
    /// with no machine value).
    pub(crate) fn is_sunk(&self, v: ValueId) -> bool {
        self.sunk.iter().any(|o| o.v == v)
    }
}
