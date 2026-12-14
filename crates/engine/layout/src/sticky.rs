//! `position: sticky` offsets (CSS Positioned Layout 3 §3.4,
//! <https://www.w3.org/TR/css-position-3/#stickypos-insets>).
//!
//! Layout places a sticky box like a relatively positioned one without an
//! offset. [`apply_sticky_offsets`] then shifts each sticky box (with its
//! subtree) to stay within its *sticky view rectangle*: the scrollport of
//! its nearest scroll container (the viewport for the document scroller),
//! less that container's padding, inset by the box's `top` / `right` /
//! `bottom` / `left`, but never so far that its margin box leaves its
//! containing block's content box (the table, for table parts). As in
//! Chrome, `left` / `top` win over `right` / `bottom` when both apply.
//!
//! The pass runs on the laid-out tree after the scroll containers were
//! scrolled ([`crate::apply_scroll_offsets`]) and whenever the document
//! scroll offset changes, without relayout: the offset is recorded in
//! [`BoxFragment::sticky`] (and undone before it is computed again), and
//! only the child lists on the paths to sticky boxes are copied. Layout
//! itself applies it once for the unscrolled document.
//!
//! Boxes stuck to the document scroller, or to a scroll container the
//! user can scroll (`overflow: auto` / `scroll`, whose content the
//! browser's compositor moves), also record the constraint
//! ([`StickyView`]), so that the painted display list can move them while
//! the compositor scrolls the page or the box (see `rustomium_paint` and
//! `rustomium_gfx::sticky`). Boxes with a transformed ancestor inside
//! their scroll container record none (the compositor would resolve the
//! constraint in another space): that container stays on the renderer's
//! main thread.
//!
//! Gaps: transforms between a sticky box and its scroll container are
//! ignored (the offsets are computed in untransformed coordinates), and
//! vertical writing modes are not considered.

use rustomium_dom::NodeId;
use rustomium_style::computed::{
    ComputedValues, Display, DisplayInside, DisplayInternal, Position,
};

use crate::fragment::{BoxFragment, BoxFragmentKind, Fragment, FragmentList, FragmentTree};
use crate::geom::{Edges, Point, Rect, Size};
use crate::scroll::is_scroll_container;
use crate::sizing;

/// Deepest nesting searched (layout already bounds box depth).
const MAX_DEPTH: usize = 4096;

/// The sticky offset of a `position: sticky` box fragment.
#[derive(Debug, Clone, PartialEq)]
pub struct StickyState {
    /// The offset included in the fragment's `rect`.
    pub offset: Point,
    /// For a box stuck to the document scroller or to a user scroller:
    /// how the offset changes when that scroller scrolls.
    pub view: Option<StickyView>,
}

/// The sticky constraint of a box stuck to the document scroller or to a
/// user-scrollable scroll container, in document coordinates as laid out
/// (with the scroll containers at their current offsets; see the module
/// documentation).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StickyView {
    /// Where the box's border box must stay: its containing block's
    /// content box less the box's margins.
    pub limit: Rect,
    /// Whether the containing block is inside the nearest enclosing box
    /// stuck to the same scroller (so `limit` moves with it).
    pub limit_moves: bool,
    /// The resolved `top`, `right`, `bottom` and `left` insets (`None`:
    /// `auto`).
    pub insets: [Option<f32>; 4],
    /// The scroller's offset the offset was computed for.
    pub scroll: Point,
    /// The size of the scroller's scrollport (less its padding; the
    /// viewport for the document).
    pub viewport: Size,
    /// The scrollport's origin minus `scroll` (zero for the document): the
    /// scrollport at offset `s` is at `port_origin + s` in the
    /// coordinates of the scroller's content as laid out.
    pub port_origin: Point,
    /// The scroll container (`None`: the document scroller).
    pub scroller: Option<NodeId>,
}

