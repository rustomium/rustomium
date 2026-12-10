//! Scroll snapping (CSS Scroll Snap 1): the snap areas of a snap
//! container and where a scroll of it ends.
//!
//! A snap container is a scroll container (or the viewport, with the
//! root element's `scroll-snap-type`) whose `scroll-snap-type` is not
//! `none`; its snap areas are the boxes with a `scroll-snap-align` whose
//! nearest scroll container it is, grown by their `scroll-margin`. The
//! snapport is the scrollport shrunk by the container's `scroll-padding`.
//! [`snap`] picks the scroll offset a scroll ends at: in each snapping
//! axis the snap position closest to the intended end (or the first
//! `scroll-snap-stop: always` position passed on the way, for scrolls
//! with an intended direction) among the areas visible in the other
//! axis, or the end itself inside an area larger than the snapport.
//! Horizontal writing mode: the inline axis is x.

use rustomium_dom::NodeId;
use rustomium_style::computed::Position;
use rustomium_style::scroll_snap::{ScrollSnapAlign, SnapAlign};

use crate::fragment::{Fragment, FragmentKinds, FragmentList, FragmentTree};
use crate::geom::{Point, Rect};
use crate::scroll::is_scroll_container;

/// Deepest nesting searched (layout already bounds box depth).
const MAX_DEPTH: usize = 4096;

/// A snap area of a snap container.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SnapArea {
    /// The element.
    pub node: NodeId,
    /// Its border box grown by its `scroll-margin`, in the container's
    /// scroll coordinates (relative to the scrollport at scroll offset 0).
    pub rect: Rect,
    /// Its `scroll-snap-align`.
    pub align: ScrollSnapAlign,
    /// `scroll-snap-stop: always`.
    pub stop_always: bool,
}

/// What a scroll intends (CSS Scroll Snap 1 §6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapIntent {
    /// An intended end position (`scrollTo()`, `scrollTop = …`,
    /// `scrollIntoView()`, re-snapping after layout).
    End,
    /// An intended direction and end position (`scrollBy()`, keyboard
    /// and wheel scrolls): only positions past the start in the direction
    /// of the scroll, and no `scroll-snap-stop: always` area is passed.
    Directional,
}

/// A snap container and its areas.
#[derive(Debug, Clone, PartialEq)]
pub struct SnapContainer {
    /// The scrollport size.
    pub port: (f32, f32),
    /// `scroll-padding` (top, right, bottom, left), resolved.
    pub padding: [f32; 4],
    /// The largest scroll offsets.
    pub max: (f32, f32),
    /// Whether it snaps horizontally / vertically.
    pub axes: (bool, bool),
    /// `mandatory` (else `proximity`).
    pub mandatory: bool,
    /// The snap areas, in tree order.
    pub areas: Vec<SnapArea>,
}

/// Where a scroll ends and the areas snapped to in each axis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Snapped {
    /// The scroll offset.
    pub offset: (f32, f32),
    /// The area snapped to horizontally / vertically, if any.
    pub targets: (Option<NodeId>, Option<NodeId>),
}

/// The snap areas of the scroll container `container` (`None`: the
/// viewport, whose scroll coordinates are the document's) of `tree`, in
/// tree order. `origin`: the container's scrollport origin in tree
/// coordinates and its scroll offset (ignored for the viewport).
pub fn snap_areas(
    tree: &FragmentTree,
    container: Option<NodeId>,
    origin: Point,
    offset: (f32, f32),
) -> Vec<SnapArea> {
    let mut out = Vec::new();
    if !tree.root.children.has(FragmentKinds::SNAP_AREAS) {
        return out;
    }
    let shift = match container {
        Some(_) => Point::new(offset.0 - origin.x, offset.1 - origin.y),
        None => Point::ZERO,
    };
    let mut walk = Walk {
        container,
        shift,
        out: &mut out,
    };
    walk.list(&tree.root.children, Point::ZERO, None, 0);
    out
}

struct Walk<'a> {
    container: Option<NodeId>,
    shift: Point,
    out: &'a mut Vec<SnapArea>,
}

