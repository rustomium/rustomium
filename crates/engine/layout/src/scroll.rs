//! Scroll containers: boxes with `overflow` other than `visible` / `clip`
//! (CSS Overflow 3 §3) whose contents are scrolled by an offset.
//!
//! Layout itself places the contents unscrolled; [`apply_scroll_offsets`]
//! then shifts the children of each scrolled box by minus its offset,
//! recording the offset in [`BoxFragment::scroll_offset`]. Everything that
//! walks the fragment tree afterwards (painting, hit testing, element
//! geometry) sees the scrolled positions, and child lists stay shared with
//! the incremental layout cache except along the paths to scrolled boxes
//! (copy on write).

use std::collections::HashMap;

use rustomium_dom::NodeId;
use rustomium_style::computed::Overflow;

use crate::fragment::{BoxFragment, Fragment, FragmentTree};
use crate::geom::{Point, Rect};
use crate::transform;

/// Deepest nesting searched (layout already bounds box depth).
const MAX_DEPTH: usize = 4096;

/// A scroll container of a fragment tree.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScrollContainer {
    /// The element.
    pub node: NodeId,
    /// Its padding box (the scrollport), in tree coordinates.
    pub scrollport: Rect,
    /// The largest scroll offsets (scrollable overflow minus scrollport).
    pub max: (f32, f32),
    /// The current scroll offset.
    pub offset: (f32, f32),
    /// Whether the user may scroll it horizontally / vertically
    /// (`overflow: auto` or `scroll`; `hidden` scrolls only from script).
    pub user: (bool, bool),
}

/// The least overflow that lets the user scroll a box with the wheel.
/// Smaller overflows (a few pixels, often rounding or small layout
/// differences from other engines) leave the wheel to the page; scripts can
/// still scroll such boxes.
pub const WHEEL_MIN_OVERFLOW: f32 = 32.0;

impl ScrollContainer {
    /// Whether the user can scroll it by `(dx, dy)` with the wheel (it has
    /// enough overflow in that direction and is not at that end yet).
    pub fn can_scroll(&self, dx: f32, dy: f32) -> bool {
        let axis = |d: f32, user: bool, off: f32, max: f32| {
            user && max >= WHEEL_MIN_OVERFLOW
                && ((d > 0.0 && off < max - 0.5) || (d < 0.0 && off > 0.5))
        };
        axis(dx, self.user.0, self.offset.0, self.max.0)
            || axis(dy, self.user.1, self.offset.1, self.max.1)
    }

    /// Whether the user can scroll it vertically with the wheel.
    pub fn wheel_scrolls_y(&self) -> bool {
        self.user.1 && self.max.1 >= WHEEL_MIN_OVERFLOW
    }
}

/// Whether `b` is a scroll container (it clips and may be scrolled).
pub(crate) fn is_scroll_container(b: &BoxFragment) -> bool {
    b.clips_overflow()
        && b.pseudo.is_none()
        && b.node.is_some()
        && !(b.style.overflow_x == Overflow::Clip && b.style.overflow_y == Overflow::Clip)
}

/// Whether `b` is a scroll container the user may scroll (`overflow:
/// auto` / `scroll` on an axis): the painter puts its content in a
/// scroller group that the browser's compositor can move.
pub fn is_user_scroller(b: &BoxFragment) -> bool {
    let user = |o: Overflow| matches!(o, Overflow::Auto | Overflow::Scroll);
    is_scroll_container(b) && (user(b.style.overflow_x) || user(b.style.overflow_y))
}

/// The largest scroll offsets of scroll container `b`: its scrollable
/// overflow (the descendants' extent plus the end padding) minus its
/// scrollport, measured unscrolled (zero below one pixel).
pub fn max_scroll(b: &BoxFragment) -> (f32, f32) {
    let o = b.scroll_offset;
    let mut extent = (0.0f32, 0.0f32);
    for c in &b.children {
        crate::scroll_extent(c, o, &transform::IDENTITY, &mut extent, 0);
    }
    let port = b.padding_rect().translate(-b.rect.x, -b.rect.y);
    // Overflow below a pixel (rounding) does not make a box scrollable,
    // as in browsers (whose scroll ranges are whole pixels).
    let range = |v: f32| if v >= 1.0 { v } else { 0.0 };
    let w = range(extent.0 + b.padding.right - port.right());
    let h = range(extent.1 + b.padding.bottom - port.bottom());
    let allow = |o: Overflow| o != Overflow::Clip && o != Overflow::Visible;
    (
        if allow(b.style.overflow_x) { w } else { 0.0 },
        if allow(b.style.overflow_y) { h } else { 0.0 },
    )
}