impl StickyView {
    /// The box's offset if its border box without a sticky offset were
    /// `rect` with its scroller scrolled to `scroll` (coordinates of the
    /// scroller's content as laid out; `limit` is as given).
    pub fn offset_at(&self, rect: Rect, limit: Rect, scroll: Point) -> Point {
        let port = Rect::new(
            self.port_origin.x + scroll.x,
            self.port_origin.y + scroll.y,
            self.viewport.width,
            self.viewport.height,
        );
        sticky_offset(rect, limit, port, self.insets)
    }
}

/// The offset of a box with border box `rect` that must stay within
/// `limit`, in scrollport `port`, for insets `[top, right, bottom, left]`
/// (Chrome's `StickyPositionScrollingConstraints::ComputeStickyOffset`).
pub(crate) fn sticky_offset(
    rect: Rect,
    limit: Rect,
    port: Rect,
    insets: [Option<f32>; 4],
) -> Point {
    let [top, right, bottom, left] = insets;
    let mut r = rect;
    if let Some(v) = right {
        let delta = (port.right() - v) - r.right();
        let room = limit.x - r.x;
        if delta < 0.0 && room < 0.0 {
            r = r.translate(delta.max(room), 0.0);
        }
    }
    if let Some(v) = left {
        let delta = (port.x + v) - r.x;
        let room = limit.right() - r.right();
        if delta > 0.0 && room > 0.0 {
            r = r.translate(delta.min(room), 0.0);
        }
    }
    if let Some(v) = bottom {
        let delta = (port.bottom() - v) - r.bottom();
        let room = limit.y - r.y;
        if delta < 0.0 && room < 0.0 {
            r = r.translate(0.0, delta.max(room));
        }
    }
    if let Some(v) = top {
        let delta = (port.y + v) - r.y;
        let room = limit.bottom() - r.bottom();
        if delta > 0.0 && room > 0.0 {
            r = r.translate(0.0, delta.min(room));
        }
    }
    let (dx, dy) = (r.x - rect.x, r.y - rect.y);
    if dx.is_finite() && dy.is_finite() {
        Point::new(dx, dy)
    } else {
        Point::ZERO
    }
}

/// What [`apply_sticky_offsets`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StickyPass {
    /// The tree has sticky boxes (if not, later passes on it can be
    /// skipped until it is laid out again).
    pub any: bool,
    /// Some sticky box moved.
    pub moved: bool,
}

/// Shifts the sticky boxes of `tree` for the document scroll offset
/// `scroll` (after [`crate::apply_scroll_offsets`]; see the module
/// documentation).
pub fn apply_sticky_offsets(tree: &mut FragmentTree, scroll: Point) -> StickyPass {
    let mut paths = Vec::new();
    let mut path = Vec::new();
    find(&tree.root.children, &mut path, &mut paths, 0);
    let mut pass = StickyPass {
        any: !paths.is_empty(),
        moved: false,
    };
    let scroll = Point::new(
        if scroll.x.is_finite() { scroll.x } else { 0.0 },
        if scroll.y.is_finite() { scroll.y } else { 0.0 },
    );
    let viewport = tree.viewport;
    // Preorder: an enclosing sticky box moves before the ones inside it.
    for path in &paths {
        pass.moved |= apply_one(&mut tree.root.children, path, scroll, viewport);
    }
    pass
}

fn find(
    children: &crate::FragmentList,
    path: &mut Vec<usize>,
    out: &mut Vec<Vec<usize>>,
    depth: usize,
) {
    // (Most layouts have no sticky box, and most subtrees of the others.)
    if depth > MAX_DEPTH || !children.has(crate::FragmentKinds::STICKY) {
        return;
    }
    for (i, c) in children.iter().enumerate() {
        path.push(i);
        if let Fragment::Box(b) = c
            && (b.style.position == Position::Sticky || b.sticky.is_some())
        {
            out.push(path.clone());
        }
        if let Some(list) = c.child_list() {
            find(list, path, out, depth + 1);
        }
        path.pop();
    }
}

