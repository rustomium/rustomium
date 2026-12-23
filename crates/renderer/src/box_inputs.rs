//! What a document's box tree is built from besides its DOM, its styles and
//! the sizes of its replaced elements.
//!
//! An incremental layout pass builds only the boxes of the elements that
//! changed (`rustomium_layout::LayoutCache::set_partial_builds`): the
//! layout crate finds them in the DOM's change log, compares the computed
//! values with the ones the kept boxes were built with, and asks again for
//! the natural sizes of the replaced elements it knows. What it cannot see
//! is engine state that decides *which* elements are replaced: the frame
//! elements that show a document. Those are compared here, and the ones
//! that changed built again (`LayoutCache::rebuild_elements`); so are the
//! generation of the other layout inputs (not the natural sizes of
//! images, which partial builds ask for again) and the viewport, which
//! rebuild all boxes to be on the safe side
//! (`LayoutCache::rebuild_box_tree`).
//!
//! The form controls the engine draws need no full build: whether an
//! element is one depends on its own tag and attributes (`type`,
//! `multiple`, `size`, `controls`) and on it having styles, so an element
//! joins or leaves the set only with a change the layout crate sees (a
//! logged DOM change of the element or new styles for it); a control that
//! stops being drawn as one is a replaced box whose re-queried size
//! changes. Adding a to-do item with a checkbox therefore rebuilds the
//! item's boxes, not the document's.

use rustomium_dom::NodeId;

use crate::protocol::Viewport;

/// The inputs of the last incremental layout pass (see the module docs).
#[derive(Default)]
pub(crate) struct BoxTreeInputs {
    /// The engine's structure generation (layout inputs other than the
    /// natural sizes of replaced elements).
    layout_generation: u64,
    viewport: Option<Viewport>,
    /// The frame elements showing a document (frame, document).
    frames: Vec<(NodeId, NodeId)>,
}

/// What changed in the inputs of a pass (see [`BoxTreeInputs::update`]).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InputChange {
    None,
    /// The frame elements that show another document, or began or ceased
    /// to show one.
    Frames(Vec<NodeId>),
    All,
}

impl BoxTreeInputs {
    /// Takes the inputs of the next pass and returns how they differ from
    /// the last pass's.
    pub(crate) fn update(
        &mut self,
        layout_generation: u64,
        viewport: Viewport,
        frames: &[(NodeId, NodeId)],
    ) -> InputChange {
        let mut change = InputChange::None;
        if self.frames != frames {
            let differ = |a: &[(NodeId, NodeId)], b: &[(NodeId, NodeId)]| -> Vec<NodeId> {
                let only_in_a = a.iter().filter(|f| !b.contains(f));
                only_in_a.map(|f| f.0).collect()
            };
            let mut changed = differ(&self.frames, frames);
            changed.extend(differ(frames, &self.frames));
            change = InputChange::Frames(changed);
            self.frames = frames.to_vec();
        }
        if self.layout_generation != layout_generation || self.viewport != Some(viewport) {
            self.layout_generation = layout_generation;
            self.viewport = Some(viewport);
            change = InputChange::All;
        }
        change
    }
}
