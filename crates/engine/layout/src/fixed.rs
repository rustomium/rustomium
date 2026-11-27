//! `position: fixed` boxes and the document scroll offset (CSS Positioned
//! Layout 3 §3.6, <https://www.w3.org/TR/css-position-3/#fixed-pos>).
//!
//! Layout places a fixed box whose containing block is the viewport (no
//! transformed, filtered or `contain: paint` ancestor captured it) as a
//! child of the viewport fragment, against the viewport at the top of the
//! document. [`apply_fixed_offsets`] then moves those boxes (with their
//! subtrees) by the document scroll offset, so the fragment tree is in
//! document coordinates throughout: hit testing, element geometry and
//! observers see fixed boxes where they are on screen for that offset,
//! as for every other box. It runs whenever the document scroll offset
//! changes, without relayout: the offset applied is recorded in
//! [`FragmentTree::fixed_scroll`] (a new layout starts at zero), and only
//! the viewport's child list is copied.
//!
//! The browser's compositor scrolls the page without a new display list;
//! the painter wraps each such box in a `PushFixed` group carrying the
//! offset it was painted at, which the compositor cancels (see
//! `rustomium_gfx::sticky`). Fixed boxes do not count towards the
//! document's scrollable overflow.

use rustomium_style::computed::Position;

use crate::fragment::{Fragment, FragmentTree};
use crate::geom::Point;

/// Whether `f` (a child of the viewport fragment) is a fixed box placed in
/// the viewport (see the module documentation).
pub(crate) fn is_viewport_fixed(f: &Fragment) -> bool {
    matches!(f, Fragment::Box(b) if b.style.position == Position::Fixed)
}

/// Moves the fixed boxes placed in the viewport to the document scroll
/// offset `scroll` (see the module documentation); returns whether any
/// moved.
pub fn apply_fixed_offsets(tree: &mut FragmentTree, scroll: Point) -> bool {
    let scroll = Point::new(
        if scroll.x.is_finite() { scroll.x } else { 0.0 },
        if scroll.y.is_finite() { scroll.y } else { 0.0 },
    );
    let (dx, dy) = (
        scroll.x - tree.fixed_scroll.x,
        scroll.y - tree.fixed_scroll.y,
    );
    tree.fixed_scroll = scroll;
    if (dx == 0.0 && dy == 0.0) || !tree.root.children.iter().any(is_viewport_fixed) {
        return false;
    }
    for c in tree.root.children.iter_mut() {
        if is_viewport_fixed(c) {
            c.translate(dx, dy);
        }
    }
    true
}

impl FragmentTree {
    /// Whether `b` is a fixed box placed in the viewport (a child of the
    /// root fragment; see [`apply_fixed_offsets`]).
    pub fn is_viewport_fixed(&self, b: &crate::BoxFragment) -> bool {
        b.style.position == Position::Fixed
            && self
                .root
                .children
                .iter()
                .any(|c| matches!(c, Fragment::Box(f) if std::ptr::eq(f, b)))
    }
}
