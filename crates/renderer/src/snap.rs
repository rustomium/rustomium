//! Scroll snapping of the document's snap containers (CSS Scroll Snap 1;
//! see [`rustomium_layout::scroll_snap`]): programmatic and user scrolls
//! end at snap positions, and containers snap again after each layout to
//! the areas they were snapped to (or to the closest position).

use rustomium_dom::{Dom, NodeId};
use rustomium_layout::scroll_snap::{self, SnapContainer, SnapIntent, Snapped};
use rustomium_style::computed::StyleLookup;

use crate::engine::Engine;

/// The areas a snap container is snapped to (horizontally, vertically).
pub(crate) type SnapTargets = (Option<NodeId>, Option<NodeId>);

impl Engine {
    /// The snap container `node` (`None`: the viewport) of the current
    /// layout with its current scroll offset, if it is one (forces
    /// layout).
    pub(crate) fn snap_container(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: Option<NodeId>,
    ) -> Option<(SnapContainer, (f32, f32))> {
        match node {
            Some(node) => {
                let tree = self.ensure_layout(dom, document);
                let c = rustomium_layout::scroll_containers(tree)
                    .into_iter()
                    .find(|c| c.node == node)?;
                c.snap_type.axis?;
                let origin = c.scrollport.origin();
                let areas = scroll_snap::snap_areas(tree, Some(node), origin, c.offset);
                let container = SnapContainer {
                    port: (c.scrollport.width, c.scrollport.height),
                    padding: c.scroll_padding,
                    max: c.max,
                    axes: c.snap_type.axes(),
                    mandatory: c.snap_type.mandatory,
                    areas,
                };
                Some((container, c.offset))
            }
            None => {
                let size = self.document_size(dom, document);
                let root = dom.document_element(document)?;
                let style = self.styles()?.element_styles(root)?.primary.clone();
                let snap_type = style.scroll.snap_type;
                snap_type.axis?;
                let (w, h) = (self.viewport.width, self.viewport.height);
                let tree = self.ensure_layout(dom, document);
                let areas =
                    scroll_snap::snap_areas(tree, None, rustomium_layout::Point::ZERO, (0.0, 0.0));
                let container = SnapContainer {
                    port: (w, h),
                    padding: style.scroll.padding_px(w, h),
                    max: ((size.width - w).max(0.0), (size.height - h).max(0.0)),
                    axes: snap_type.axes(),
                    mandatory: snap_type.mandatory,
                    areas,
                };
                Some((container, self.scroll))
            }
        }
    }

    /// Where a scroll of `node` (`None`: the document) to `(x, y)` ends
    /// after snapping (`(x, y)` itself, clamped, when it is no snap
    /// container); records the areas snapped to.
    pub(crate) fn snap_position(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: Option<NodeId>,
        x: f32,
        y: f32,
        intent: SnapIntent,
    ) -> (f32, f32) {
        if let Some(n) = node {
            // Nodes of frame documents snap in the frame's engine.
            let doc = dom.node_document(n);
            if doc != document
                && let Some((engine, _)) = self.frame_engine(dom, document, doc)
            {
                return engine.snap_position(dom, doc, node, x, y, intent);
            }
        }
        let fix = |v: f32| if v.is_finite() { v } else { 0.0 };
        let (x, y) = (fix(x), fix(y));
        match self.snap_container(dom, document, node) {
            Some((c, from)) => {
                let s = scroll_snap::snap(&c, from, (x, y), intent);
                self.snap_targets.insert(node, s.targets);
                s.offset
            }
            None => match node {
                None => self.clamp_scroll(dom, document, x, y),
                Some(_) => (x, y),
            },
        }
    }

    /// Snaps the snap containers again after a new layout: to the areas
    /// they were snapped to if those still are snap areas, else to the
    /// snap position closest to where they are (CSS Scroll Snap 1 §6.3).
    pub(crate) fn resnap_after_layout(&mut self, dom: &Dom, document: NodeId) {
        let Some(tree) = self.last_layout() else {
            return;
        };
        if !tree
            .root
            .children
            .has(rustomium_layout::FragmentKinds::SNAP_AREAS)
        {
            self.snap_targets.clear();
            return;
        }
        let containers: Vec<NodeId> = rustomium_layout::scroll_containers(tree)
            .into_iter()
            .filter(|c| c.snap_type.axis.is_some())
            .map(|c| c.node)
            .collect();
        self.snap_targets
            .retain(|k, _| k.is_none() || k.is_some_and(|n| containers.contains(&n)));
        for node in containers {
            let Some((c, _)) = self.snap_container(dom, document, Some(node)) else {
                continue;
            };
            let current = self
                .element_scroll
                .get(&node)
                .copied()
                .unwrap_or((0.0, 0.0));
            let current = (current.0.clamp(0.0, c.max.0), current.1.clamp(0.0, c.max.1));
            let s = self.resnapped(&c, Some(node), current);
            self.snap_targets.insert(Some(node), s.targets);
            if s.offset != current {
                self.set_element_scroll(node, s.offset);
            }
        }
        if let Some((c, current)) = self.snap_container(dom, document, None) {
            let current = (current.0.clamp(0.0, c.max.0), current.1.clamp(0.0, c.max.1));
            let s = self.resnapped(&c, None, current);
            self.snap_targets.insert(None, s.targets);
            if s.offset != self.scroll {
                self.scroll = s.offset;
                self.root_snapped = Some(s.offset);
            }
        }
    }