fn target(b: &BoxFragment, offsets: &HashMap<NodeId, (f32, f32)>) -> Point {
    let Some(&(x, y)) = b.node.and_then(|n| offsets.get(&n)) else {
        return Point::ZERO;
    };
    if !is_scroll_container(b) {
        return Point::ZERO;
    }
    let (mx, my) = max_scroll(b);
    let fix = |v: f32, max: f32| {
        if v.is_finite() {
            v.clamp(0.0, max)
        } else {
            0.0
        }
    };
    Point::new(fix(x, mx), fix(y, my))
}

/// Scrolls the scroll containers of `tree` to `offsets` (by element;
/// clamped to their scrollable overflow; boxes not listed scroll back to
/// the origin). Returns whether anything moved.
pub fn apply_scroll_offsets(
    tree: &mut FragmentTree,
    offsets: &HashMap<NodeId, (f32, f32)>,
) -> bool {
    // Paths (child indices from the root) to the boxes whose offset changes.
    let mut paths: Vec<(Vec<usize>, Point)> = Vec::new();
    let mut path = Vec::new();
    find(&tree.root.children, offsets, &mut path, &mut paths, 0);
    if paths.is_empty() {
        return false;
    }
    for (path, to) in &paths {
        let mut list = &mut tree.root.children;
        let (last, init) = path.split_last().expect("non-empty path");
        for &i in init {
            list = match &mut list[i] {
                Fragment::Box(b) => &mut b.children,
                Fragment::Line(l) => &mut l.children,
                Fragment::Text(_) => unreachable!("text has no children"),
            };
        }
        if let Fragment::Box(b) = &mut list[*last] {
            let (dx, dy) = (b.scroll_offset.x - to.x, b.scroll_offset.y - to.y);
            for c in &mut b.children {
                c.translate(dx, dy);
            }
            b.scroll_offset = *to;
        }
    }
    true
}

fn find(
    children: &crate::FragmentList,
    offsets: &HashMap<NodeId, (f32, f32)>,
    path: &mut Vec<usize>,
    out: &mut Vec<(Vec<usize>, Point)>,
    depth: usize,
) {
    // Only scroll containers and boxes holding an offset can change.
    if depth > MAX_DEPTH || !children.has(crate::FragmentKinds::SCROLLS) {
        return;
    }
    for (i, c) in children.iter().enumerate() {
        path.push(i);
        if let Fragment::Box(b) = c {
            let to = target(b, offsets);
            if to != b.scroll_offset {
                out.push((path.clone(), to));
            }
        }
        if let Some(list) = c.child_list() {
            find(list, offsets, path, out, depth + 1);
        }
        path.pop();
    }
}

/// The scroll containers of `tree`, outermost first.
pub fn scroll_containers(tree: &FragmentTree) -> Vec<ScrollContainer> {
    let mut out = Vec::new();
    collect(&tree.root.children, Point::ZERO, &mut out, 0, false);
    out
}

/// The scroll containers of `tree` the user can scroll vertically with
/// the wheel ([`ScrollContainer::wheel_scrolls_y`]), outermost first.
/// Same as filtering [`scroll_containers`], but the scrollable overflow
/// (a walk over every descendant) is measured only for containers with
/// `overflow-y: auto` / `scroll`: an `overflow: hidden` box around the
/// whole page (a common stage for animations) is not walked every frame.
pub fn wheel_scroll_containers(tree: &FragmentTree) -> Vec<ScrollContainer> {
    let mut out = Vec::new();
    collect(&tree.root.children, Point::ZERO, &mut out, 0, true);
    out.retain(ScrollContainer::wheel_scrolls_y);
    out
}

fn collect(
    children: &crate::FragmentList,
    origin: Point,
    out: &mut Vec<ScrollContainer>,
    depth: usize,
    wheel_y_only: bool,
) {
    if depth > MAX_DEPTH || !children.has(crate::FragmentKinds::SCROLLS) {
        return;
    }
    for c in children {
        let abs = c.rect().translate(origin.x, origin.y);
        if let Fragment::Box(b) = c
            && is_scroll_container(b)
            && let Some(node) = b.node
        {
            let user = |o: Overflow| matches!(o, Overflow::Auto | Overflow::Scroll);
            let user = (user(b.style.overflow_x), user(b.style.overflow_y));
            if !wheel_y_only || user.1 {
                out.push(ScrollContainer {
                    node,
                    scrollport: abs.deflate(b.border),
                    max: max_scroll(b),
                    offset: (b.scroll_offset.x, b.scroll_offset.y),
                    user,
                });
            }
        }
        if let Some(list) = c.child_list() {
            collect(list, abs.origin(), out, depth + 1, wheel_y_only);
        }
    }
}