impl Walk<'_> {
    /// Walks `children` whose nearest scroll container is `inside`.
    fn list(
        &mut self,
        children: &FragmentList,
        origin: Point,
        inside: Option<NodeId>,
        depth: usize,
    ) {
        if depth > MAX_DEPTH || !children.has(FragmentKinds::SNAP_AREAS) {
            return;
        }
        for c in children {
            let abs = c.rect().translate(origin.x, origin.y);
            let mut inner = inside;
            if let Fragment::Box(b) = c {
                // Fixed boxes do not move with any scroll container.
                if b.style.position == Position::Fixed {
                    continue;
                }
                if inside == self.container
                    && let Some(node) = b.node
                    && b.pseudo.is_none()
                    && !b.style.scroll.snap_align.is_none()
                {
                    let m = &b.style.scroll.margin;
                    let rect = Rect::new(
                        abs.x - m.left + self.shift.x,
                        abs.y - m.top + self.shift.y,
                        (abs.width + m.left + m.right).max(0.0),
                        (abs.height + m.top + m.bottom).max(0.0),
                    );
                    // One area per element (its first box).
                    let split = b.kind == crate::fragment::BoxFragmentKind::Inline;
                    if !split || !self.out.iter().any(|a| a.node == node) {
                        self.out.push(SnapArea {
                            node,
                            rect,
                            align: b.style.scroll.snap_align,
                            stop_always: b.style.scroll.snap_stop_always,
                        });
                    }
                }
                if is_scroll_container(b) {
                    inner = b.node;
                }
            }
            if let Some(list) = c.child_list() {
                self.list(list, abs.origin(), inner, depth + 1);
            }
        }
    }
}

/// The snap position of `area` along one axis, and the range of offsets
/// over which an area larger than the snapport covers it.
struct AxisPos {
    pos: f32,
    covering: Option<(f32, f32)>,
}

/// Axis `x` (else y) values of a container: snapport start (padding),
/// snapport length, scrollport length, largest offset.
#[derive(Clone, Copy)]
struct Axis {
    pad_start: f32,
    len: f32,
    port: f32,
    max: f32,
}

impl SnapContainer {
    fn axis(&self, x: bool) -> Axis {
        let (port, pad_start, pad_end, max) = if x {
            (self.port.0, self.padding[3], self.padding[1], self.max.0)
        } else {
            (self.port.1, self.padding[0], self.padding[2], self.max.1)
        };
        Axis {
            pad_start,
            len: (port - pad_start - pad_end).max(0.0),
            port,
            max,
        }
    }
}

fn area_range(a: &SnapArea, x: bool) -> (f32, f32) {
    if x {
        (a.rect.x, a.rect.x + a.rect.width)
    } else {
        (a.rect.y, a.rect.y + a.rect.height)
    }
}

fn axis_pos(a: &SnapArea, x: bool, ax: Axis) -> Option<AxisPos> {
    let align = if x { a.align.inline } else { a.align.block };
    let (a0, a1) = area_range(a, x);
    let pos = match align {
        SnapAlign::None => return None,
        SnapAlign::Start => a0 - ax.pad_start,
        SnapAlign::End => a1 - ax.pad_start - ax.len,
        SnapAlign::Center => (a0 + a1) / 2.0 - ax.pad_start - ax.len / 2.0,
    };
    let covering =
        (a1 - a0 > ax.len + 0.5).then_some((a0 - ax.pad_start, a1 - ax.pad_start - ax.len));
    Some(AxisPos {
        pos: pos.clamp(0.0, ax.max.max(0.0)),
        covering,
    })
}

/// Whether `a` is visible in the scrollport along the axis other than
/// `x` when scrolled to `cross` there.
fn visible(a: &SnapArea, x: bool, cross: f32, c: &SnapContainer) -> bool {
    let other = c.axis(!x);
    let (a0, a1) = area_range(a, !x);
    a1 >= cross - 0.5 && a0 <= cross + other.port + 0.5
}

/// The offset along one axis (`x` or y) a scroll from `from` to `to`
/// ends at, given the other axis's offset `cross`: the snap position and
/// its area, or `None` when nothing snaps.
fn snap_axis(
    c: &SnapContainer,
    x: bool,
    from: f32,
    to: f32,
    cross: f32,
    intent: SnapIntent,
) -> Option<(f32, Option<NodeId>)> {
    let ax = c.axis(x);
    let dir = to - from;
    let mut best: Option<(f32, NodeId)> = None;
    let mut stop: Option<(f32, NodeId)> = None;
    for a in &c.areas {
        let Some(p) = axis_pos(a, x, ax) else {
            continue;
        };
        if !visible(a, x, cross, c) {
            continue;
        }
        // Inside an area larger than the snapport the scroll may end
        // anywhere.
        if let Some((lo, hi)) = p.covering
            && to >= lo - 0.5
            && to <= hi + 0.5
        {
            return Some((to, Some(a.node)));
        }
        if intent == SnapIntent::Directional && dir.abs() > 0.5 {
            // Only positions past the start, in the scroll's direction.
            if (p.pos - from) * dir.signum() <= 0.5 {
                continue;
            }
            if a.stop_always
                && (p.pos - from).abs() <= (to - from).abs() + 0.5
                && stop.is_none_or(|(s, _)| (p.pos - from).abs() < (s - from).abs())
            {
                stop = Some((p.pos, a.node));
            }
        }
        if best.is_none_or(|(b, _)| (p.pos - to).abs() < (b - to).abs()) {
            best = Some((p.pos, a.node));
        }
    }
    let (pos, node) = stop.or(best)?;
    // Proximity: only snap positions near the end.
    if !c.mandatory && (pos - to).abs() > ax.port / 3.0 {
        return None;
    }
    Some((pos, Some(node)))
}

