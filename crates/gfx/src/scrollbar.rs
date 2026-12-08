//! Scrollbars of `overflow` scrollers, drawn by the browser from the scroll
//! tree (see [`crate::scroll`]).
//!
//! They look like the document's overlay scrollbar: a rounded thumb near
//! the scrollport's edge, thin when idle and wider while the pointer is
//! over it, translucent black or white against the page; `scrollbar-color`
//! gives the thumb and track colours instead, `scrollbar-width: thin` a
//! thinner thumb and `none` no scrollbar (the box still scrolls). Only
//! the axes the user can scroll (`overflow: auto` / `scroll`) that
//! overflow get one. The geometry comes from where the compositor draws
//! the scrollport ([`scroller_ports`](crate::scroller_ports)) and the
//! scroller's current offset, so dragging a thumb or clicking the track
//! scrolls the box on the compositor, as the wheel does.

use serde::{Deserialize, Serialize};

use crate::display_list::DisplayList;
use crate::geom::{Color, Rect, Vec2};
use crate::scroll::ScrollNode;

/// `scrollbar-width` (CSS Scrollbars 1 §3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScrollbarWidth {
    /// The default scrollbar.
    #[default]
    Auto,
    /// A thinner one.
    Thin,
    /// None (the box still scrolls).
    None,
}

/// How a scroller's scrollbars look.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrollbarStyle {
    /// `scrollbar-width`.
    pub width: ScrollbarWidth,
    /// `scrollbar-color`: the thumb's and the track's colours (`None`:
    /// `auto`).
    pub colors: Option<(Color, Color)>,
}

/// Width of the thumb when idle / hovered (as the document's).
pub const THUMB_IDLE: f32 = 6.0;
/// Width of the thumb while the pointer is over its scrollbar.
pub const THUMB_HOVER: f32 = 10.0;
/// Width of a `thin` thumb when idle / hovered.
pub const THIN_IDLE: f32 = 4.0;
/// Width of a hovered `thin` thumb.
pub const THIN_HOVER: f32 = 6.0;
/// Gap between the thumb and the scrollport's edge.
pub const THUMB_MARGIN: f32 = 2.0;
/// Shortest thumb.
pub const THUMB_MIN: f32 = 32.0;

/// A scrollbar's axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    /// Along the right edge: scrolls vertically.
    Vertical,
    /// Along the bottom edge: scrolls horizontally.
    Horizontal,
}

/// Where a point is on a scrollbar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollbarPart {
    /// The thumb (drag it).
    Thumb,
    /// The track before the thumb (a page back).
    Before,
    /// The track after the thumb (a page on).
    After,
}

/// One scrollbar of a scroller, in the coordinates of its scrollport.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scrollbar {
    /// The scroller.
    pub id: u64,
    /// Its axis.
    pub axis: Axis,
    /// The area that takes the pointer (the strip along the edge).
    pub hit: Rect,
    /// The thumb.
    pub thumb: Rect,
    /// Scroll distance per pixel the thumb is dragged.
    pub ratio: f32,
}

impl Scrollbar {
    /// What `p` is over (`None`: not this scrollbar).
    pub fn part_at(&self, p: crate::geom::Point) -> Option<ScrollbarPart> {
        if !self.hit.contains(p) {
            return None;
        }
        let (at, t0, t1) = match self.axis {
            Axis::Vertical => (p.y, self.thumb.y0, self.thumb.y1),
            Axis::Horizontal => (p.x, self.thumb.x0, self.thumb.x1),
        };
        Some(if at < t0 {
            ScrollbarPart::Before
        } else if at > t1 {
            ScrollbarPart::After
        } else {
            ScrollbarPart::Thumb
        })
    }

    /// The scroll offset after dragging the thumb by `moved` px along its
    /// axis from where it was at offset `from`.
    pub fn dragged(&self, from: Vec2, moved: f32) -> Vec2 {
        match self.axis {
            Axis::Vertical => Vec2::new(from.x, from.y + moved * self.ratio),
            Axis::Horizontal => Vec2::new(from.x + moved * self.ratio, from.y),
        }
    }