/// An ancestor box on the path to a sticky box.
struct Ancestor {
    /// Content box (absolute).
    content: Rect,
    /// Scrollport less padding (absolute), for scroll containers.
    scrollport: Option<Rect>,
    /// A table box (the containing block of table parts).
    table: bool,
    /// A block-level box (or atomic inline): a containing block for
    /// in-flow content.
    block: bool,
    /// The scroller a box is stuck to (`Some(None)`: the document
    /// scroller, as for a fixed box placed in the viewport).
    stuck_to: Option<Option<NodeId>>,
    /// The element of a scroll container the user can scroll (its
    /// content is in a scroller group the compositor moves).
    user_scroller: Option<NodeId>,
    /// The scroll offset (of scroll containers).
    scroll_offset: Point,
    /// For the nearest scroll container when it is the sticky box's
    /// containing block: the far corner of its content's extent,
    /// unscrolled and without the sticky offsets of its children
    /// (absolute; see [`content_extent`]).
    extent_end: Option<Point>,
    /// The box has a transform.
    transformed: bool,
}

/// The far corner of the content of scroll container `b` (whose border
/// box is at `origin`, absolute), as if it were not scrolled: the extent
/// of its descendants with the sticky offsets of its children taken out
/// (a sticky box does not extend the overflow it is kept within).
fn content_extent(b: &BoxFragment, origin: Point) -> Point {
    let o = b.scroll_offset;
    let mut extent = (0.0f32, 0.0f32);
    for c in &b.children {
        let shift = match c {
            Fragment::Box(cb) => cb.sticky.as_ref().map_or(Point::ZERO, |s| s.offset),
            _ => Point::ZERO,
        };
        crate::scroll_extent(
            c,
            Point::new(o.x - shift.x, o.y - shift.y),
            &crate::transform::IDENTITY,
            &mut extent,
            0,
        );
    }
    Point::new(origin.x + extent.0, origin.y + extent.1)
}

fn is_table_part(style: &ComputedValues) -> bool {
    matches!(
        style.display,
        Display::Internal(
            DisplayInternal::TableCell
                | DisplayInternal::TableRow
                | DisplayInternal::TableRowGroup
                | DisplayInternal::TableHeaderGroup
                | DisplayInternal::TableFooterGroup
        )
    )
}

fn is_table_box(b: &BoxFragment) -> bool {
    matches!(
        b.style.display,
        Display::Normal {
            inside: DisplayInside::Table,
            ..
        }
    ) && b.node.is_some()
}

fn children_mut(f: &mut Fragment) -> Option<&mut FragmentList> {
    match f {
        Fragment::Box(b) => Some(&mut b.children),
        Fragment::Line(l) => Some(&mut l.children),
        Fragment::Text(_) => None,
    }
}

/// Recomputes the offset of the sticky box at `path`; returns whether it
/// moved.
fn apply_one(root: &mut FragmentList, path: &[usize], scroll: Point, viewport: Size) -> bool {
    let Some((&last, init)) = path.split_last() else {
        return false;
    };
    let Some((old, state)) = place(root, init, last, scroll, viewport) else {
        return false;
    };
    let mut list = root;
    for &i in init {
        let Some(next) = list.get_mut(i).and_then(children_mut) else {
            return false;
        };
        list = next;
    }
    let Some(Fragment::Box(b)) = list.get_mut(last) else {
        return false;
    };
    let unshifted = b.rect.translate(-old.x, -old.y);
    let offset = state.as_ref().map_or(Point::ZERO, |s| s.offset);
    b.rect = unshifted.translate(offset.x, offset.y);
    b.sticky = state.map(Box::new);
    offset != old
}

