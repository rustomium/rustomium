//! Scroll-dependent offsets of `position: sticky` boxes (CSS Positioned
//! Layout 3 §3.4, <https://www.w3.org/TR/css-position-3/#stickypos-insets>),
//! resolved where the display list is drawn.
//!
//! The document is scrolled by the browser's compositor without a new
//! display list (it draws the page's list translated by the scroll
//! offset). A box stuck to the document scroller is painted inside a
//! [`DisplayItem::PushSticky`](crate::DisplayItem::PushSticky) group that
//! carries its [`StickyConstraint`]; the compositor wraps the page's list in
//! a [`DisplayItem::PushScrollOffset`](crate::DisplayItem::PushScrollOffset)
//! with the offset it draws at, and each sticky group is translated by the
//! difference between the box's offset at that scroll position and the one
//! it was painted with. So sticky boxes follow every scroll frame, as in
//! Chrome, where they are layers with sticky position constraints.
//!
//! `position: fixed` boxes placed in the viewport work the same way, with a
//! constraint that always holds: they paint inside a
//! [`DisplayItem::PushFixed`](crate::DisplayItem::PushFixed) group carrying
//! the scroll offset they were painted at, translated by the scroll since
//! then ([`fixed_delta`]), so they stay in place in the viewport.
//! Translations nest: a group moves by what it needs less what the
//! enclosing sticky and fixed groups (of the same scroll offset) moved.
//!
//! A box stuck to an `overflow` scroller the compositor moves (see
//! [`crate::scroll`]) has a constraint naming that scroller
//! ([`StickyConstraint::scroller`]): its group sits inside the scroller's
//! [`DisplayItem::PushScroller`](crate::DisplayItem::PushScroller) group
//! and resolves against the scroller's current offset (from the
//! innermost [`DisplayItem::PushScrollerOffsets`](crate::DisplayItem::PushScrollerOffsets)),
//! in the coordinates of the scroller's content as painted, where the
//! scrollport moves by the scroll since then. Without an offset for the
//! scroller it draws as painted.

use serde::{Deserialize, Serialize};

use crate::geom::{Rect, Size, Vec2};

/// How a box stuck to the document scroller (or to an `overflow`
/// scroller) moves with the scroll offset (see the module documentation).
/// Coordinates are those of the display list (document coordinates, as
/// painted).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StickyConstraint {
    /// The box's border box without its sticky offset.
    pub rect: Rect,
    /// Where the box (its border box grown by its margins) must stay: its
    /// containing block's content box less the box's margins.
    pub limit: Rect,
    /// Whether `limit` moves with the enclosing sticky group (the
    /// containing block is inside the enclosing sticky box).
    pub limit_moves: bool,
    /// The resolved `top`, `right`, `bottom` and `left` insets (`None`:
    /// `auto`), in CSS px.
    pub insets: [Option<f32>; 4],
    /// The scrollport's size (the viewport for the document; a
    /// scroller's padding box less its padding).
    pub viewport: Size,
    /// The scroll offset the box was painted at: the items of the group
    /// already include the box's offset for it.
    pub painted_scroll: Vec2,
    /// The scrollport's origin at scroll offset zero (`(0, 0)` for the
    /// document): at offset `s` it is at `port_origin + s`.
    #[serde(default)]
    pub port_origin: Vec2,
    /// The `overflow` scroller the box sticks to (its
    /// [`ScrollerGroup`](crate::ScrollerGroup) id), `None` for the
    /// document scroller.
    #[serde(default)]
    pub scroller: Option<u64>,
}

impl StickyConstraint {
    /// The extra translation of the group when its scroller (the
    /// document, or [`StickyConstraint::scroller`]) is scrolled to
    /// `scroll` and the enclosing sticky groups (of the same scroller)
    /// moved by `outer` from where they were painted.
    pub fn delta(&self, scroll: Vec2, outer: Vec2) -> Vec2 {
        let shift = |r: Rect, v: Vec2| Rect::new(r.x0 + v.x, r.y0 + v.y, r.x1 + v.x, r.y1 + v.y);
        let limit_now = if self.limit_moves {
            shift(self.limit, outer)
        } else {
            self.limit
        };
        let now = self.offset(shift(self.rect, outer), limit_now, scroll);
        let then = self.offset(self.rect, self.limit, self.painted_scroll);
        let d = Vec2::new(now.x - then.x, now.y - then.y);
        if d.x.is_finite() && d.y.is_finite() {
            d
        } else {
            Vec2::new(0.0, 0.0)
        }
    }

