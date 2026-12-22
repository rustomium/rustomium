//! Layout geometry for `IntersectionObserver` and `ResizeObserver` (the
//! embedder side of `rustomium_bindings::observers`).
//!
//! The rendering steps ask once per observer: [`Engine::intersections`]
//! measures its targets with one walk of each laid-out document involved
//! ([`rustomium_layout::FragmentTree::observed_boxes`], the same fragments
//! and transforms `getBoundingClientRect()` reads) and runs
//! IntersectionObserver "compute the intersection": the target's border
//! box, clipped by the overflow clips of its containing-block chain (grown
//! by `scrollMargin` for scroll containers), by each frame's viewport on
//! the way up to the top-level document (implicit root), and finally by
//! the root intersection rectangle (grown by `rootMargin`). The layout is
//! the frame's: these queries force one only when it is stale.

use std::collections::{HashMap, HashSet};

use rustomium_bindings::view::{
    BoxSizes, IntersectionGeometry, IntersectionQuery, IntersectionRoot, MarginLength, RectF,
};
use rustomium_dom::{Dom, NodeId};
use rustomium_layout::{ObservedBox, Rect};

use crate::engine::Engine;

/// The observed boxes of one document and of the frames below it.
pub(crate) struct Observed {
    /// The nodes asked for (top level only).
    requested: HashSet<NodeId>,
    document: NodeId,
    boxes: HashMap<NodeId, ObservedBox>,
    scroll: (f32, f32),
    viewport: (f32, f32),
    scale: f32,
    /// Frames holding observed nodes: (frame element, their boxes).
    frames: Vec<(NodeId, Observed)>,
}

/// Walks `engine`'s layout (and its frames') for `nodes`.
fn observe(engine: &mut Engine, dom: &Dom, document: NodeId, nodes: &[NodeId]) -> Observed {
    let mut mine: HashSet<NodeId> = HashSet::new();
    let mut nested: Vec<NodeId> = Vec::new();
    for &n in nodes {
        if !dom.contains(n) {
            continue;
        }
        if dom.node_document(n) == document {
            mine.insert(n);
        } else {
            nested.push(n);
        }
    }
    let mut per_frame: Vec<(NodeId, Vec<NodeId>)> = Vec::new();
    if !nested.is_empty() {
        engine.sync_frame_engines(dom, document, 0);
        for n in nested {
            let d = dom.node_document(n);
            let frame = engine
                .children
                .iter()
                .find(|(_, c)| c.document == d || c.engine.contains_document(d))
                .map(|(k, _)| *k);
            let Some(frame) = frame else { continue };
            mine.insert(frame);
            match per_frame.iter_mut().find(|(f, _)| *f == frame) {
                Some((_, list)) => list.push(n),
                None => per_frame.push((frame, vec![n])),
            }
        }
    }
    let boxes = engine
        .ensure_layout(dom, document)
        .observed_boxes(dom, &mine);
    let mut frames = Vec::new();
    for (frame, list) in per_frame {
        if let Some(child) = engine.children.get_mut(&frame) {
            let doc = child.document;
            frames.push((frame, observe(&mut child.engine, dom, doc, &list)));
        }
    }
    Observed {
        requested: nodes.iter().copied().collect(),
        document,
        boxes,
        scroll: engine.scroll,
        viewport: (engine.viewport.width, engine.viewport.height),
        scale: engine.viewport.scale,
        frames,
    }
}

/// Edge-inclusive intersection: `None` if the rectangles are disjoint,
/// a zero-area rectangle if they only touch.
fn inclusive(a: Rect, b: Rect) -> Option<Rect> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = a.right().min(b.right());
    let y1 = a.bottom().min(b.bottom());
    (x1 >= x0 && y1 >= y0).then(|| Rect::new(x0, y0, x1 - x0, y1 - y0))
}

/// `r` grown by margins (top, right, bottom, left); percentages of `r`'s
/// width (left, right) and height (top, bottom).
fn grow(r: Rect, m: &[MarginLength; 4]) -> Rect {
    let v = |l: MarginLength, basis: f32| {
        if l.percent {
            (l.value as f32) * basis / 100.0
        } else {
            l.value as f32
        }
    };
    let (top, right, bottom, left) = (
        v(m[0], r.height),
        v(m[1], r.width),
        v(m[2], r.height),
        v(m[3], r.width),
    );
    Rect::new(
        r.x - left,
        r.y - top,
        (r.width + left + right).max(0.0),
        (r.height + top + bottom).max(0.0),
    )
}

fn rect_f(r: Rect) -> RectF {
    RectF {
        x: f64::from(r.x),
        y: f64::from(r.y),
        width: f64::from(r.width),
        height: f64::from(r.height),
    }
}

