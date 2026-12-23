//! Nested browsing contexts (`<iframe>`) in the renderer: layout, paint,
//! hit testing and scrolling of frame documents.
//!
//! Frame documents live in the page's DOM arena (see
//! `rustomium_bindings::frames`); the renderer gives each frame its own
//! [`Engine`] (style, layout and paint state) whose viewport is the
//! iframe's content box. A frame's display list is painted inside that box
//! through the existing replaced-element hook of the painter
//! ([`rustomium_paint::WidgetPainter`], which the paint crate calls for
//! every replaced box): [`FramePainter`] clips to the content box,
//! translates by the box origin minus the frame's scroll offset and
//! appends the child list. No change to layout or paint was needed: an
//! `iframe` already lays out as a replaced box (300×150 by default).
//!
//! Hit testing descends into frames (so clicks and hover reach the frame
//! document's elements, with coordinates translated to the frame's
//! viewport), wheel input over a scrollable frame scrolls the frame, and
//! layout queries from the frame's scripts are answered by its engine.

use std::collections::HashMap;
use std::sync::Arc;

use rustomium_dom::{Dom, NodeId};
use rustomium_gfx::{Affine, Color, DisplayList, Rect as GRect, Shape};
use rustomium_layout::{Fragment, FragmentKinds, FragmentTree, Point, Rect};
use rustomium_paint::WidgetPainter;
use rustomium_style::computed::ComputedValues;

use crate::engine::Engine;

/// What [`FramePainter`] draws for one frame.
#[derive(Debug, Clone)]
pub(crate) struct FramePaint {
    pub(crate) list: Arc<DisplayList>,
    /// The frame document's canvas colour (`None`: transparent).
    pub(crate) background: Option<Color>,
    pub(crate) scroll: (f32, f32),
}

/// One frame's engine and geometry.
#[derive(Debug)]
pub(crate) struct ChildFrame {
    pub(crate) engine: Engine,
    pub(crate) document: NodeId,
    /// The iframe's content box in the parent document's coordinates.
    pub(crate) content: Rect,
    /// Scrollable size of the frame document.
    pub(crate) document_size: (f32, f32),
    /// The parent's style generation last seen (stylesheets).
    pub(crate) parent_generation: u64,
    /// The parent's layout generation (images) the frame engine last
    /// copied: a change of only these relays the frame out without
    /// restyling it.
    pub(crate) parent_layout_generation: u64,
    /// The parent's structure generation (see
    /// [`crate::engine::Engine::invalidate_replaced_sizes`]) last seen.
    pub(crate) parent_structure_generation: u64,
    /// The parent's rules generation (author stylesheets) last copied.
    pub(crate) parent_rules_generation: u64,
}

impl ChildFrame {
    /// Whether the frame document is larger than the frame.
    pub(crate) fn scrollable(&self) -> bool {
        self.document_size.0 > self.content.width + 0.5
            || self.document_size.1 > self.content.height + 0.5
    }

    /// Scrolls by `(dx, dy)`; returns whether the offset changed.
    pub(crate) fn scroll_by(&mut self, dx: f32, dy: f32) -> bool {
        let max_x = (self.document_size.0 - self.content.width).max(0.0);
        let max_y = (self.document_size.1 - self.content.height).max(0.0);
        let (sx, sy) = self.engine.scroll;
        let fix = |v: f32, max: f32| {
            if v.is_finite() {
                v.clamp(0.0, max)
            } else {
                0.0
            }
        };
        let next = (fix(sx + dx, max_x), fix(sy + dy, max_y));
        let changed = next != self.engine.scroll;
        self.engine.scroll = next;
        changed
    }

    /// A point of the parent document in the frame document's
    /// coordinates.
    pub(crate) fn to_local(&self, x: f32, y: f32) -> (f32, f32) {
        let (sx, sy) = self.engine.scroll;
        (x - self.content.x + sx, y - self.content.y + sy)
    }
}

/// Paints frames (and delegates everything else to the form-control
/// painter).
pub(crate) struct FramePainter<'a> {
    pub(crate) inner: &'a dyn WidgetPainter,
    pub(crate) frames: &'a HashMap<NodeId, FramePaint>,
    /// Out-of-process frames: a placeholder for the browser to fill.
    pub(crate) remote: &'a HashMap<NodeId, u64>,
}

impl WidgetPainter for FramePainter<'_> {
    fn paint_widget(
        &self,
        node: NodeId,
        style: &ComputedValues,
        border_box: GRect,
        content_box: GRect,
        list: &mut DisplayList,
    ) -> bool {
        if let Some(&id) = self.remote.get(&node) {
            if !content_box.is_empty() {
                list.remote_frame(id, content_box);
            }
            return true;
        }
        let Some(f) = self.frames.get(&node) else {
            return self
                .inner
                .paint_widget(node, style, border_box, content_box, list);
        };
        if content_box.is_empty() {
            return true;
        }
        if let Some(bg) = f.background {
            list.fill_rect(content_box, bg);
        }
        list.push_clip(Shape::Rect(content_box));
        list.push_transform(Affine::translate(
            content_box.x0 - f.scroll.0,
            content_box.y0 - f.scroll.1,
        ));
        // The frame's sticky boxes stick to its own scroll offset.
        list.push_scroll_offset(rustomium_gfx::Vec2::new(f.scroll.0, f.scroll.1));
        list.push_list(f.list.clone());
        list.pop();
        list.pop();
        list.pop();
        true
    }
}

/// The content boxes (document coordinates) of the replaced boxes of
/// `frames` in `tree`.
pub(crate) fn frame_boxes(tree: &FragmentTree, frames: &[NodeId]) -> HashMap<NodeId, Rect> {
    let mut out = HashMap::new();
    if frames.is_empty() {
        return out;
    }
    // (Only below lists that hold replaced boxes; in tree order from the
    // last fragment.)
    let mut stack: Vec<(&Fragment, Point)> = Vec::new();
    if tree.root.children.has(FragmentKinds::REPLACED) {
        stack.extend(tree.root.children.iter().map(|c| (c, Point::ZERO)));
    }
    while let Some((frag, origin)) = stack.pop() {
        let abs = frag.rect().translate(origin.x, origin.y);
        if let Fragment::Box(b) = frag
            && let Some(n) = b.node
            && b.pseudo.is_none()
            && frames.contains(&n)
            && !out.contains_key(&n)
        {
            let content = abs.deflate(b.border).deflate(b.padding);
            out.insert(n, content);
            if out.len() == frames.len() {
                break;
            }
        }
        if frag.subtree_has(FragmentKinds::REPLACED) {
            for c in frag.children() {
                stack.push((c, abs.origin()));
            }
        }
    }
    out
}

/// The frames whose element is in `document`.
pub(crate) fn frames_of(
    dom: &Dom,
    document: NodeId,
    all: &[(NodeId, NodeId)],
) -> Vec<(NodeId, NodeId)> {
    all.iter()
        .copied()
        .filter(|&(frame, doc)| {
            dom.contains(frame)
                && dom.contains(doc)
                && dom.is_connected(frame)
                && dom.node_document(frame) == document
        })
        .collect()
}