    fn offset(&self, rect: Rect, limit: Rect, scroll: Vec2) -> Vec2 {
        let (x, y) = (self.port_origin.x + scroll.x, self.port_origin.y + scroll.y);
        let port = Rect::new(x, y, x + self.viewport.width, y + self.viewport.height);
        let [top, right, bottom, left] = self.insets;
        let (dx, dy) = sticky_offset(
            (rect.x0, rect.y0, rect.x1, rect.y1),
            (limit.x0, limit.y0, limit.x1, limit.y1),
            (port.x0, port.y0, port.x1, port.y1),
            [top, right, bottom, left],
        );
        Vec2::new(dx, dy)
    }
}

/// The translation of a fixed group painted at document scroll offset
/// `painted` when the document is scrolled to `scroll` and the enclosing
/// sticky and fixed groups moved by `outer`: it must have moved by the
/// scroll since it was painted in all.
pub fn fixed_delta(scroll: Vec2, painted: Vec2, outer: Vec2) -> Vec2 {
    let d = Vec2::new(
        scroll.x - painted.x - outer.x,
        scroll.y - painted.y - outer.y,
    );
    if d.x.is_finite() && d.y.is_finite() {
        d
    } else {
        Vec2::new(0.0, 0.0)
    }
}

/// The sticky offset of a box with border box `rect` that must stay within
/// `limit`, in a scrollport `port` (all `(x0, y0, x1, y1)`), for insets
/// `[top, right, bottom, left]` (`None`: `auto`). As in Chrome
/// (`StickyPositionScrollingConstraints`), `right` then `left`, `bottom`
/// then `top` are applied, so `left` and `top` win when over-constrained,
/// and the box never leaves `limit` because of an inset.
pub fn sticky_offset(
    rect: (f32, f32, f32, f32),
    limit: (f32, f32, f32, f32),
    port: (f32, f32, f32, f32),
    insets: [Option<f32>; 4],
) -> (f32, f32) {
    let (mut x0, mut y0, mut x1, mut y1) = rect;
    let (lx0, ly0, lx1, ly1) = limit;
    let (px0, py0, px1, py1) = port;
    let [top, right, bottom, left] = insets;
    if let Some(r) = right {
        let delta = (px1 - r) - x1;
        let room = lx0 - x0;
        if delta < 0.0 && room < 0.0 {
            let d = delta.max(room);
            x0 += d;
            x1 += d;
        }
    }
    if let Some(l) = left {
        let delta = (px0 + l) - x0;
        let room = lx1 - x1;
        if delta > 0.0 && room > 0.0 {
            x0 += delta.min(room);
        }
    }
    if let Some(b) = bottom {
        let delta = (py1 - b) - y1;
        let room = ly0 - y0;
        if delta < 0.0 && room < 0.0 {
            let d = delta.max(room);
            y0 += d;
            y1 += d;
        }
    }
    if let Some(t) = top {
        let delta = (py0 + t) - y0;
        let room = ly1 - y1;
        if delta > 0.0 && room > 0.0 {
            y0 += delta.min(room);
        }
    }
    let dx = x0 - rect.0;
    let dy = y0 - rect.1;
    if dx.is_finite() && dy.is_finite() {
        (dx, dy)
    } else {
        (0.0, 0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PORT: (f32, f32, f32, f32) = (0.0, 100.0, 800.0, 700.0);

    #[test]
    fn top_sticks_within_the_limit() {
        let rect = (0.0, 50.0, 100.0, 70.0);
        let limit = (0.0, 0.0, 800.0, 1000.0);
        let insets = [Some(10.0), None, None, None];
        assert_eq!(sticky_offset(rect, limit, PORT, insets), (0.0, 60.0));
        // The end of the containing block stops it.
        let limit = (0.0, 0.0, 800.0, 90.0);
        assert_eq!(sticky_offset(rect, limit, PORT, insets), (0.0, 20.0));
        // Below the sticking point: no offset.
        let rect = (0.0, 300.0, 100.0, 320.0);
        assert_eq!(
            sticky_offset(rect, (0.0, 0.0, 800.0, 1000.0), PORT, insets),
            (0.0, 0.0)
        );
    }

    #[test]
    fn bottom_and_horizontal_insets() {
        let limit = (0.0, 0.0, 2000.0, 2000.0);
        let rect = (0.0, 900.0, 100.0, 920.0);
        let insets = [None, None, Some(0.0), None];
        assert_eq!(sticky_offset(rect, limit, PORT, insets), (0.0, -220.0));
        // Not above the start of the containing block.
        let limit = (0.0, 800.0, 2000.0, 2000.0);
        assert_eq!(sticky_offset(rect, limit, PORT, insets), (0.0, -100.0));
        let rect = (-50.0, 200.0, 50.0, 220.0);
        let limit = (-100.0, 0.0, 2000.0, 2000.0);
        let insets = [None, None, None, Some(5.0)];
        assert_eq!(sticky_offset(rect, limit, PORT, insets), (55.0, 0.0));
        // Over-constrained: top wins over bottom.
        let rect = (0.0, 50.0, 100.0, 70.0);
        let insets = [Some(0.0), None, Some(590.0), None];
        assert_eq!(
            sticky_offset(rect, (0.0, 0.0, 800.0, 2000.0), PORT, insets),
            (0.0, 50.0)
        );
    }

    #[test]
    fn fixed_groups_cancel_the_scroll_since_painted() {
        let v = Vec2::new;
        assert_eq!(
            fixed_delta(v(0.0, 300.0), v(0.0, 100.0), v(0.0, 0.0)),
            v(0.0, 200.0)
        );
        assert_eq!(
            fixed_delta(v(0.0, 0.0), v(0.0, 100.0), v(0.0, 0.0)),
            v(0.0, -100.0)
        );
        // Inside a sticky group that moved by 50: the rest.
        assert_eq!(
            fixed_delta(v(0.0, 300.0), v(0.0, 100.0), v(0.0, 50.0)),
            v(0.0, 150.0)
        );
        assert_eq!(
            fixed_delta(v(f32::NAN, 1.0), v(0.0, 0.0), v(0.0, 0.0)),
            v(0.0, 0.0)
        );
    }

    #[test]
    fn constraint_delta_follows_the_scroll() {
        let c = StickyConstraint {
            rect: Rect::new(0.0, 50.0, 100.0, 70.0),
            limit: Rect::new(0.0, 0.0, 800.0, 500.0),
            limit_moves: false,
            insets: [Some(0.0), None, None, None],
            viewport: Size::new(800.0, 600.0),
            painted_scroll: Vec2::new(0.0, 100.0),
            port_origin: Vec2::new(0.0, 0.0),
            scroller: None,
        };
        // Painted at scroll 100 with offset 50: scrolled to 200, 100 more.
        let zero = Vec2::new(0.0, 0.0);
        assert_eq!(c.delta(Vec2::new(0.0, 100.0), zero), zero);
        assert_eq!(c.delta(Vec2::new(0.0, 200.0), zero), Vec2::new(0.0, 100.0));
        // Un-sticks at the end of the containing block (offset 430).
        assert_eq!(c.delta(Vec2::new(0.0, 900.0), zero), Vec2::new(0.0, 380.0));
        // Back at the top: no offset (-50 from where it was painted).
        assert_eq!(c.delta(zero, zero), Vec2::new(0.0, -50.0));
    }

    #[test]
    fn scroller_constraint_follows_the_scroller_offset() {
        // A header at y 120 in a scroller whose scrollport (less padding)
        // starts at y 100, painted with the scroller at offset 0; its
        // table ends at y 600.
        let c = StickyConstraint {
            rect: Rect::new(10.0, 120.0, 210.0, 140.0),
            limit: Rect::new(10.0, 120.0, 210.0, 600.0),
            limit_moves: false,
            insets: [Some(0.0), None, None, None],
            viewport: Size::new(300.0, 200.0),
            painted_scroll: Vec2::new(0.0, 0.0),
            port_origin: Vec2::new(10.0, 100.0),
            scroller: Some(7),
        };
        let zero = Vec2::new(0.0, 0.0);
        assert_eq!(c.delta(zero, zero), zero);
        // Scrolled by 20: the content moved up 20, the header not yet.
        assert_eq!(c.delta(Vec2::new(0.0, 20.0), zero), zero);
        // By 100: it stays at the top of the scrollport (80 into the
        // content as painted).
        assert_eq!(c.delta(Vec2::new(0.0, 100.0), zero), Vec2::new(0.0, 80.0));
        // Past the end of its table: stops there.
        assert_eq!(c.delta(Vec2::new(0.0, 900.0), zero), Vec2::new(0.0, 460.0));
    }
}