impl Observed {
    /// A rectangle of this document in its viewport coordinates.
    fn client(&self, r: Rect) -> Rect {
        r.translate(-self.scroll.0, -self.scroll.1)
    }

    /// Clips `rect` (viewport coordinates) by the overflow clips of `b`'s
    /// containing-block chain, up to (not including) `stop`.
    fn clip_chain(
        &self,
        b: &ObservedBox,
        mut rect: Rect,
        stop: Option<NodeId>,
        scroll_margin: &[MarginLength; 4],
    ) -> Option<Rect> {
        for a in &b.ancestors {
            if stop.is_some() && a.node == stop {
                break;
            }
            if let Some(c) = a.clip {
                let mut c = self.client(c);
                if a.scroll_container {
                    c = grow(c, scroll_margin);
                }
                rect = inclusive(rect, c)?;
            }
        }
        Some(rect)
    }

    /// The observed boxes of document `doc` (this one or a frame's).
    fn of_document(&self, doc: NodeId) -> Option<&Observed> {
        if self.document == doc {
            return Some(self);
        }
        self.frames.iter().find_map(|(_, f)| f.of_document(doc))
    }

    /// For the implicit root: the target's rectangle (its document's
    /// viewport coordinates), the part of it left after the clips of its
    /// document and of every frame up to this document (this document's
    /// viewport coordinates, not clipped by this viewport), and the offset
    /// from the target's coordinates to this document's.
    fn up(
        &self,
        target: NodeId,
        scroll_margin: &[MarginLength; 4],
    ) -> Option<(Rect, Option<Rect>, (f32, f32))> {
        // `boxes` holds nodes of this document only (targets and frame
        // elements); the frames' nodes are in their own `Observed`.
        if let Some(b) = self.boxes.get(&target) {
            let r = self.client(b.border_box);
            return Some((r, self.clip_chain(b, r, None, scroll_margin), (0.0, 0.0)));
        }
        for (frame, child) in &self.frames {
            let Some((r, clipped, off)) = child.up(target, scroll_margin) else {
                continue;
            };
            let Some(fb) = self.boxes.get(frame) else {
                return Some((r, None, off));
            };
            let content = self.client(fb.content_box);
            let viewport = Rect::new(0.0, 0.0, child.viewport.0, child.viewport.1);
            let clipped = clipped
                .and_then(|c| inclusive(c, viewport))
                .map(|c| c.translate(content.x, content.y))
                .and_then(|c| self.clip_chain(fb, c, None, scroll_margin));
            return Some((r, clipped, (off.0 + content.x, off.1 + content.y)));
        }
        None
    }

    /// The root intersection rectangle of this document's viewport.
    fn viewport_root(&self, margin: Option<&[MarginLength; 4]>) -> Rect {
        let r = Rect::new(0.0, 0.0, self.viewport.0, self.viewport.1);
        match margin {
            Some(m) => grow(r, m),
            None => r,
        }
    }
}