/// Where a scroll of `c` from `from` to `to` ends (`to` is clamped to
/// the scrollable range first).
pub fn snap(c: &SnapContainer, from: (f32, f32), to: (f32, f32), intent: SnapIntent) -> Snapped {
    let to = (
        to.0.clamp(0.0, c.max.0.max(0.0)),
        to.1.clamp(0.0, c.max.1.max(0.0)),
    );
    let mut out = Snapped {
        offset: to,
        targets: (None, None),
    };
    match c.axes {
        (false, false) => {}
        (true, false) => {
            if let Some((p, n)) = snap_axis(c, true, from.0, to.0, to.1, intent) {
                out.offset.0 = p;
                out.targets.0 = n;
            }
        }
        (false, true) => {
            if let Some((p, n)) = snap_axis(c, false, from.1, to.1, to.0, intent) {
                out.offset.1 = p;
                out.targets.1 = n;
            }
        }
        (true, true) => {
            // The axis whose snap position is closer to the end snaps
            // first; the other then snaps among the areas visible there.
            let sx = snap_axis(c, true, from.0, to.0, to.1, intent);
            let sy = snap_axis(c, false, from.1, to.1, to.0, intent);
            let dx = sx.map_or(f32::INFINITY, |(p, _)| (p - to.0).abs());
            let dy = sy.map_or(f32::INFINITY, |(p, _)| (p - to.1).abs());
            if dx <= dy {
                if let Some((p, n)) = sx {
                    out.offset.0 = p;
                    out.targets.0 = n;
                }
                if let Some((p, n)) = snap_axis(c, false, from.1, to.1, out.offset.0, intent) {
                    out.offset.1 = p;
                    out.targets.1 = n;
                }
            } else {
                if let Some((p, n)) = sy {
                    out.offset.1 = p;
                    out.targets.1 = n;
                }
                if let Some((p, n)) = snap_axis(c, true, from.0, to.0, out.offset.1, intent) {
                    out.offset.0 = p;
                    out.targets.0 = n;
                }
            }
        }
    }
    out
}