/// The current offset of the sticky box at `init` + `last` and its new
/// state (see [`apply_one`]).
fn place(
    root: &FragmentList,
    init: &[usize],
    last: usize,
    scroll: Point,
    viewport: Size,
) -> Option<(Point, Option<StickyState>)> {
    let mut ancestors: Vec<Ancestor> = Vec::new();
    // The scroll containers among them, with their border-box origin
    // (absolute): their content extent is only needed when one is the
    // sticky box's containing block (see `compute`).
    let mut scrollers: Vec<(&BoxFragment, Point)> = Vec::new();
    let mut origin = Point::ZERO;
    let mut list = root;
    for (depth, &i) in init.iter().enumerate() {
        let f = list.get(i)?;
        let abs = f.rect().translate(origin.x, origin.y);
        if let Fragment::Box(b) = f {
            let padding_box = abs.deflate(b.border);
            // The root element's `overflow` applies to the viewport (CSS
            // Overflow 3 §3.3): it is never the scroll container a sticky
            // box sticks to, the document scroller is (`html { overflow-x:
            // hidden }` is common). Its box is the in-flow child of the
            // viewport.
            let root_element = depth == 0 && !b.is_abspos;
            ancestors.push(Ancestor {
                content: padding_box.deflate(b.padding),
                scrollport: (is_scroll_container(b) && !root_element)
                    .then(|| padding_box.deflate(b.padding)),
                table: is_table_box(b),
                block: b.kind != BoxFragmentKind::Inline,
                // Fixed boxes placed in the viewport move with the
                // document scroll offset too (by all of it).
                stuck_to: match b.sticky.as_ref().and_then(|s| s.view) {
                    Some(v) => Some(v.scroller),
                    None => (depth == 0 && crate::fixed::is_viewport_fixed(f)).then_some(None),
                },
                user_scroller: (!root_element && crate::scroll::is_user_scroller(b))
                    .then_some(b.node)
                    .flatten(),
                scroll_offset: b.scroll_offset,
                extent_end: None,
                transformed: b.transform.is_some(),
            });
            if is_scroll_container(b) && !root_element {
                scrollers.push((b, abs.origin()));
            }
        }
        origin = abs.origin();
        list = f.child_list()?;
    }
    let Some(Fragment::Box(b)) = list.get(last) else {
        return None;
    };
    let old = b.sticky.as_ref().map_or(Point::ZERO, |s| s.offset);
    if b.style.position != Position::Sticky {
        return Some((old, None));
    }
    // The extent of the nearest scroll container, if it is the containing
    // block (`compute` reads it only then).
    let container = ancestors.iter().rposition(|a| a.scrollport.is_some());
    let table_part = is_table_part(&b.style);
    let cb = ancestors
        .iter()
        .rposition(|a| if table_part { a.table } else { a.block });
    if let Some(i) = container
        && cb == Some(i)
        && let Some(&(s, at)) = scrollers.last()
    {
        ancestors[i].extent_end = Some(content_extent(s, at));
    }
    let unshifted = b.rect.translate(-old.x, -old.y);
    let state = compute(
        b,
        unshifted.translate(origin.x, origin.y),
        &ancestors,
        scroll,
        viewport,
    );
    Some((old, state))
}