impl std::fmt::Debug for Observed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Observed")
            .field("document", &self.document)
            .field("boxes", &self.boxes.len())
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// Starts an observation step: measures `nodes` (all the targets and
    /// roots of the step's observers) with one walk, for the
    /// [`Engine::intersections`] calls until [`Engine::end_observation`].
    pub(crate) fn begin_observation(&mut self, dom: &Dom, document: NodeId, nodes: &[NodeId]) {
        self.observation = Some(observe(self, dom, document, nodes));
    }

    /// Ends the observation step.
    pub(crate) fn end_observation(&mut self) {
        self.observation = None;
    }

    /// IntersectionObserver geometry of `query`'s targets (see the module
    /// docs), for the page's document `document`.
    pub(crate) fn intersections(
        &mut self,
        dom: &Dom,
        document: NodeId,
        query: &IntersectionQuery,
    ) -> Vec<IntersectionGeometry> {
        let mut nodes = query.targets.clone();
        match query.root {
            IntersectionRoot::Element(r) => nodes.push(r),
            IntersectionRoot::Document(_) | IntersectionRoot::Implicit => {}
        }
        // The step's walk, when it measured these nodes.
        let (all, cached) = match self.observation.take() {
            Some(o) if nodes.iter().all(|n| o.requested.contains(n)) => (o, true),
            other => {
                self.observation = other;
                (observe(self, dom, document, &nodes), false)
            }
        };
        let sm = &query.scroll_margin;
        // An out-of-process iframe: the implicit root is the tab's
        // viewport, of which the browser says what shows (this viewport's
        // coordinates; `None`: nothing).
        let frame_root = self
            .frame_visibility
            .map(|v| v.map(|r| r.translate(-all.scroll.0, -all.scroll.1)));
        let out = query
            .targets
            .iter()
            .enumerate()
            .map(|(i, &t)| {
                let same_origin = query.same_origin.get(i).copied().unwrap_or(false);
                let target_doc = dom.node_document(t);
                let mut g = IntersectionGeometry::default();
                let mut rendered = false;
                match query.root {
                    IntersectionRoot::Implicit if frame_root.is_some() => {
                        // The top-level document is in another process
                        // (and of another origin): no root bounds, no
                        // rootMargin.
                        let root = frame_root.flatten();
                        if let Some((r, clipped, off)) = all.up(t, sm) {
                            g.target = rect_f(r);
                            rendered = true;
                            g.intersection = clipped
                                .zip(root)
                                .and_then(|(c, root)| inclusive(c, root))
                                .map(|c| rect_f(c.translate(-off.0, -off.1)));
                        }
                    }
                    IntersectionRoot::Implicit => {
                        let root = all.viewport_root(same_origin.then_some(&query.root_margin));
                        if same_origin {
                            g.root_bounds = Some(rect_f(root));
                        }
                        if let Some((r, clipped, off)) = all.up(t, sm) {
                            g.target = rect_f(r);
                            rendered = true;
                            g.intersection = clipped
                                .and_then(|c| inclusive(c, root))
                                .map(|c| rect_f(c.translate(-off.0, -off.1)));
                        }
                    }
                    IntersectionRoot::Document(d) => {
                        let Some(o) = all.of_document(d) else {
                            return g;
                        };
                        let root = o.viewport_root(Some(&query.root_margin));
                        g.root_bounds = Some(rect_f(root));
                        let t_obs = all.of_document(target_doc);
                        if let Some(b) = t_obs.and_then(|to| to.boxes.get(&t).map(|b| (to, b))) {
                            let (to, b) = b;
                            let r = to.client(b.border_box);
                            g.target = rect_f(r);
                            rendered = true;
                            if target_doc == d {
                                g.intersection = o
                                    .clip_chain(b, r, None, sm)
                                    .and_then(|c| inclusive(c, root))
                                    .map(rect_f);
                            }
                        }
                    }
                    IntersectionRoot::Element(e) => {
                        let root_doc = dom.node_document(e);
                        let Some(o) = all.of_document(root_doc) else {
                            return g;
                        };
                        let root = o.boxes.get(&e).map(|rb| {
                            let r = if rb.clips_overflow {
                                rb.padding_box
                            } else {
                                rb.border_box
                            };
                            grow(o.client(r), &query.root_margin)
                        });
                        g.root_bounds = Some(rect_f(root.unwrap_or_default()));
                        let t_obs = all.of_document(target_doc);
                        if let Some((to, b)) =
                            t_obs.and_then(|to| to.boxes.get(&t).map(|b| (to, b)))
                        {
                            let r = to.client(b.border_box);
                            g.target = rect_f(r);
                            rendered = true;
                            let in_chain = b.ancestors.iter().any(|a| a.node == Some(e));
                            if let (Some(root), true, true) =
                                (root, root_doc == target_doc, in_chain)
                            {
                                g.intersection = o
                                    .clip_chain(b, r, Some(e), sm)
                                    .and_then(|c| inclusive(c, root))
                                    .map(rect_f);
                            }
                        }
                    }
                }
                // A target that is not rendered reports empty root bounds.
                if !rendered && g.root_bounds.is_some() {
                    g.root_bounds = Some(RectF::default());
                }
                g
            })
            .collect();
        if cached {
            self.observation = Some(all);
        }
        out
    }

    /// ResizeObserver box sizes of `nodes` (`None`: no box, or an inline
    /// box, which has no size of its own).
    pub(crate) fn box_sizes(
        &mut self,
        dom: &Dom,
        document: NodeId,
        nodes: &[NodeId],
    ) -> Vec<Option<BoxSizes>> {
        let all = observe(self, dom, document, nodes);
        nodes
            .iter()
            .map(|&n| {
                let o = all.of_document(dom.node_document(n))?;
                let b = o.boxes.get(&n).filter(|b| !b.inline)?;
                let c = b.layout_content;
                let s = o.scale;
                let snap = |v: f32| f64::from((v * s).round());
                Some(BoxSizes {
                    border: (
                        f64::from(b.layout_border_size.width),
                        f64::from(b.layout_border_size.height),
                    ),
                    content: RectF {
                        x: f64::from(b.padding_left_top.x),
                        y: f64::from(b.padding_left_top.y),
                        width: f64::from(c.width),
                        height: f64::from(c.height),
                    },
                    device_content: (
                        snap(c.x + c.width) - snap(c.x),
                        snap(c.y + c.height) - snap(c.y),
                    ),
                })
            })
            .collect()
    }
}
