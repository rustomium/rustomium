//! Where scroll and view progress timelines stand
//! (<https://drafts.csswg.org/scroll-animations-1/>): found from the
//! styles and the fragments of the last layout, for the animations of
//! [`rustomium_style::timeline::Timeline`] attached to them.
//!
//! They are sampled at each frame after something scrolled or was laid out
//! ([`Engine::timelines_moved`]), and after a frame's layout: when that
//! changes an effect, styles and layout run once more. Documents without such
//! animations only pay for the question whether there are any.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rustomium_dom::{Dom, NodeId};
use rustomium_layout::{ObservedBox, Rect, ScrollContainer};
use rustomium_style::computed::{ComputedValues, LengthPercentage, StyleLookup as _, WritingMode};
use rustomium_style::scroll_timeline::{
    Axis, Declared, Inset, Progress, Scroller, TimelineRef, ViewEdges,
};
use rustomium_style::timeline::{AnimKey, TimelineSource};

use crate::animations::layout_pseudo;
use crate::engine::Engine;

/// The elements that declare timelines or scope their names, in tree
/// order, as of a layout.
#[derive(Debug, Default)]
pub(crate) struct Names {
    layout: Option<u64>,
    at: Vec<NodeId>,
}

/// A timeline with its elements found.
#[derive(Debug, Clone)]
pub(crate) enum Found {
    /// The scroll container (`None`: the document) of a scroll timeline.
    Scroll(Option<NodeId>, Axis),
    /// The subject of a view timeline.
    View(AnimKey, Axis, Inset<LengthPercentage>),
}

/// A scroller's state along both axes.
struct Port {
    /// The scrollport, in tree coordinates.
    rect: Rect,
    max: (f32, f32),
    offset: (f32, f32),
    /// Top, right, bottom, left.
    padding: [f32; 4],
    vertical: bool,
}

impl Port {
    /// Whether `axis` is the horizontal one.
    fn horizontal(&self, axis: Axis) -> bool {
        match axis {
            Axis::X => true,
            Axis::Y => false,
            Axis::Block => self.vertical,
            Axis::Inline => !self.vertical,
        }
    }

    fn along(&self, axis: Axis) -> (f64, f64) {
        let h = self.horizontal(axis);
        let pick = |v: (f32, f32)| f64::from(if h { v.0 } else { v.1 });
        (pick(self.offset), pick(self.max))
    }
}

impl Engine {
    /// What the timelines' places follow from.
    fn timeline_inputs(&self) -> (u64, u64, (f32, f32)) {
        (self.layout_count, self.element_scroll_epoch(), self.scroll)
    }

    /// Whether an animation on a progress timeline waits for a frame:
    /// something scrolled, or was laid out, since they were sampled.
    pub(crate) fn timelines_moved(&self) -> bool {
        let timeline = self.timeline.borrow();
        timeline.has_attached(true)
            || self.timelines_sampled != Some(self.timeline_inputs())
                && timeline.has_attached(false)
    }

    /// Samples the progress timelines of the running animations on the
    /// current layout. Returns whether one moved.
    pub(crate) fn sample_timelines(&mut self, dom: &Dom, document: NodeId) -> bool {
        let attached = self.timeline.borrow().attached();
        self.timelines_sampled = Some(self.timeline_inputs());
        if attached.is_empty() {
            return false;
        }
        let wanted: Vec<(AnimKey, TimelineSource)> =
            attached.iter().map(|(_, k, s)| (*k, s.clone())).collect();
        let at = self.progress_of(dom, document, &wanted);
        let at: Vec<_> = attached.iter().map(|(id, ..)| *id).zip(at).collect();
        self.timeline.borrow_mut().set_progress(&at)
    }

    /// Where a timeline stands (for scripts; forces layout).
    pub(crate) fn timeline_progress(
        &mut self,
        dom: &Dom,
        document: NodeId,
        source: TimelineSource,
    ) -> Option<Progress> {
        let node = match &source {
            TimelineSource::Scroll(n, _) => (*n)?,
            TimelineSource::View(n, ..) => *n,
            TimelineSource::Css(_) => return None,
        };
        if !dom.contains(node) {
            return None;
        }
        let doc = dom.node_document(node);
        if doc != document
            && let Some((engine, _)) = self.frame_engine(dom, document, doc)
        {
            return engine.timeline_progress(dom, doc, source);
        }
        self.ensure_layout(dom, document);
        self.progress_of(dom, document, &[((node, None), source)])
            .pop()
            .flatten()
    }

    /// The scroll container a script's `scroll(nearest)` finds, or a view
    /// timeline's subject scrolls in (`None`: the document).
    pub(crate) fn nearest_scroller(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
    ) -> Option<NodeId> {
        self.ensure_layout(dom, document);
        let boxes = self
            .last_layout()?
            .observed_boxes(dom, &HashSet::from([node]));
        boxes.get(&node).and_then(scroller_of)
    }

