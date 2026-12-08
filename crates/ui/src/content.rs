//! The content area: shows a tab's page (a display list from a renderer),
//! scrolled, with an overlay scrollbar and a link status bubble.
//!
//! Scrolling is composited here: the page's display list is in document
//! coordinates and is drawn translated by the scroll offset, so scrolling
//! never waits for the renderer. So are the page's `overflow` scrollers
//! (see `rustomium_gfx::scroll`): their groups in the list are drawn at
//! the offsets of the page's [`CompositorScrollers`], and they get
//! overlay scrollbars drawn here from the scroll tree
//! (`rustomium_gfx::scrollbar`), which the shell lets the user drag and
//! click to scroll them on the compositor too.

use std::collections::HashMap;
use std::sync::Arc;

use rustomium_gfx::scrollbar::{Axis, Scrollbar};
use rustomium_gfx::{
    Affine, Color, CompositorScrollers, DisplayList, Point, Rect, ScrollNode, ScrollbarWidth,
    Shape, Size, Vec2,
};
use rustomium_text::FontWeight;

use crate::event::CursorKind;
use crate::impl_as_any;
use crate::widget::{PaintCx, Widget};
use crate::widgets::baseline_in;

/// A rendered page to show in the content area.
#[derive(Clone, Debug)]
pub struct PageView {
    /// The page's display list in document coordinates (CSS px).
    pub list: Arc<DisplayList>,
    /// Scrollable size of the document.
    pub document_size: Size,
    /// Colour behind the page.
    pub background: Color,
    /// Areas (document coordinates) where wheel input scrolls a nested
    /// frame of the page instead of the page.
    pub scroll_regions: Vec<Rect>,
    /// The page's `overflow` scrollers (scroll tree, outermost first).
    pub scrollers: Vec<ScrollNode>,
    /// The last scroller update the renderer applied before painting.
    pub scroll_seq: u64,
}

/// Duration of an animated scroll (wheel notches, keys), in seconds.
const SCROLL_ANIMATION: f64 = 0.12;
/// Width of the scrollbar thumb when idle / hovered.
const THUMB_IDLE: f32 = 6.0;
const THUMB_HOVER: f32 = 10.0;
/// Gap between the thumb and the window edge.
const THUMB_MARGIN: f32 = 2.0;
/// Shortest thumb.
const THUMB_MIN: f32 = 32.0;

/// Per-tab content state.
#[derive(Clone, Debug, Default)]
pub(crate) struct PageState {
    pub(crate) page: Option<PageView>,
    from: Vec2,
    target: Vec2,
    start: f64,
    duration: f64,
    pub(crate) status: Option<String>,
    pub(crate) link: bool,
    /// A non-blocking notice shown over the page (see
    /// `BrowserShell::set_page_notice`).
    pub(crate) notice: Option<String>,
    /// The cursor requested by the page (CSS `cursor`).
    pub(crate) cursor: CursorKind,
    /// The page's focused element uses the arrow keys and Space (a form
    /// control): they do not scroll the page.
    pub(crate) takes_keys: bool,
    /// The offsets of the page's `overflow` scrollers.
    pub(crate) scrollers: CompositorScrollers,
    /// The scrollbars of the scrollers as last drawn (window
    /// coordinates), with the part of each the enclosing clips leave
    /// visible.
    pub(crate) bars: Vec<(Scrollbar, Rect)>,
    /// The scroller scrolling keys scroll: the focused element's or the
    /// one last clicked in (`None`: the document).
    pub(crate) key_scroller: Option<u64>,
}

/// A drag of an `overflow` scroller's scrollbar thumb.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BarDrag {
    /// The scrollbar when the drag started.
    pub(crate) bar: Scrollbar,
    /// The pointer position then.
    pub(crate) start: Point,
    /// The scroller's offset then.
    pub(crate) from: Vec2,
}

impl PageState {
    /// The scroll offset at `time`.
    pub(crate) fn scroll(&self, time: f64) -> Vec2 {
        if self.duration <= 0.0 || time >= self.start + self.duration {
            return self.target;
        }
        let t = ((time - self.start) / self.duration).clamp(0.0, 1.0) as f32;
        // Ease-out cubic.
        let e = 1.0 - (1.0 - t).powi(3);
        Vec2::new(
            self.from.x + (self.target.x - self.from.x) * e,
            self.from.y + (self.target.y - self.from.y) * e,
        )
    }