    fn resnapped(&self, c: &SnapContainer, node: Option<NodeId>, current: (f32, f32)) -> Snapped {
        let kept = self.snap_targets.get(&node).copied();
        kept.and_then(|t| scroll_snap::resnap_to(c, current, t))
            .unwrap_or_else(|| scroll_snap::snap(c, current, current, SnapIntent::End))
    }

    /// The document scroll offset a re-snap moved the document to since
    /// the last call (the browser is to be told).
    pub(crate) fn take_root_snap(&mut self) -> Option<(f32, f32)> {
        self.root_snapped.take()
    }
}

impl Engine {
    /// The scrolling values of `node` (see
    /// [`rustomium_script::ViewHost::scroll_style`]; forces layout).
    pub(crate) fn scroll_style(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: NodeId,
    ) -> Option<rustomium_script::ScrollStyle> {
        if !dom.contains(node) {
            return None;
        }
        let doc = dom.node_document(node);
        if doc != document
            && let Some((engine, _)) = self.frame_engine(dom, document, doc)
        {
            return engine.scroll_style(dom, doc, node);
        }
        let tree = self.ensure_layout(dom, document);
        let port = rustomium_layout::scroll_containers(tree)
            .into_iter()
            .find(|c| c.node == node)
            .map(|c| (c.scrollport.width, c.scrollport.height));
        let (w, h) = port.unwrap_or((self.viewport.width, self.viewport.height));
        let style = self.styles()?.element_styles(node)?.primary.clone();
        let s = &style.scroll;
        let m = s.margin;
        Some(rustomium_script::ScrollStyle {
            padding: s.padding_px(w, h).map(f64::from),
            margin: [m.top, m.right, m.bottom, m.left].map(f64::from),
            smooth: s.behavior == rustomium_style::scroll_snap::ScrollBehavior::Smooth,
            container: port.is_some(),
        })
    }
}

/// The snapping a script's scroll asks for.
pub(crate) fn intent(snap: rustomium_script::ScrollSnap) -> Option<SnapIntent> {
    match snap {
        rustomium_script::ScrollSnap::None => None,
        rustomium_script::ScrollSnap::End => Some(SnapIntent::End),
        rustomium_script::ScrollSnap::Directional => Some(SnapIntent::Directional),
    }
}

impl Engine {
    /// Where a script's scroll of the document to `(x, y)` ends: clamped,
    /// and snapped as `snap` says.
    pub(crate) fn document_scroll_target(
        &mut self,
        dom: &Dom,
        document: NodeId,
        x: f32,
        y: f32,
        snap: rustomium_script::ScrollSnap,
    ) -> (f32, f32) {
        match intent(snap) {
            Some(i) => self.snap_position(dom, document, None, x, y, i),
            None => self.clamp_scroll(dom, document, x, y),
        }
    }
}

/// [`rustomium_script::ViewHost::snap_position`] of a host's engine.
pub(crate) fn snap_position(
    engine: &std::cell::RefCell<Engine>,
    dom: &Dom,
    document: NodeId,
    node: Option<NodeId>,
    x: f64,
    y: f64,
    snap: rustomium_script::ScrollSnap,
) -> (f64, f64) {
    let mut engine = engine.borrow_mut();
    let (x, y) = (x as f32, y as f32);
    let (x, y) = match node {
        None => engine.document_scroll_target(dom, document, x, y, snap),
        Some(n) => {
            let (x, y) = match intent(snap) {
                Some(i) => engine.snap_position(dom, document, node, x, y, i),
                None => (x, y),
            };
            engine.clamp_element_scroll(dom, document, n, x, y)
        }
    };
    (f64::from(x), f64::from(y))
}

impl Engine {
    /// Snaps the scroll container `node` (`None`: the document) where a
    /// user's scroll left it (CSS Scroll Snap 1 §6.2: once the scroll
    /// settles). Returns the new offset if it moved.
    pub(crate) fn settle_user_scroll(
        &mut self,
        dom: &Dom,
        document: NodeId,
        node: Option<NodeId>,
    ) -> Option<(f32, f32)> {
        let cur = match node {
            None => self.scroll,
            Some(n) => self.element_scroll.get(&n).copied().unwrap_or_default(),
        };
        self.snap_container(dom, document, node)?;
        let to = self.snap_position(dom, document, node, cur.0, cur.1, SnapIntent::End);
        if to == cur {
            return None;
        }
        match node {
            None => self.scroll = to,
            Some(n) => {
                self.scroll_element_to(dom, document, n, to.0, to.1, None);
            }
        }
        Some(to)
    }
}
