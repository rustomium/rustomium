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
    /// The nearest enclosing scroll container (`None`: the document).
    pub parent: Option<NodeId>,
    /// Whether `position: sticky` boxes stuck to it are inside whose
    /// offsets only layout can follow (no [`crate::StickyView`]: a
    /// transformed box between them and the container). Others move
    /// with the compositor's offset.
    pub has_sticky: bool,
    /// Whether it has a `background-attachment: local` image (painted
    /// with its content, but outside its scroller group).
    pub local_background: bool,
    /// Its `scrollbar-width`.
    pub scrollbar_width: rustomium_style::ui::ScrollbarWidth,
    /// Its `scrollbar-color` (thumb, track; `None`: `auto`).
    pub scrollbar_color: Option<(
        rustomium_style::computed::Rgba,
        rustomium_style::computed::Rgba,
    )>,
    /// Its `scroll-snap-type`.
    pub snap_type: rustomium_style::scroll_snap::ScrollSnapType,
    /// Its `scroll-padding` (top, right, bottom, left) resolved against
    /// the scrollport.
    pub scroll_padding: [f32; 4],
    /// Its `overscroll-behavior-x` and `-y`.
    pub overscroll: (
        rustomium_style::computed::OverscrollBehavior,
        rustomium_style::computed::OverscrollBehavior,
    ),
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
pub fn is_scroll_container(b: &BoxFragment) -> bool {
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

/// The bottom edge, in the coordinates of `b`'s children (unscrolled), of
/// the margin boxes of its in-flow contents: the bottom margin of the last
/// child belongs to the scrollable overflow, also one that collapses
/// through its ancestors inside `b` (CSS Overflow 3 §2.2). Zero where the
/// margin may collapse with `b`'s own.
pub fn margins_bottom(b: &BoxFragment) -> f32 {
    use rustomium_style::computed::{Display, DisplayInside, WritingMode};
    /// The bottom border edge and the bottom margin of the last in-flow
    /// child (of the lowest item, for flex and grid containers).
    fn last(b: &BoxFragment, depth: usize) -> Option<(f32, f32)> {
        let in_flow = |c: &BoxFragment| {
            !c.is_float
                && !c.is_abspos
                && c.pseudo != Some(crate::PseudoElement::Marker)
                && c.kind != crate::BoxFragmentKind::Inline
        };
        let items = matches!(
            b.style.display,
            Display::Normal {
                inside: DisplayInside::Flex | DisplayInside::Grid,
                ..
            }
        );
        let mut end: Option<(f32, f32)> = None;
        for c in b.children.iter().rev() {
            let c = match c {
                Fragment::Box(c) => c,
                // (Text ends the block: no margin after it.)
                _ if items => continue,
                _ => break,
            };
            if !in_flow(c) {
                continue;
            }
            let mut margin = c.margin.bottom;
            // A child at the very bottom of its parent: the margins are
            // one (CSS 2 §8.3.1).
            if !items
                && depth < 32
                && c.border.bottom == 0.0
                && c.padding.bottom == 0.0
                && !is_scroll_container(c)
                && let Some((inner, through)) = last(c, depth + 1)
                && (inner - c.rect.height).abs() < 0.1
            {
                margin = margin.max(through).max(0.0) + margin.min(through).min(0.0);
            }
            let bottom = c.rect.bottom();
            if end.is_none_or(|(b, m)| bottom + margin > b + m) {
                end = Some((bottom, margin));
            }
            if !items {
                break;
            }
        }
        end
    }
    let own_context = is_scroll_container(b)
        || b.style.contain.has(rustomium_style::ui::Contain::LAYOUT)
        || matches!(
            b.style.display,
            Display::Normal { inside, .. } if inside != DisplayInside::Flow
        );
    if !own_context || b.style.writing_mode != WritingMode::HorizontalTb {
        return 0.0;
    }
    last(b, 0).map_or(0.0, |(e, m)| e + m + b.scroll_offset.y)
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
    extent.1 = extent.1.max(margins_bottom(b));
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
    let anchored = tree.root.children.has(crate::FragmentKinds::ANCHORED);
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
    if anchored {
        follow_anchors(tree);
    }
    true
}

/// Moves the anchor-positioned boxes that follow scrolling
/// ([`crate::AnchorScroll`]) by the scroll offsets of their scroll
/// containers.
fn follow_anchors(tree: &mut FragmentTree) {
    fn offsets(list: &crate::FragmentList, out: &mut HashMap<NodeId, Point>, depth: usize) {
        if depth > MAX_DEPTH || !list.has(crate::FragmentKinds::SCROLLS) {
            return;
        }
        for c in list.iter() {
            if let Fragment::Box(b) = c
                && let Some(n) = b.node
                && b.scroll_offset != Point::ZERO
            {
                out.insert(n, b.scroll_offset);
            }
            if let Some(l) = c.child_list() {
                offsets(l, out, depth + 1);
            }
        }
    }
    fn walk(list: &mut crate::FragmentList, by: &HashMap<NodeId, Point>, depth: usize) {
        if depth > MAX_DEPTH || !list.has(crate::FragmentKinds::ANCHORED) {
            return;
        }
        for c in list.iter_mut() {
            let children = match c {
                Fragment::Box(b) => {
                    if let Some(a) = &mut b.anchor_scroll {
                        let mut to = Point::ZERO;
                        for s in &a.scrollers {
                            if let Some(o) = by.get(s) {
                                to = Point::new(
                                    to.x - if a.axes[0] { o.x } else { 0.0 },
                                    to.y - if a.axes[1] { o.y } else { 0.0 },
                                );
                            }
                        }
                        let (dx, dy) = (to.x - a.applied.x, to.y - a.applied.y);
                        a.applied = to;
                        b.rect = b.rect.translate(dx, dy);
                    }
                    &mut b.children
                }
                Fragment::Line(l) => &mut l.children,
                Fragment::Text(_) => continue,
            };
            walk(children, by, depth + 1);
        }
    }
    let mut by = HashMap::new();
    offsets(&tree.root.children, &mut by, 0);
    walk(&mut tree.root.children, &by, 0);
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
    collect(
        &tree.root.children,
        Point::ZERO,
        &mut out,
        0,
        Which::All,
        None,
    );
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
    collect(
        &tree.root.children,
        Point::ZERO,
        &mut out,
        0,
        Which::WheelY,
        None,
    );
    out.retain(ScrollContainer::wheel_scrolls_y);
    out
}

/// The scroll containers [`collect`] lists.
#[derive(Clone, Copy)]
enum Which {
    All,
    /// With `overflow: auto` / `scroll` on an axis.
    User,
    /// With `overflow-y: auto` / `scroll`.
    WheelY,
}

/// The scroll containers of `tree` the user can scroll (`overflow: auto`
/// / `scroll` on an axis, see [`is_user_scroller`]), outermost first:
/// those the browser's compositor may scroll. Only their scrollable
/// overflow is measured.
pub fn user_scroll_containers(tree: &FragmentTree) -> Vec<ScrollContainer> {
    let mut out = Vec::new();
    collect(
        &tree.root.children,
        Point::ZERO,
        &mut out,
        0,
        Which::User,
        None,
    );
    out
}

fn collect(
    children: &crate::FragmentList,
    origin: Point,
    out: &mut Vec<ScrollContainer>,
    depth: usize,
    which: Which,
    parent: Option<NodeId>,
) {
    if depth > MAX_DEPTH || !children.has(crate::FragmentKinds::SCROLLS) {
        return;
    }
    for c in children {
        let abs = c.rect().translate(origin.x, origin.y);
        let mut inner = parent;
        if let Fragment::Box(b) = c
            && is_scroll_container(b)
            && let Some(node) = b.node
        {
            inner = Some(node);
            let user = |o: Overflow| matches!(o, Overflow::Auto | Overflow::Scroll);
            let user = (user(b.style.overflow_x), user(b.style.overflow_y));
            let wanted = match which {
                Which::All => true,
                Which::User => user.0 || user.1,
                Which::WheelY => user.1,
            };
            if wanted {
                out.push(ScrollContainer {
                    node,
                    scrollport: abs.deflate(b.border),
                    max: max_scroll(b),
                    offset: (b.scroll_offset.x, b.scroll_offset.y),
                    user,
                    parent,
                    has_sticky: main_thread_sticky(&b.children, 0),
                    local_background: local_background(b),
                    overscroll: b.style.overscroll_behavior,
                    snap_type: b.style.scroll.snap_type,
                    scroll_padding: {
                        let port = abs.deflate(b.border);
                        b.style.scroll.padding_px(port.width, port.height)
                    },
                    scrollbar_width: b.style.scrollbar_width,
                    scrollbar_color: b.style.scrollbar_color,
                });
            }
        }
        if let Some(list) = c.child_list() {
            collect(list, abs.origin(), out, depth + 1, which, inner);
        }
    }
}

/// Whether `children` (of a scroll container) hold a sticky box stuck to
/// it without a compositor constraint (not looking inside nested scroll
/// containers, whose sticky boxes stick to them).
fn main_thread_sticky(children: &crate::FragmentList, depth: usize) -> bool {
    if depth > MAX_DEPTH || !children.has(crate::FragmentKinds::STICKY) {
        return false;
    }
    children.iter().any(|c| {
        if let Fragment::Box(b) = c {
            if b.sticky.as_ref().is_some_and(|s| s.view.is_none()) {
                return true;
            }
            if is_scroll_container(b) {
                return false;
            }
        }
        c.child_list()
            .is_some_and(|l| main_thread_sticky(l, depth + 1))
    })
}

/// Whether `b` has a `background-attachment: local` image.
fn local_background(b: &BoxFragment) -> bool {
    let bg = &b.style.backgrounds.background;
    !bg.is_none()
        && bg
            .attachment
            .contains(&rustomium_style::computed::BackgroundAttachment::Local)
}