    pub(crate) fn animating(&self, time: f64) -> bool {
        (self.duration > 0.0 && time < self.start + self.duration) || self.scrollers.animating(time)
    }

    /// The scroll target (where an animation ends).
    pub(crate) fn target(&self) -> Vec2 {
        self.target
    }

    fn max_scroll(&self, viewport: Size) -> Vec2 {
        match &self.page {
            Some(p) => Vec2::new(
                (p.document_size.width - viewport.width).max(0.0),
                (p.document_size.height - viewport.height).max(0.0),
            ),
            None => Vec2::new(0.0, 0.0),
        }
    }

    /// Scrolls to `to` (clamped), animated over `duration` seconds.
    pub(crate) fn scroll_to(&mut self, to: Vec2, viewport: Size, time: f64, animate: bool) {
        let max = self.max_scroll(viewport);
        let to = Vec2::new(to.x.clamp(0.0, max.x), to.y.clamp(0.0, max.y));
        self.from = self.scroll(time);
        self.target = to;
        self.start = time;
        self.duration = if animate { SCROLL_ANIMATION } else { 0.0 };
    }

    /// Re-clamps the offset after the page or viewport changed.
    pub(crate) fn clamp(&mut self, viewport: Size, time: f64) {
        let t = self.target;
        let max = self.max_scroll(viewport);
        if t.x > max.x || t.y > max.y {
            self.scroll_to(t, viewport, time, false);
        }
    }

    /// Scrollbar thumb rectangle (relative to the content rect) and the
    /// track height, if the page is scrollable vertically.
    pub(crate) fn thumb(&self, rect: Rect, time: f64, wide: bool) -> Option<Rect> {
        let page = self.page.as_ref()?;
        let view = rect.height();
        let doc = page.document_size.height;
        if doc <= view + 0.5 || view <= 0.0 {
            return None;
        }
        let track = view - 2.0 * THUMB_MARGIN;
        let len = (track * view / doc).clamp(THUMB_MIN.min(track), track);
        let max = doc - view;
        let y = self.scroll(time).y.clamp(0.0, max);
        let top = rect.y0 + THUMB_MARGIN + (track - len) * (y / max);
        let w = if wide { THUMB_HOVER } else { THUMB_IDLE };
        let x1 = rect.x1 - THUMB_MARGIN;
        Some(Rect::new(x1 - w, top, x1, top + len))
    }

    /// The scrollbar of an `overflow` scroller under window point `p`
    /// (as last drawn).
    pub(crate) fn bar_at(&self, p: Point) -> Option<Scrollbar> {
        self.bars
            .iter()
            .rev()
            .find(|(b, visible)| visible.contains(p) && b.hit.contains(p))
            .map(|(b, _)| *b)
    }

    /// Whether a scroller may get a scrollbar (skips walking the list
    /// for pages without one).
    fn may_have_bars(&self) -> bool {
        self.scrollers.nodes().any(|n| {
            n.scrollbar.width != ScrollbarWidth::None
                && ((n.user.0 && n.max.x >= 1.0) || (n.user.1 && n.max.y >= 1.0))
        })
    }

    /// Converts a thumb drag distance to a scroll distance.
    pub(crate) fn drag_ratio(&self, rect: Rect) -> f32 {
        let Some(page) = &self.page else { return 0.0 };
        let view = rect.height();
        let doc = page.document_size.height;
        let track = view - 2.0 * THUMB_MARGIN;
        let len = (track * view / doc).clamp(THUMB_MIN.min(track), track);
        if track - len <= 0.0 {
            0.0
        } else {
            (doc - view) / (track - len)
        }
    }
}

/// The content-area widget. Holds the content state of every tab.
#[derive(Debug, Default)]
pub(crate) struct ContentView {
    pub(crate) states: HashMap<u64, PageState>,
    pub(crate) active: u64,
    /// The pointer is over the scrollbar area.
    pub(crate) thumb_hover: bool,
    /// A thumb drag is in progress.
    pub(crate) dragging: bool,
    /// The `overflow` scroller scrollbar under the pointer.
    pub(crate) bar_hover: Option<(u64, Axis)>,
    /// A drag of an `overflow` scroller's thumb.
    pub(crate) bar_drag: Option<BarDrag>,
    /// Device pixels per logical px (`0`: 1): the page is drawn at whole
    /// device pixels, the grid it snaps its boxes to.
    pub(crate) device_scale: f32,
}