/// The offset that keeps the areas of `targets` (horizontally,
/// vertically) snapped after a layout change, if they are still snap
/// areas of `c` in that axis; the other axes keep `current`.
pub fn resnap_to(
    c: &SnapContainer,
    current: (f32, f32),
    targets: (Option<NodeId>, Option<NodeId>),
) -> Option<Snapped> {
    let find = |n: Option<NodeId>, x: bool| -> Option<(f32, NodeId)> {
        let n = n?;
        let a = c.areas.iter().find(|a| a.node == n)?;
        let p = axis_pos(a, x, c.axis(x))?;
        Some((p.pos, n))
    };
    let tx = if c.axes.0 {
        find(targets.0, true)
    } else {
        None
    };
    let ty = if c.axes.1 {
        find(targets.1, false)
    } else {
        None
    };
    if tx.is_none() && ty.is_none() {
        return None;
    }
    let mut out = Snapped {
        offset: current,
        targets: (None, None),
    };
    if let Some((p, n)) = tx {
        out.offset.0 = p;
        out.targets.0 = Some(n);
    }
    if let Some((p, n)) = ty {
        out.offset.1 = p;
        out.targets.1 = Some(n);
    }
    // An axis without a kept target snaps as a scroll to where it is.
    let rest = snap(c, current, out.offset, SnapIntent::End);
    if tx.is_none() && c.axes.0 {
        out.offset.0 = rest.offset.0;
        out.targets.0 = rest.targets.0;
    }
    if ty.is_none() && c.axes.1 {
        out.offset.1 = rest.offset.1;
        out.targets.1 = rest.targets.1;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(id: u64, y: f32, h: f32, block: SnapAlign, stop_always: bool) -> SnapArea {
        SnapArea {
            node: NodeId::from_bits(id),
            rect: Rect::new(0.0, y, 100.0, h),
            align: ScrollSnapAlign {
                block,
                inline: SnapAlign::None,
            },
            stop_always,
        }
    }

    /// A 100x100 vertical snap container with areas of 100px every 100px
    /// (the third with `scroll-snap-stop: always`).
    fn column(mandatory: bool) -> SnapContainer {
        SnapContainer {
            port: (100.0, 100.0),
            padding: [0.0; 4],
            max: (0.0, 400.0),
            axes: (false, true),
            mandatory,
            areas: (0..5)
                .map(|i| area(i + 1, i as f32 * 100.0, 100.0, SnapAlign::Start, i == 2))
                .collect(),
        }
    }

    #[test]
    fn mandatory_snaps_to_the_closest_position() {
        let c = column(true);
        let s = snap(&c, (0.0, 0.0), (0.0, 140.0), SnapIntent::End);
        assert_eq!(s.offset, (0.0, 100.0));
        assert_eq!(s.targets.1, Some(NodeId::from_bits(2)));
        let s = snap(&c, (0.0, 0.0), (0.0, 160.0), SnapIntent::End);
        assert_eq!(s.offset, (0.0, 200.0));
        // Clamped to the scrollable range first.
        let s = snap(&c, (0.0, 0.0), (0.0, 9000.0), SnapIntent::End);
        assert_eq!(s.offset, (0.0, 400.0));
    }

    #[test]
    fn proximity_snaps_only_near_a_position() {
        let mut c = column(false);
        c.areas = vec![area(1, 0.0, 10.0, SnapAlign::Start, false)];
        c.areas.push(area(2, 300.0, 10.0, SnapAlign::Start, false));
        let s = snap(&c, (0.0, 0.0), (0.0, 20.0), SnapIntent::End);
        assert_eq!(s.offset, (0.0, 0.0));
        let s = snap(&c, (0.0, 0.0), (0.0, 150.0), SnapIntent::End);
        assert_eq!(s.offset, (0.0, 150.0));
        assert_eq!(s.targets, (None, None));
    }

    #[test]
    fn scroll_padding_and_alignment_move_the_position() {
        let mut c = column(true);
        c.padding = [20.0, 0.0, 0.0, 0.0];
        c.areas = vec![area(1, 100.0, 50.0, SnapAlign::Start, false)];
        let s = snap(&c, (0.0, 0.0), (0.0, 90.0), SnapIntent::End);
        assert_eq!(s.offset, (0.0, 80.0));
        let mut c = column(true);
        c.areas = vec![area(1, 200.0, 50.0, SnapAlign::Center, false)];
        let s = snap(&c, (0.0, 0.0), (0.0, 0.0), SnapIntent::End);
        assert_eq!(s.offset, (0.0, 175.0));
        c.areas = vec![area(1, 200.0, 50.0, SnapAlign::End, false)];
        let s = snap(&c, (0.0, 0.0), (0.0, 0.0), SnapIntent::End);
        assert_eq!(s.offset, (0.0, 150.0));
    }

    #[test]
    fn directional_scrolls_go_forward_and_stop_at_always() {
        let c = column(true);
        // A small scroll down still reaches the next position.
        let s = snap(&c, (0.0, 0.0), (0.0, 10.0), SnapIntent::Directional);
        assert_eq!(s.offset, (0.0, 100.0));
        // A long one stops at the `always` area.
        let s = snap(&c, (0.0, 0.0), (0.0, 400.0), SnapIntent::Directional);
        assert_eq!(s.offset, (0.0, 200.0));
        // Not for an end-only scroll.
        let s = snap(&c, (0.0, 0.0), (0.0, 400.0), SnapIntent::End);
        assert_eq!(s.offset, (0.0, 400.0));
    }

    #[test]
    fn large_areas_let_the_scroll_end_inside() {
        let mut c = column(true);
        c.max = (0.0, 1000.0);
        c.areas = vec![area(1, 0.0, 1000.0, SnapAlign::Start, false)];
        let s = snap(&c, (0.0, 0.0), (0.0, 333.0), SnapIntent::End);
        assert_eq!(s.offset, (0.0, 333.0));
    }

    #[test]
    fn resnap_keeps_the_snapped_area() {
        let mut c = column(true);
        // The area that was snapped (node 3) moved down by 30px.
        c.areas[2].rect.y += 30.0;
        let s = resnap_to(&c, (0.0, 200.0), (None, Some(NodeId::from_bits(3)))).unwrap();
        assert_eq!(s.offset, (0.0, 230.0));
        assert!(resnap_to(&c, (0.0, 200.0), (None, Some(NodeId::from_bits(99)))).is_none());
    }
}