    /// Draws it (`background`: the page's colour, for the overlay look;
    /// `wide`: the pointer is over it or drags it).
    pub fn draw(
        &self,
        list: &mut DisplayList,
        style: &ScrollbarStyle,
        background: Color,
        wide: bool,
    ) {
        let thumb = match style.colors {
            Some((thumb, track)) => {
                if track.a > 0 {
                    list.fill_rect(self.hit, track);
                }
                thumb
            }
            None => {
                let luminance = f32::from(background.r) * 0.299
                    + f32::from(background.g) * 0.587
                    + f32::from(background.b) * 0.114;
                let base = if luminance > 128.0 {
                    Color::rgba(0, 0, 0, 255)
                } else {
                    Color::rgba(255, 255, 255, 255)
                };
                base.with_alpha(if wide { 0.5 } else { 0.32 })
            }
        };
        let r = self.thumb.width().min(self.thumb.height()) / 2.0;
        list.fill_rounded_rect(self.thumb, r, thumb);
    }
}

/// The scrollbars of scroller `node` whose scrollport is drawn at `port`,
/// scrolled to `offset`; `wide`: the pointer is over (or drags) the
/// vertical / horizontal one.
pub fn scrollbars(
    node: &ScrollNode,
    port: Rect,
    offset: Vec2,
    wide: (bool, bool),
) -> Vec<Scrollbar> {
    let (idle, hover) = match node.scrollbar.width {
        ScrollbarWidth::None => return Vec::new(),
        ScrollbarWidth::Auto => (THUMB_IDLE, THUMB_HOVER),
        ScrollbarWidth::Thin => (THIN_IDLE, THIN_HOVER),
    };
    let zone = hover + 2.0 * THUMB_MARGIN;
    let vertical = node.user.1 && node.max.y >= 1.0 && port.height() > 2.0 * zone;
    let horizontal = node.user.0 && node.max.x >= 1.0 && port.width() > 2.0 * zone;
    let mut out = Vec::new();
    // (Each leaves the corner to the other.)
    let corner = |other: bool| if other { zone } else { 0.0 };
    let thumb_len = |track: f32, view: f32, max: f32| {
        (track * view / (view + max)).clamp(THUMB_MIN.min(track), track)
    };
    let fraction = |off: f32, max: f32| {
        if max > 0.0 {
            (off / max).clamp(0.0, 1.0)
        } else {
            0.0
        }
    };
    if vertical {
        let (t0, t1) = (
            port.y0 + THUMB_MARGIN,
            port.y1 - THUMB_MARGIN - corner(horizontal),
        );
        let track = (t1 - t0).max(0.0);
        let len = thumb_len(track, port.height(), node.max.y);
        let top = t0 + (track - len) * fraction(offset.y, node.max.y);
        let w = if wide.0 { hover } else { idle };
        let x1 = port.x1 - THUMB_MARGIN;
        out.push(Scrollbar {
            id: node.id,
            axis: Axis::Vertical,
            hit: Rect::new(port.x1 - zone, port.y0, port.x1, t1 + THUMB_MARGIN),
            thumb: Rect::new(x1 - w, top, x1, top + len),
            ratio: if track - len > 0.0 {
                node.max.y / (track - len)
            } else {
                0.0
            },
        });
    }
    if horizontal {
        let (t0, t1) = (
            port.x0 + THUMB_MARGIN,
            port.x1 - THUMB_MARGIN - corner(vertical),
        );
        let track = (t1 - t0).max(0.0);
        let len = thumb_len(track, port.width(), node.max.x);
        let left = t0 + (track - len) * fraction(offset.x, node.max.x);
        let h = if wide.1 { hover } else { idle };
        let y1 = port.y1 - THUMB_MARGIN;
        out.push(Scrollbar {
            id: node.id,
            axis: Axis::Horizontal,
            hit: Rect::new(port.x0, port.y1 - zone, t1 + THUMB_MARGIN, port.y1),
            thumb: Rect::new(left, y1 - h, left + len, y1),
            ratio: if track - len > 0.0 {
                node.max.x / (track - len)
            } else {
                0.0
            },
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::{Point, Size};
    use crate::scroll::{MainThreadReasons, Overscroll};

    fn node(max: Vec2, user: (bool, bool)) -> ScrollNode {
        ScrollNode {
            id: 5,
            parent: None,
            max,
            offset: Vec2::ZERO,
            port: Size::new(200.0, 100.0),
            user,
            overscroll: (Overscroll::Auto, Overscroll::Auto),
            main_thread: MainThreadReasons::NONE,
            scrollbar: ScrollbarStyle::default(),
        }
    }

    const PORT: Rect = Rect {
        x0: 100.0,
        y0: 50.0,
        x1: 300.0,
        y1: 150.0,
    };

    #[test]
    fn vertical_thumb_follows_the_offset() {
        let n = node(Vec2::new(0.0, 300.0), (true, true));
        let bars = scrollbars(&n, PORT, Vec2::ZERO, (false, false));
        assert_eq!(bars.len(), 1);
        let b = bars[0];
        assert_eq!(b.axis, Axis::Vertical);
        // A quarter of the 96 px track; at the top; idle width.
        assert!((b.thumb.height() - 32.0).abs() < 0.01, "{b:?}");
        assert_eq!(b.thumb.y0, 52.0);
        assert_eq!(b.thumb.x1, 298.0);
        assert_eq!(b.thumb.width(), THUMB_IDLE);
        assert!((b.ratio - 300.0 / 64.0).abs() < 0.01);
        let end = scrollbars(&n, PORT, Vec2::new(0.0, 300.0), (true, false))[0];
        assert!((end.thumb.y1 - 148.0).abs() < 0.01);
        assert_eq!(end.thumb.width(), THUMB_HOVER);
        // Parts.
        assert_eq!(
            b.part_at(Point::new(295.0, 60.0)),
            Some(ScrollbarPart::Thumb)
        );
        assert_eq!(
            b.part_at(Point::new(295.0, 120.0)),
            Some(ScrollbarPart::After)
        );
        assert_eq!(
            end.part_at(Point::new(295.0, 60.0)),
            Some(ScrollbarPart::Before)
        );
        assert_eq!(b.part_at(Point::new(250.0, 60.0)), None);
        // Dragging by the free track length scrolls the whole range.
        assert_eq!(b.dragged(Vec2::ZERO, 64.0), Vec2::new(0.0, 300.0));
    }

    #[test]
    fn axes_styles_and_hidden_overflow() {
        // Both axes: each leaves the corner.
        let both = node(Vec2::new(100.0, 100.0), (true, true));
        let bars = scrollbars(&both, PORT, Vec2::ZERO, (false, false));
        assert_eq!(bars.len(), 2);
        assert_eq!(bars[0].hit.y1, 150.0 - (THUMB_HOVER + 2.0 * THUMB_MARGIN));
        assert_eq!(bars[1].axis, Axis::Horizontal);
        assert_eq!(bars[1].thumb.y1, 148.0);
        // overflow-y: hidden (not user-scrollable): no vertical bar.
        let hidden = node(Vec2::new(100.0, 100.0), (true, false));
        let bars = scrollbars(&hidden, PORT, Vec2::ZERO, (false, false));
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].axis, Axis::Horizontal);
        // No overflow: none.
        assert!(
            scrollbars(
                &node(Vec2::ZERO, (true, true)),
                PORT,
                Vec2::ZERO,
                (false, false)
            )
            .is_empty()
        );
        // scrollbar-width.
        let mut thin = node(Vec2::new(0.0, 300.0), (true, true));
        thin.scrollbar.width = ScrollbarWidth::Thin;
        assert_eq!(
            scrollbars(&thin, PORT, Vec2::ZERO, (false, false))[0]
                .thumb
                .width(),
            THIN_IDLE
        );
        thin.scrollbar.width = ScrollbarWidth::None;
        assert!(scrollbars(&thin, PORT, Vec2::ZERO, (false, false)).is_empty());
    }

    #[test]
    fn colors_paint_track_and_thumb() {
        let mut n = node(Vec2::new(0.0, 300.0), (true, true));
        n.scrollbar.colors = Some((Color::rgb(255, 0, 0), Color::rgb(0, 0, 255)));
        let b = scrollbars(&n, PORT, Vec2::ZERO, (false, false))[0];
        let mut list = DisplayList::new();
        b.draw(&mut list, &n.scrollbar, Color::WHITE, false);
        let img = crate::CpuRenderer::deterministic().render(&list, 400, 200, 1.0, Color::WHITE);
        assert_eq!(img.pixel(295, 60), [255, 0, 0, 255]);
        assert_eq!(img.pixel(295, 120), [0, 0, 255, 255]);
        assert_eq!(img.pixel(280, 120), [255, 255, 255, 255]);
    }
}