impl ContentView {
    pub(crate) fn state(&self) -> Option<&PageState> {
        self.states.get(&self.active)
    }

    pub(crate) fn state_mut(&mut self) -> &mut PageState {
        self.states.entry(self.active).or_default()
    }
}

impl Widget for ContentView {
    fn paint(&mut self, cx: &mut PaintCx<'_>) {
        let rect = cx.rect;
        cx.list.fill_rect(rect, cx.theme.palette.content);
        let (bar_hover, bar_drag) = (self.bar_hover, self.bar_drag);
        let Some(state) = self.states.get_mut(&self.active) else {
            return;
        };
        state.bars.clear();
        let s = if self.device_scale.is_finite() && self.device_scale > 0.0 {
            self.device_scale
        } else {
            1.0
        };
        if let Some(page) = &state.page {
            let scroll = state.scroll(cx.time);
            cx.list.fill_rect(rect, page.background);
            cx.list.push_clip(Shape::Rect(rect));
            // At whole device pixels (the content area's top need not be
            // at one at fractional scales): the page snaps its boxes to
            // the device grid, so an overflow clip and a sticky header at
            // its top share an edge.
            let snap = |v: f32| (v * s).round() / s;
            let (tx, ty) = (snap(rect.x0 - scroll.x), snap(rect.y0 - scroll.y));
            cx.list.push_transform(Affine::translate(tx, ty));
            // Sticky boxes follow the offset the page is drawn at.
            cx.list
                .push_scroll_offset(Vec2::new(rect.x0 - tx, rect.y0 - ty));
            // Scrollers at the compositor's offsets.
            let scrollers = !state.scrollers.is_empty();
            let offsets = Arc::new(state.scrollers.offsets(cx.time));
            if scrollers {
                cx.list.push_scroller_offsets(offsets.clone());
            }
            cx.list.push_list(page.list.clone());
            if scrollers {
                cx.list.pop();
            }
            cx.list.pop();
            cx.list.pop();
            cx.list.pop();
            // The scrollers' scrollbars, where their scrollports are drawn.
            if scrollers && state.may_have_bars() {
                let drawn = Vec2::new(rect.x0 - tx, rect.y0 - ty);
                let to_window = Vec2::new(tx, ty);
                let mut bars = Vec::new();
                for port in rustomium_gfx::scroller_ports(&page.list, drawn, &offsets) {
                    let Some(node) = state.scrollers.node(port.id) else {
                        continue;
                    };
                    let visible = port.visible.translate(to_window).intersect(&rect);
                    if visible.is_empty() {
                        continue;
                    }
                    let offset = state
                        .scrollers
                        .offset(port.id, cx.time)
                        .unwrap_or(node.offset);
                    let wide = |axis: Axis| {
                        bar_hover == Some((port.id, axis))
                            || bar_drag.is_some_and(|d| d.bar.id == port.id && d.bar.axis == axis)
                    };
                    let all = rustomium_gfx::scrollbar::scrollbars(
                        node,
                        port.rect.translate(to_window),
                        offset,
                        (wide(Axis::Vertical), wide(Axis::Horizontal)),
                    );
                    if all.is_empty() {
                        continue;
                    }
                    cx.list.push_clip(Shape::Rect(visible));
                    for b in all {
                        b.draw(cx.list, &node.scrollbar, page.background, wide(b.axis));
                        bars.push((b, visible));
                    }
                    cx.list.pop();
                }
                state.bars = bars;
            }
            let wide = self.thumb_hover || self.dragging;
            if let Some(thumb) = state.thumb(rect, cx.time, wide) {
                // Visible on light and dark pages alike.
                let luminance = f32::from(page.background.r) * 0.299
                    + f32::from(page.background.g) * 0.587
                    + f32::from(page.background.b) * 0.114;
                let base = if luminance > 128.0 {
                    Color::rgba(0, 0, 0, 255)
                } else {
                    Color::rgba(255, 255, 255, 255)
                };
                let alpha = if wide { 0.5 } else { 0.32 };
                cx.list
                    .fill_rounded_rect(thumb, thumb.width() / 2.0, base.with_alpha(alpha));
            }
        }
        if let Some(notice) = &state.notice {
            let style = cx.theme.text_style(13.0, FontWeight::NORMAL);
            let max = (rect.width() - 48.0).max(80.0);
            let shaped = cx.fonts.shape_truncated(notice, &style, max);
            let h = 32.0;
            let w = shaped.width.ceil() + 28.0;
            let x0 = (rect.x0 + (rect.width() - w) / 2.0).max(rect.x0);
            let y1 = rect.y1 - 16.0;
            let r = Rect::new(x0, y1 - h, x0 + w, y1);
            let p = &cx.theme.palette;
            cx.list.fill(
                Shape::RoundedRect(r, rustomium_gfx::CornerRadii::uniform(8.0)),
                p.toolbar,
            );
            let baseline = baseline_in(r, &shaped);
            cx.list
                .text(&shaped, Point::new(r.x0 + 14.0, baseline), p.text);
        }
        if let Some(status) = &state.status {
            let style = cx.theme.text_style(12.0, FontWeight::NORMAL);
            let max = (rect.width() * 0.6).max(80.0);
            let shaped = cx.fonts.shape_truncated(status, &style, max);
            let h = 22.0;
            let w = shaped.width.ceil() + 16.0;
            let r = Rect::new(rect.x0, rect.y1 - h, rect.x0 + w, rect.y1);
            let p = &cx.theme.palette;
            cx.list.fill(
                Shape::RoundedRect(
                    r,
                    rustomium_gfx::CornerRadii {
                        top_left: 0.0,
                        top_right: 6.0,
                        bottom_right: 0.0,
                        bottom_left: 0.0,
                    },
                ),
                p.toolbar,
            );
            let baseline = baseline_in(r, &shaped);
            cx.list
                .text(&shaped, Point::new(r.x0 + 8.0, baseline), p.text_secondary);
        }
    }