    /// The styles of `node`.
    fn style_at(&self, node: NodeId) -> Option<&Arc<ComputedValues>> {
        Some(&self.styles()?.element_styles(node)?.primary)
    }

    fn progress_of(
        &mut self,
        dom: &Dom,
        document: NodeId,
        wanted: &[(AnimKey, TimelineSource)],
    ) -> Vec<Option<Progress>> {
        let found = self.find_timelines(dom, document, wanted);
        found.into_iter().map(|(_, p)| p).collect()
    }

    /// The timelines themselves and where they stand.
    pub(crate) fn find_timelines(
        &mut self,
        dom: &Dom,
        document: NodeId,
        wanted: &[(AnimKey, TimelineSource)],
    ) -> Vec<(Option<Found>, Option<Progress>)> {
        let by_name = |s: &TimelineSource| matches!(s, TimelineSource::Css(TimelineRef::Named(_)));
        if self.timeline_names.layout != Some(self.layout_count)
            && wanted.iter().any(|(_, s)| by_name(s))
        {
            self.timeline_names = Names {
                layout: Some(self.layout_count),
                at: dom
                    .descendants(document)
                    .chain(shadow_descendants(dom, document))
                    .filter(|&n| {
                        self.style_at(n)
                            .is_some_and(|s| !s.scroll.timelines.is_empty())
                    })
                    .collect(),
            };
        }
        let Some(tree) = self.last_layout() else {
            return vec![(None, None); wanted.len()];
        };
        let root = dom.document_element(document);
        // The elements first: one walk of the tree for all their boxes.
        let mut found: Vec<Option<Found>> = Vec::with_capacity(wanted.len());
        let mut nearest: Vec<(usize, AnimKey)> = Vec::new();
        for (i, (key, source)) in wanted.iter().enumerate() {
            found.push(match source {
                TimelineSource::Css(t) => match t {
                    TimelineRef::Auto | TimelineRef::None => None,
                    TimelineRef::Named(name) => self.named_timeline(dom, key.0, name, root),
                    TimelineRef::Scroll(Scroller::Root, a) => Some(Found::Scroll(None, *a)),
                    TimelineRef::Scroll(Scroller::Own, a) => {
                        Some(Found::Scroll(Some(key.0).filter(|n| Some(*n) != root), *a))
                    }
                    TimelineRef::Scroll(Scroller::Nearest, a) => {
                        nearest.push((i, *key));
                        Some(Found::Scroll(None, *a))
                    }
                    TimelineRef::View(a, inset) => Some(Found::View(*key, *a, inset.clone())),
                },
                TimelineSource::Scroll(None, _) => None,
                TimelineSource::Scroll(Some(n), a) => {
                    Some(Found::Scroll(Some(*n).filter(|n| Some(*n) != root), *a))
                }
                TimelineSource::View(n, a, inset) => {
                    Some(Found::View((*n, None), *a, inset.clone()))
                }
            });
        }
        let nodes: HashSet<NodeId> = nearest
            .iter()
            .map(|(_, k)| k.0)
            .chain(found.iter().filter_map(|f| match f {
                Some(Found::View(k, ..)) => Some(k.0),
                _ => None,
            }))
            .filter(|&n| dom.contains(n))
            .collect();
        let boxes = tree.observed_boxes(dom, &nodes);
        // (A pseudo-element's box is inside its element's.)
        let scroller = |key: AnimKey| {
            let b = boxes.get(&key.0)?;
            Some(if key.1.is_some() && b.scroll_container {
                Some(key.0).filter(|n| Some(*n) != root)
            } else {
                scroller_of(b)
            })
        };
        for (i, key) in nearest {
            match (&mut found[i], scroller(key)) {
                (Some(Found::Scroll(at, _)), Some(s)) => *at = s,
                // (An element without a box animates nothing.)
                (f, None) => *f = None,
                _ => {}
            }
        }
        let containers: HashMap<NodeId, ScrollContainer> =
            if found.iter().flatten().any(|f| match f {
                Found::Scroll(n, _) => n.is_some(),
                Found::View(k, ..) => scroller(*k).flatten().is_some(),
            }) {
                rustomium_layout::scroll_containers(tree)
                    .into_iter()
                    .map(|c| (c.node, c))
                    .collect()
            } else {
                HashMap::new()
            };
        let port = |scroller: Option<NodeId>| match scroller {
            Some(n) => {
                let c = containers.get(&n)?;
                Some(Port {
                    rect: c.scrollport,
                    max: c.max,
                    offset: c.offset,
                    padding: c.scroll_padding,
                    vertical: self.is_vertical(Some(n)),
                })
            }
            None => {
                let size = tree.document_size();
                let (w, h) = (self.viewport.width, self.viewport.height);
                Some(Port {
                    rect: Rect::new(self.scroll.0, self.scroll.1, w, h),
                    max: ((size.width - w).max(0.0), (size.height - h).max(0.0)),
                    offset: self.scroll,
                    padding: root
                        .and_then(|r| self.style_at(r))
                        .map_or([0.0; 4], |s| s.scroll.padding_px(w, h)),
                    vertical: self.is_vertical(root),
                })
            }
        };
        let place = |f: &Found| match f {
            Found::Scroll(node, axis) => {
                let (offset, max) = port(*node)?.along(*axis);
                // Without a scroll range the timeline is inactive.
                (max > 0.0).then_some(Progress {
                    offset,
                    range: (0.0, max),
                    limits: (0.0, max),
                    view: None,
                })
            }
            Found::View(key, axis, inset) => {
                let subject = match key.1 {
                    None => boxes.get(&key.0)?.layout_border,
                    Some(p) => tree.pseudo_box(key.0, layout_pseudo(Some(p))??)?,
                };
                view_progress(&port(scroller(*key)?)?, subject, *axis, inset)
            }
        };
        let at: Vec<Option<Progress>> = found.iter().map(|f| f.as_ref().and_then(place)).collect();
        found.into_iter().zip(at).collect()
    }