fn compute(
    b: &BoxFragment,
    abs: Rect,
    ancestors: &[Ancestor],
    scroll: Point,
    viewport: Size,
) -> Option<StickyState> {
    let style = &b.style;
    // The nearest scroll container, else the document scroller.
    let container = ancestors.iter().rposition(|a| a.scrollport.is_some());
    let port = match container {
        Some(i) => ancestors[i].scrollport?,
        None => Rect::new(scroll.x, scroll.y, viewport.width, viewport.height),
    };
    let resolve = |v, basis: f32| sizing::lpa(v, basis.max(0.0));
    let insets = [
        resolve(style.inset.top, port.height),
        resolve(style.inset.right, port.width),
        resolve(style.inset.bottom, port.height),
        resolve(style.inset.left, port.width),
    ];
    if insets.iter().all(Option::is_none) {
        return None;
    }
    // The containing block: the table for table parts, else the nearest
    // block container (not an inline box).
    let table_part = is_table_part(style);
    let cb = ancestors
        .iter()
        .rposition(|a| if table_part { a.table } else { a.block })?;
    let mut cb_rect = ancestors[cb].content;
    if container == Some(cb) {
        // The scroll container itself: its content scrolls (CSS Position
        // 3 §3.4: the box stays within the scrollable overflow, which
        // starts at the content box unscrolled and ends where its content
        // does, sticky offsets aside), as Chrome's overflow rect.
        let s = ancestors[cb].scroll_offset;
        let end = ancestors[cb]
            .extent_end
            .unwrap_or(Point::new(cb_rect.right(), cb_rect.bottom()));
        cb_rect = Rect::new(
            cb_rect.x - s.x,
            cb_rect.y - s.y,
            cb_rect.width.max(end.x - cb_rect.x).max(0.0),
            cb_rect.height.max(end.y - cb_rect.y).max(0.0),
        );
    }
    let basis = cb_rect.width.max(0.0);
    let margin = |v| sizing::lpa(v, basis).unwrap_or(0.0);
    let m = &style.margin;
    let limit = cb_rect.deflate(Edges::new(
        margin(m.top),
        margin(m.right),
        margin(m.bottom),
        margin(m.left),
    ));
    let offset = sticky_offset(abs, limit, port, insets);
    let view = match container {
        None => {
            let outer = ancestors.iter().rposition(|a| a.stuck_to == Some(None));
            Some(StickyView {
                limit,
                limit_moves: outer.is_some_and(|o| cb >= o),
                insets,
                scroll,
                viewport,
                port_origin: Point::ZERO,
                scroller: None,
            })
        }
        // A user scroller: the compositor moves the box with its content,
        // unless a transform in between puts it in another space.
        Some(i) => match ancestors[i].user_scroller {
            Some(node) if !ancestors[i + 1..].iter().any(|a| a.transformed) => {
                let outer = ancestors
                    .iter()
                    .rposition(|a| a.stuck_to == Some(Some(node)));
                let s = ancestors[i].scroll_offset;
                Some(StickyView {
                    limit,
                    limit_moves: outer.is_some_and(|o| cb >= o),
                    insets,
                    scroll: s,
                    viewport: Size::new(port.width, port.height),
                    port_origin: Point::new(port.x - s.x, port.y - s.y),
                    scroller: Some(node),
                })
            }
            _ => None,
        },
    };
    Some(StickyState { offset, view })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_follow_chrome() {
        let port = Rect::new(0.0, 100.0, 800.0, 600.0);
        let limit = Rect::new(0.0, 0.0, 800.0, 1000.0);
        let top = [Some(10.0), None, None, None];
        let r = Rect::new(0.0, 50.0, 100.0, 20.0);
        assert_eq!(sticky_offset(r, limit, port, top), Point::new(0.0, 60.0));
        // Stops at the end of the containing block.
        let small = Rect::new(0.0, 0.0, 800.0, 90.0);
        assert_eq!(sticky_offset(r, small, port, top), Point::new(0.0, 20.0));
        // Bottom: moves up, not above the containing block's start.
        let r = Rect::new(0.0, 900.0, 100.0, 20.0);
        let bottom = [None, None, Some(0.0), None];
        assert_eq!(
            sticky_offset(r, limit, port, bottom),
            Point::new(0.0, -220.0)
        );
        let late = Rect::new(0.0, 800.0, 800.0, 1000.0);
        assert_eq!(
            sticky_offset(r, late, port, bottom),
            Point::new(0.0, -100.0)
        );
        // Over-constrained: top wins.
        let r = Rect::new(0.0, 50.0, 100.0, 20.0);
        let both = [Some(0.0), None, Some(590.0), None];
        assert_eq!(sticky_offset(r, limit, port, both), Point::new(0.0, 50.0));
    }
}