    fn interactive(&self) -> bool {
        true
    }

    fn cursor(&self) -> CursorKind {
        if self.thumb_hover || self.dragging || self.bar_hover.is_some() || self.bar_drag.is_some()
        {
            CursorKind::Default
        } else if let Some(c) = self
            .state()
            .map(|s| s.cursor)
            .filter(|&c| c != CursorKind::Default)
        {
            c
        } else if self.state().is_some_and(|s| s.link) {
            CursorKind::Pointer
        } else {
            CursorKind::Default
        }
    }

    impl_as_any!();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(doc_height: f32) -> PageState {
        PageState {
            page: Some(PageView {
                list: Arc::new(DisplayList::new()),
                document_size: Size::new(800.0, doc_height),
                background: Color::WHITE,
                scroll_regions: Vec::new(),
                scrollers: Vec::new(),
                scroll_seq: 0,
            }),
            ..PageState::default()
        }
    }

    #[test]
    fn scrolling_is_clamped_and_animated() {
        let view = Size::new(800.0, 600.0);
        let mut s = state(2000.0);
        s.scroll_to(Vec2::new(0.0, 5000.0), view, 0.0, false);
        assert_eq!(s.scroll(0.0).y, 1400.0);
        s.scroll_to(Vec2::new(0.0, -10.0), view, 1.0, true);
        assert!(s.animating(1.05));
        let mid = s.scroll(1.05).y;
        assert!(mid > 0.0 && mid < 1400.0, "{mid}");
        assert_eq!(s.scroll(2.0).y, 0.0);
        // Short documents do not scroll.
        let mut short = state(300.0);
        short.scroll_to(Vec2::new(0.0, 100.0), view, 0.0, false);
        assert_eq!(short.scroll(0.0).y, 0.0);
    }

    #[test]
    fn thumb_geometry() {
        let rect = Rect::new(0.0, 100.0, 800.0, 700.0);
        let mut s = state(2400.0);
        let t = s.thumb(rect, 0.0, false).expect("scrollable");
        assert!((t.height() - 596.0 / 4.0).abs() < 0.5);
        assert!((t.y0 - 102.0).abs() < 0.01);
        s.scroll_to(Vec2::new(0.0, 1800.0), Size::new(800.0, 600.0), 0.0, false);
        let t = s.thumb(rect, 0.0, true).expect("scrollable");
        assert!((t.y1 - 698.0).abs() < 0.5);
        assert_eq!(t.width(), THUMB_HOVER);
        assert!(state(500.0).thumb(rect, 0.0, false).is_none());
        assert!(s.drag_ratio(rect) > 1.0);
    }
}