    fn is_vertical(&self, node: Option<NodeId>) -> bool {
        node.and_then(|n| self.style_at(n))
            .is_some_and(|s| s.writing_mode != WritingMode::HorizontalTb)
    }

    /// The timeline `name` that `node` sees: of itself or its nearest
    /// ancestor that declares it, else the last one in tree order. An
    /// element with the name in `timeline-scope` bounds the search, and
    /// hides the timelines inside it from outside.
    ///
    /// <https://drafts.csswg.org/scroll-animations-1/#timeline-scoping>
    fn named_timeline(
        &self,
        dom: &Dom,
        node: NodeId,
        name: &str,
        root: Option<NodeId>,
    ) -> Option<Found> {
        let declared = |n: NodeId| self.style_at(n)?.scroll.timelines.find(name);
        let scopes = |n: NodeId| {
            self.style_at(n)
                .is_some_and(|s| s.scroll.timelines.scopes(name))
        };
        let up = |n: NodeId| std::iter::successors(Some(n), |&n| dom.flat_tree_parent(n));
        let mut own = None;
        let mut scope = None;
        for n in up(node) {
            own = declared(n).map(|t| (n, t));
            if own.is_some() {
                break;
            }
            if scopes(n) {
                scope = Some(n);
                break;
            }
        }
        let (node, timeline) = own.or_else(|| {
            self.timeline_names.at.iter().rev().find_map(|&n| {
                let t = declared(n)?;
                // The nearest scope around it is the one searched.
                let around = up(n).find(|&a| scopes(a));
                (around == scope).then_some((n, t))
            })
        })?;
        Some(match timeline {
            Declared::Scroll(a) => Found::Scroll(Some(node).filter(|n| Some(*n) != root), a),
            Declared::View(a, inset) => Found::View((node, None), a, inset),
        })
    }
}

/// The nodes of the shadow trees under `document`.
fn shadow_descendants(dom: &Dom, document: NodeId) -> Vec<NodeId> {
    let mut out = Vec::new();
    let mut roots = vec![document];
    while let Some(r) = roots.pop() {
        for n in dom.descendants(r) {
            if let Some(s) = dom.shadow_root(n) {
                out.extend(dom.descendants(s));
                roots.push(s);
            }
        }
    }
    out
}

/// The nearest scroll container a box scrolls in (`None`: the document).
fn scroller_of(b: &ObservedBox) -> Option<NodeId> {
    b.ancestors
        .iter()
        .find(|a| a.scroll_container)
        .and_then(|a| a.node)
}

/// A view progress timeline of a subject with border box `subject`.
///
/// <https://drafts.csswg.org/scroll-animations-1/#view-progress-timelines>
fn view_progress(
    port: &Port,
    subject: Rect,
    axis: Axis,
    inset: &Inset<LengthPercentage>,
) -> Option<Progress> {
    let (offset, max) = port.along(axis);
    let [top, right, bottom, left] = port.padding;
    let (at, size, start, length, auto) = if port.horizontal(axis) {
        (
            subject.x,
            subject.width,
            port.rect.x,
            port.rect.width,
            (left, right),
        )
    } else {
        (
            subject.y,
            subject.height,
            port.rect.y,
            port.rect.height,
            (top, bottom),
        )
    };
    let resolve = |v: Option<LengthPercentage>, auto: f32| {
        f64::from(v.map_or(auto, |v| v.px + v.fraction * length))
    };
    let (before, after) = (resolve(inset.0, auto.0), resolve(inset.1, auto.1));
    // The subject in the scrolled contents.
    let first = f64::from(at - start) + offset;
    let last = first + f64::from(size);
    let end = f64::from(length) - after;
    let view = ViewEdges {
        enter: (first - end, last - end),
        leave: (first - before, last - before),
    };
    Some(Progress {
        offset,
        range: (view.enter.0, view.leave.1),
        limits: (0.0, max),
        view: Some(view),
    })
}
