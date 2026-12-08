//! Compositor scrolling of `overflow` scrollers (CSS Overflow 3 §3).
//!
//! The renderer paints the whole content of every user-scrollable scroll
//! container (`overflow: auto` / `scroll`) inside a
//! [`DisplayItem::PushScroller`](crate::DisplayItem::PushScroller) group
//! that sits inside the scroller's clip, and sends a [`ScrollNode`] per
//! scroller with its frame (its scroll range and the offset it painted).
//! The browser keeps a [`CompositorScrollers`] per page:
//!
//! 1. wheel input: [`scroller_chain_at`](crate::scroller_chain_at) finds
//!    the scrollers under the pointer in the display list as drawn (the
//!    topmost item there and the scroller groups it is in);
//!    [`CompositorScrollers::wheel`] scrolls the innermost one that can
//!    move that way (scroll chaining to the enclosing ones at their edge),
//!    or says the document or the renderer's main thread should handle it;
//! 2. drawing: the page's list is drawn inside a
//!    [`DisplayItem::PushScrollerOffsets`](crate::DisplayItem::PushScrollerOffsets)
//!    group carrying [`CompositorScrollers::offsets`], which translates
//!    every group of a scroller by the painted offset minus the current
//!    one, so the next composited frame shows the new offset without a
//!    new display list;
//! 3. sync back: [`CompositorScrollers::take_updates`] gives the offsets
//!    that changed since the last call, numbered; the renderer applies
//!    them (`scrollTop`, `scroll` events, hit testing), paints again and
//!    reports the last number it applied with its next frame, and
//!    [`CompositorScrollers::update_tree`] keeps the browser's offsets
//!    that the renderer has not seen yet (otherwise the renderer's offset,
//!    which scripts may have changed, wins).
//!
//! Scrollers the compositor must not move ([`MainThreadReasons`]) are
//! still listed (so a wheel over them is left to the renderer, which
//! scrolls them on its main thread as before).

use serde::{Deserialize, Serialize};

use crate::geom::{Size, Vec2};
use crate::scrollbar::ScrollbarStyle;

/// A scroller's group in a display list: its items are drawn at
/// `painted`, the scroller's offset when they were painted.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScrollerGroup {
    /// The scroller's id (stable across frames of a document).
    pub id: u64,
    /// The scroll offset the group's items were painted at.
    pub painted: Vec2,
}

/// Current offsets of scrollers, by id (see
/// [`DisplayItem::PushScrollerOffsets`](crate::DisplayItem::PushScrollerOffsets)).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScrollerOffsets {
    /// Sorted by id.
    entries: Vec<(u64, Vec2)>,
}

impl ScrollerOffsets {
    /// Offsets from `(id, offset)` pairs (in any order; the last of equal
    /// ids wins).
    pub fn new(mut entries: Vec<(u64, Vec2)>) -> Self {
        entries.reverse();
        entries.sort_by_key(|e| e.0);
        entries.dedup_by_key(|e| e.0);
        Self { entries }
    }

    /// The offset of scroller `id`, if listed.
    pub fn get(&self, id: u64) -> Option<Vec2> {
        self.entries
            .binary_search_by_key(&id, |e| e.0)
            .ok()
            .map(|i| self.entries[i].1)
    }

    /// The translation of a group painted at `group.painted` (zero for
    /// scrollers not listed).
    pub fn delta(&self, group: &ScrollerGroup) -> Vec2 {
        match self.get(group.id) {
            Some(now) => Vec2::new(group.painted.x - now.x, group.painted.y - now.y),
            None => Vec2::ZERO,
        }
    }

    /// The `(id, offset)` pairs, sorted by id.
    pub fn entries(&self) -> &[(u64, Vec2)] {
        &self.entries
    }

    /// Whether no scroller is listed.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Why the compositor leaves a scroller to the renderer's main thread (a
/// set of flags).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MainThreadReasons(pub u8);

impl MainThreadReasons {
    /// None: the compositor scrolls it.
    pub const NONE: Self = Self(0);
    /// A `wheel` / `mousewheel` listener that may cancel the event
    /// (not passive) on the scroller, an ancestor or a descendant (or on
    /// the window): the page must see the event before anything scrolls.
    pub const BLOCKING_WHEEL_LISTENER: Self = Self(1);
    /// `position: sticky` boxes stuck to it whose offsets only layout can
    /// follow (a transformed box between them and the scroller); others
    /// carry a constraint the compositor resolves (see [`crate::sticky`]).
    pub const STICKY_DESCENDANTS: Self = Self(2);
    /// A `background-attachment: local` background, painted outside the
    /// scroller's group.
    pub const LOCAL_BACKGROUND: Self = Self(4);

    /// Whether any reason is set.
    pub fn any(self) -> bool {
        self.0 != 0
    }

    /// Both sets.
    #[must_use]
    pub fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether `other`'s reasons are all set.
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether the scroller must be drawn at the offset the renderer
    /// painted (its content does not all move with its scroller groups):
    /// offsets the compositor gives it otherwise (keys, scrollbar) only
    /// show once the renderer painted them.
    pub fn draws_painted(self) -> bool {
        self.0 & (Self::STICKY_DESCENDANTS.0 | Self::LOCAL_BACKGROUND.0) != 0
    }
}

/// `overscroll-behavior` of a scroller along one axis (CSS Overscroll
/// Behavior 1): whether scrolling past its edge goes on to the enclosing
/// scrollers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Overscroll {
    /// Scroll chaining (the default).
    #[default]
    Auto,
    /// No scroll chaining (`contain` / `none`).
    Contain,
}

/// A scroller of a frame's scroll tree, as the renderer painted it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScrollNode {
    /// The scroller's id (that of its [`ScrollerGroup`]s).
    pub id: u64,
    /// The enclosing scroller, if any (`None`: the document).
    pub parent: Option<u64>,
    /// The largest offsets (scrollable overflow minus scrollport).
    pub max: Vec2,
    /// The offset it was painted at.
    pub offset: Vec2,
    /// The size of its scrollport (padding box).
    pub port: Size,
    /// Whether the user may scroll it horizontally / vertically.
    pub user: (bool, bool),
    /// Scroll chaining past its edges.
    pub overscroll: (Overscroll, Overscroll),
    /// Why the compositor must not scroll it (empty: it may).
    pub main_thread: MainThreadReasons,
    /// How its scrollbars look (`scrollbar-width`, `scrollbar-color`).
    pub scrollbar: ScrollbarStyle,
}

/// The least overflow that lets the user scroll a scroller with the wheel
/// (as `rustomium_layout::WHEEL_MIN_OVERFLOW`): smaller overflows leave the
/// wheel to the enclosing scroller.
pub const WHEEL_MIN_OVERFLOW: f32 = 32.0;

/// The id [`scroller_chain_at`](crate::scroller_chain_at) gives for the
/// boundary of another document's list (an out-of-process frame): the
/// compositor leaves wheel input there to the renderers.
pub const FOREIGN_SCROLLER: u64 = u64::MAX;

/// Duration of an animated scroll (wheel notches), in seconds.
pub const SCROLL_ANIMATION: f64 = 0.12;

/// How long a wheel gesture stays latched to the scroller it started on
/// after its last event, in seconds (Chrome ends a wheel scroll
/// transaction without phase information after 500 ms).
pub const WHEEL_LATCH_TIMEOUT: f64 = 0.5;

/// The distance of an arrow key scroll, in CSS px.
pub const LINE_SCROLL: f32 = 40.0;

/// The part of a scrollport a page key scrolls (as the document).
pub const PAGE_SCROLL: f32 = 0.875;

/// A keyboard scroll.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum KeyScroll {
    /// An arrow key: [`LINE_SCROLL`] along x and y by these signs.
    Line(f32, f32),
    /// Page Down / Space (`1`), Page Up / Shift+Space (`-1`): a page of
    /// the scrollport ([`PAGE_SCROLL`]).
    Page(f32),
    /// Home.
    Start,
    /// End.
    End,
}

impl KeyScroll {
    /// The scroll delta for a scrollport of size `port`.
    pub fn delta(self, port: Size) -> Vec2 {
        match self {
            KeyScroll::Line(x, y) => Vec2::new(x * LINE_SCROLL, y * LINE_SCROLL),
            KeyScroll::Page(sign) => Vec2::new(0.0, sign * (port.height * PAGE_SCROLL).max(40.0)),
            KeyScroll::Start => Vec2::new(0.0, -1.0e9),
            KeyScroll::End => Vec2::new(0.0, 1.0e9),
        }
    }
}

impl ScrollNode {
    /// Whether the user can scroll it by `(dx, dy)` from `offset` with
    /// the wheel (it has enough overflow that way and is not at that end).
    pub fn can_scroll(&self, offset: Vec2, dx: f32, dy: f32) -> bool {
        self.can_scroll_by(offset, dx, dy, WHEEL_MIN_OVERFLOW)
    }

    /// Whether the user can scroll it by `(dx, dy)` from `offset` along an
    /// axis with at least `min_overflow` of overflow.
    fn can_scroll_by(&self, offset: Vec2, dx: f32, dy: f32, min_overflow: f32) -> bool {
        let axis = |d: f32, user: bool, off: f32, max: f32| {
            user && max >= min_overflow && ((d > 0.0 && off < max - 0.5) || (d < 0.0 && off > 0.5))
        };
        axis(dx, self.user.0, offset.x, self.max.x) || axis(dy, self.user.1, offset.y, self.max.y)
    }

    /// Whether the wheel can scroll it along the axes of `(dx, dy)` at
    /// all (whatever its offset).
    fn wheel_axis(&self, dx: f32, dy: f32) -> bool {
        (dx != 0.0 && self.user.0 && self.max.x >= WHEEL_MIN_OVERFLOW)
            || (dy != 0.0 && self.user.1 && self.max.y >= WHEEL_MIN_OVERFLOW)
    }

    /// Whether scrolling by `(dx, dy)` past its edge stops here.
    fn contains_overscroll(&self, dx: f32, dy: f32) -> bool {
        (dx != 0.0 && self.overscroll.0 == Overscroll::Contain)
            || (dy != 0.0 && self.overscroll.1 == Overscroll::Contain)
    }

    fn clamp(&self, v: Vec2) -> Vec2 {
        let c = |v: f32, max: f32| {
            if v.is_finite() {
                v.clamp(0.0, max.max(0.0))
            } else {
                0.0
            }
        };
        Vec2::new(c(v.x, self.max.x), c(v.y, self.max.y))
    }
}

/// What [`CompositorScrollers::wheel`] did with a wheel event.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WheelOutcome {
    /// The compositor scrolled this scroller.
    Scrolled(u64),
    /// No scroller under the pointer could move that way: the document
    /// scrolls.
    Document,
    /// A scroller under the pointer stops scroll chaining
    /// (`overscroll-behavior`) and cannot move that way: nothing scrolls.
    Contained,
    /// The renderer's main thread must handle it (a scroller it reaches
    /// has [`MainThreadReasons`], or one the compositor does not know).
    MainThread,
}

/// A scroller as the compositor sees it.
#[derive(Clone, Debug)]
struct Scroller {
    node: ScrollNode,
    from: Vec2,
    target: Vec2,
    start: f64,
    duration: f64,
    /// The offset last given by [`CompositorScrollers::take_updates`].
    sent: Vec2,
    /// The update number that carried `sent` (0: none since the renderer
    /// painted it).
    sent_seq: u64,
}

impl Scroller {
    fn new(node: ScrollNode) -> Self {
        Self {
            node,
            from: node.offset,
            target: node.offset,
            start: 0.0,
            duration: 0.0,
            sent: node.offset,
            sent_seq: 0,
        }
    }

    fn offset(&self, time: f64) -> Vec2 {
        if self.duration <= 0.0 || time >= self.start + self.duration {
            return self.target;
        }
        let t = ((time - self.start) / self.duration).clamp(0.0, 1.0) as f32;
        // Ease-out cubic (as the document's animated scrolling).
        let e = 1.0 - (1.0 - t).powi(3);
        Vec2::new(
            self.from.x + (self.target.x - self.from.x) * e,
            self.from.y + (self.target.y - self.from.y) * e,
        )
    }

    fn animating(&self, time: f64) -> bool {
        self.duration > 0.0 && time < self.start + self.duration
    }
}

/// What a wheel gesture is latched to.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Latch {
    Scroller(u64),
    Document,
}

/// The browser-side state of a page's scrollers (see the module
/// documentation).
#[derive(Clone, Debug, Default)]
pub struct CompositorScrollers {
    scrollers: Vec<Scroller>,
    /// The number of the last update given by
    /// [`CompositorScrollers::take_updates`].
    seq: u64,
    /// The scroller (or the document) the current wheel gesture scrolls,
    /// and the time of its last event.
    latch: Option<(Latch, f64)>,
}

impl CompositorScrollers {
    /// No scrollers.
    pub fn new() -> Self {
        Self::default()
    }

    fn find(&self, id: u64) -> Option<usize> {
        self.scrollers.iter().position(|s| s.node.id == id)
    }

    /// The scroller `id`'s node, if known.
    pub fn node(&self, id: u64) -> Option<&ScrollNode> {
        self.find(id).map(|i| &self.scrollers[i].node)
    }

    /// Whether there are no scrollers.
    pub fn is_empty(&self) -> bool {
        self.scrollers.is_empty()
    }

    /// Takes the scroll tree of a new frame whose renderer applied the
    /// updates up to number `applied`. A scroller keeps the compositor's
    /// offset (clamped to its new range) while it is animating or has
    /// moved since the renderer last saw it; otherwise it takes the
    /// renderer's offset (which may come from a script).
    pub fn update_tree(&mut self, nodes: &[ScrollNode], applied: u64, time: f64) {
        let mut old = std::mem::take(&mut self.scrollers);
        self.scrollers = nodes
            .iter()
            .map(|n| {
                let Some(i) = old.iter().position(|s| s.node.id == n.id) else {
                    return Scroller::new(*n);
                };
                let mut s = old.swap_remove(i);
                let now = s.offset(time);
                let local = s.animating(time) || s.sent_seq > applied || now != s.sent;
                s.node = *n;
                if local {
                    let to = n.clamp(s.target);
                    s.from = n.clamp(now);
                    s.target = to;
                } else {
                    s.from = n.offset;
                    s.target = n.offset;
                    s.duration = 0.0;
                    s.sent = n.offset;
                    s.sent_seq = 0;
                }
                s
            })
            .collect();
    }

    /// Forgets every scroller (a new document).
    pub fn clear(&mut self) {
        self.scrollers.clear();
        self.latch = None;
    }

    /// The nodes of the scroll tree (outermost first).
    pub fn nodes(&self) -> impl Iterator<Item = &ScrollNode> {
        self.scrollers.iter().map(|s| &s.node)
    }

    /// Scroller `id` and its enclosing scrollers, outermost first (as
    /// [`scroller_chain_at`](crate::scroller_chain_at) gives them); empty
    /// if `id` is unknown.
    pub fn chain_of(&self, id: u64) -> Vec<u64> {
        let mut chain = Vec::new();
        let mut at = Some(id);
        while let Some(id) = at {
            let Some(node) = self.node(id) else { break };
            // (A malformed tree could loop.)
            if chain.contains(&id) || chain.len() > self.scrollers.len() {
                break;
            }
            chain.push(id);
            at = node.parent;
        }
        chain.reverse();
        chain
    }

    /// Scroller `id`'s current offset.
    pub fn offset(&self, id: u64, time: f64) -> Option<Vec2> {
        self.find(id).map(|i| self.scrollers[i].offset(time))
    }

    /// The current offsets of the scrollers (for drawing). Scrollers that
    /// must be drawn as painted ([`MainThreadReasons::draws_painted`])
    /// are at their painted offset.
    pub fn offsets(&self, time: f64) -> crate::ScrollerOffsets {
        ScrollerOffsets::new(
            self.scrollers
                .iter()
                .map(|s| {
                    let at = if s.node.main_thread.draws_painted() {
                        s.node.offset
                    } else {
                        s.offset(time)
                    };
                    (s.node.id, at)
                })
                .collect(),
        )
    }

    /// Where scroller `id`'s animation ends (its offset if none runs).
    pub fn target(&self, id: u64) -> Option<Vec2> {
        self.find(id).map(|i| self.scrollers[i].target)
    }

    /// Whether a scroll animation is running (keep drawing frames).
    pub fn animating(&self, time: f64) -> bool {
        self.scrollers.iter().any(|s| s.animating(time))
    }

    /// Scrolls scroller `id` to `to` (clamped), animated over
    /// [`SCROLL_ANIMATION`] when `animate`. Returns whether it is known.
    pub fn scroll_to(&mut self, id: u64, to: Vec2, time: f64, animate: bool) -> bool {
        let Some(i) = self.find(id) else {
            return false;
        };
        let s = &mut self.scrollers[i];
        let to = s.node.clamp(to);
        s.from = s.offset(time);
        s.target = to;
        s.start = time;
        s.duration = if animate { SCROLL_ANIMATION } else { 0.0 };
        true
    }

    /// Wheel input by `(dx, dy)` over the scrollers `chain` (outermost
    /// first, as [`scroller_chain_at`](crate::scroller_chain_at) gives
    /// them): scrolls the innermost one that can move that way. A
    /// scroller with [`MainThreadReasons`] (or one not in the tree) that
    /// the wheel reaches before one that can move leaves the event to the
    /// renderer; `overscroll-behavior: contain` stops the search.
    ///
    /// Scroll latching: within a gesture (events less than
    /// [`WHEEL_LATCH_TIMEOUT`] apart) the wheel keeps scrolling the
    /// scroller (or the document) the gesture started on, wherever the
    /// pointer is, without chaining at its edge; a gesture the renderer
    /// handles latches nothing.
    pub fn wheel(
        &mut self,
        chain: &[u64],
        dx: f32,
        dy: f32,
        time: f64,
        animate: bool,
    ) -> WheelOutcome {
        if let Some(out) = self.latched_wheel(dx, dy, time, animate) {
            return out;
        }
        let out = self.scroll_chain(
            chain,
            |_| Vec2::new(dx, dy),
            WHEEL_MIN_OVERFLOW,
            true,
            time,
            animate,
        );
        self.latch = match out {
            WheelOutcome::Scrolled(id) => Some((Latch::Scroller(id), time)),
            WheelOutcome::Document => Some((Latch::Document, time)),
            WheelOutcome::Contained | WheelOutcome::MainThread => None,
        };
        out
    }

    /// A wheel event of the latched gesture, if one is running and its
    /// target can take this event's axes.
    fn latched_wheel(
        &mut self,
        dx: f32,
        dy: f32,
        time: f64,
        animate: bool,
    ) -> Option<WheelOutcome> {
        let (latch, last) = self.latch?;
        if !(time >= last && time - last < WHEEL_LATCH_TIMEOUT) {
            self.latch = None;
            return None;
        }
        let id = match latch {
            Latch::Document => {
                self.latch = Some((latch, time));
                return Some(WheelOutcome::Document);
            }
            Latch::Scroller(id) => id,
        };
        let s = self.find(id).map(|i| &self.scrollers[i]);
        let Some(s) = s.filter(|s| !s.node.main_thread.any() && s.node.wheel_axis(dx, dy)) else {
            self.latch = None;
            return None;
        };
        self.latch = Some((latch, time));
        if s.node.can_scroll(s.target, dx, dy) {
            let to = Vec2::new(
                s.target.x + if s.node.user.0 { dx } else { 0.0 },
                s.target.y + if s.node.user.1 { dy } else { 0.0 },
            );
            self.scroll_to(id, to, time, animate);
        }
        // At its edge: the gesture does not chain.
        Some(WheelOutcome::Scrolled(id))
    }

    /// Ends the current wheel gesture (the next event starts a new one).
    pub fn end_wheel_gesture(&mut self) {
        self.latch = None;
    }

    /// A keyboard scroll of the scroller `chain` (outermost first, from
    /// the focused element's or last clicked scroller, see
    /// [`CompositorScrollers::chain_of`]): scrolls the innermost one that
    /// can move that way, by `key`'s delta for its scrollport, chaining
    /// at the edges like the wheel. Scrollers the renderer must draw
    /// ([`MainThreadReasons::draws_painted`]) are scrolled too: they show
    /// the offset once the renderer took it (see
    /// [`CompositorScrollers::take_updates`]).
    pub fn key(&mut self, chain: &[u64], key: KeyScroll, time: f64, animate: bool) -> WheelOutcome {
        self.scroll_chain(chain, |n| key.delta(n.port), 1.0, false, time, animate)
    }

    /// Scrolls the innermost scroller of `chain` that can move by its
    /// `delta` (see [`CompositorScrollers::wheel`]); scrollers with
    /// [`MainThreadReasons`] stop the search when `wheel`.
    fn scroll_chain(
        &mut self,
        chain: &[u64],
        delta: impl Fn(&ScrollNode) -> Vec2,
        min_overflow: f32,
        wheel: bool,
        time: f64,
        animate: bool,
    ) -> WheelOutcome {
        if chain.contains(&FOREIGN_SCROLLER) {
            return WheelOutcome::MainThread;
        }
        for &id in chain.iter().rev() {
            let Some(i) = self.find(id) else {
                return WheelOutcome::MainThread;
            };
            let s = &self.scrollers[i];
            if wheel && s.node.main_thread.any() {
                return WheelOutcome::MainThread;
            }
            let d = delta(&s.node);
            // Successive notches add up from where the animation ends.
            if s.node.can_scroll_by(s.target, d.x, d.y, min_overflow) {
                let step = |d: f32, user: bool| if user { d } else { 0.0 };
                let to = Vec2::new(
                    s.target.x + step(d.x, s.node.user.0),
                    s.target.y + step(d.y, s.node.user.1),
                );
                self.scroll_to(id, to, time, animate);
                return WheelOutcome::Scrolled(id);
            }
            if s.node.contains_overscroll(d.x, d.y) {
                return WheelOutcome::Contained;
            }
        }
        WheelOutcome::Document
    }

    /// The scroller offsets that changed since the last call (for the
    /// renderer), with the number of this update; `None` if none changed.
    pub fn take_updates(&mut self, time: f64) -> Option<(u64, Vec<(u64, Vec2)>)> {
        let seq = self.seq + 1;
        let mut out = Vec::new();
        for s in &mut self.scrollers {
            let now = s.offset(time);
            if now != s.sent {
                s.sent = now;
                s.sent_seq = seq;
                out.push((s.node.id, now));
            }
        }
        if out.is_empty() {
            return None;
        }
        self.seq = seq;
        Some((seq, out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: u64, parent: Option<u64>, max_y: f32) -> ScrollNode {
        ScrollNode {
            id,
            parent,
            max: Vec2::new(0.0, max_y),
            offset: Vec2::ZERO,
            port: Size::new(100.0, 200.0),
            user: (true, true),
            overscroll: (Overscroll::Auto, Overscroll::Auto),
            main_thread: MainThreadReasons::NONE,
            scrollbar: ScrollbarStyle::default(),
        }
    }

    #[test]
    fn offsets_look_up_by_id() {
        let o = ScrollerOffsets::new(vec![(7, Vec2::new(0.0, 5.0)), (3, Vec2::new(1.0, 2.0))]);
        assert_eq!(o.get(3), Some(Vec2::new(1.0, 2.0)));
        assert_eq!(o.get(4), None);
        let g = ScrollerGroup {
            id: 7,
            painted: Vec2::new(0.0, 20.0),
        };
        assert_eq!(o.delta(&g), Vec2::new(0.0, 15.0));
        let unknown = ScrollerGroup { id: 9, ..g };
        assert_eq!(o.delta(&unknown), Vec2::ZERO);
    }

    #[test]
    fn wheel_scrolls_the_innermost_scroller_and_chains_at_its_edge() {
        // (Each event a gesture of its own: see `wheel_gestures_latch`.)
        let mut c = CompositorScrollers::new();
        c.update_tree(&[node(1, None, 500.0), node(2, Some(1), 100.0)], 0, 0.0);
        assert_eq!(
            c.wheel(&[1, 2], 0.0, 60.0, 1.0, false),
            WheelOutcome::Scrolled(2)
        );
        assert_eq!(c.offset(2, 0.0), Some(Vec2::new(0.0, 60.0)));
        // Clamped at the end of its range.
        assert_eq!(
            c.wheel(&[1, 2], 0.0, 60.0, 2.0, false),
            WheelOutcome::Scrolled(2)
        );
        assert_eq!(c.offset(2, 0.0), Some(Vec2::new(0.0, 100.0)));
        // At its end: the outer scroller moves.
        assert_eq!(
            c.wheel(&[1, 2], 0.0, 60.0, 3.0, false),
            WheelOutcome::Scrolled(1)
        );
        assert_eq!(c.offset(1, 0.0), Some(Vec2::new(0.0, 60.0)));
        // Up: the inner one again.
        assert_eq!(
            c.wheel(&[1, 2], 0.0, -10.0, 4.0, false),
            WheelOutcome::Scrolled(2)
        );
        // Neither can scroll horizontally: the document.
        assert_eq!(
            c.wheel(&[1, 2], 40.0, 0.0, 5.0, false),
            WheelOutcome::Document
        );
        assert_eq!(c.wheel(&[], 0.0, 40.0, 6.0, false), WheelOutcome::Document);
    }

    #[test]
    fn small_overflow_and_hidden_axes_do_not_take_the_wheel() {
        let mut c = CompositorScrollers::new();
        let mut small = node(1, None, 10.0);
        small.max = Vec2::new(0.0, 10.0);
        let mut hidden = node(2, None, 300.0);
        hidden.user = (true, false);
        c.update_tree(&[small, hidden], 0, 0.0);
        assert_eq!(c.wheel(&[1], 0.0, 40.0, 0.0, false), WheelOutcome::Document);
        assert_eq!(c.wheel(&[2], 0.0, 40.0, 0.0, false), WheelOutcome::Document);
    }

    #[test]
    fn main_thread_scrollers_and_unknown_ids_go_to_the_renderer() {
        let mut c = CompositorScrollers::new();
        let mut sticky = node(1, None, 500.0);
        sticky.main_thread = MainThreadReasons::STICKY_DESCENDANTS;
        c.update_tree(&[sticky, node(2, Some(1), 0.0)], 0, 0.0);
        // The inner one cannot move: the wheel reaches the main-thread one.
        assert_eq!(
            c.wheel(&[1, 2], 0.0, 40.0, 0.0, false),
            WheelOutcome::MainThread
        );
        assert_eq!(
            c.wheel(&[99], 0.0, 40.0, 0.0, false),
            WheelOutcome::MainThread
        );
        // Another document's scrollers (an out-of-process frame).
        assert_eq!(
            c.wheel(&[FOREIGN_SCROLLER, 2], 0.0, -40.0, 0.0, false),
            WheelOutcome::MainThread
        );
        assert_eq!(c.offset(1, 0.0), Some(Vec2::ZERO));
    }

    #[test]
    fn overscroll_contain_stops_chaining() {
        let mut c = CompositorScrollers::new();
        let mut inner = node(2, Some(1), 50.0);
        inner.overscroll.1 = Overscroll::Contain;
        c.update_tree(&[node(1, None, 500.0), inner], 0, 0.0);
        c.scroll_to(2, Vec2::new(0.0, 50.0), 0.0, false);
        assert_eq!(
            c.wheel(&[1, 2], 0.0, 40.0, 0.0, false),
            WheelOutcome::Contained
        );
        assert_eq!(c.offset(1, 0.0), Some(Vec2::ZERO));
        // Horizontal chaining is not contained.
        assert_eq!(
            c.wheel(&[1, 2], 40.0, 0.0, 0.0, false),
            WheelOutcome::Document
        );
    }

    #[test]
    fn animated_wheel_scrolling_eases_and_accumulates() {
        let mut c = CompositorScrollers::new();
        c.update_tree(&[node(1, None, 500.0)], 0, 0.0);
        c.wheel(&[1], 0.0, 100.0, 1.0, true);
        assert!(c.animating(1.05));
        let mid = c.offset(1, 1.05).expect("known").y;
        assert!(mid > 0.0 && mid < 100.0, "{mid}");
        // A second notch during the animation goes on from its target.
        c.wheel(&[1], 0.0, 100.0, 1.05, true);
        assert_eq!(c.offset(1, 2.0), Some(Vec2::new(0.0, 200.0)));
        assert!(!c.animating(2.0));
    }

    #[test]
    fn updates_are_numbered_and_reconciled_with_the_renderer() {
        let mut c = CompositorScrollers::new();
        c.update_tree(&[node(1, None, 500.0), node(2, None, 500.0)], 0, 0.0);
        assert_eq!(c.take_updates(0.0), None);
        c.wheel(&[1], 0.0, 40.0, 0.0, false);
        let (seq, offsets) = c.take_updates(0.0).expect("changed");
        assert_eq!(offsets, vec![(1, Vec2::new(0.0, 40.0))]);
        assert_eq!(c.take_updates(0.0), None);
        // A frame painted before the renderer applied the update: the
        // compositor's offset stays; a script moved scroller 2 meanwhile.
        let mut moved = node(2, None, 500.0);
        moved.offset = Vec2::new(0.0, 70.0);
        c.update_tree(&[node(1, None, 500.0), moved], seq - 1, 0.0);
        assert_eq!(c.offset(1, 0.0), Some(Vec2::new(0.0, 40.0)));
        assert_eq!(c.offset(2, 0.0), Some(Vec2::new(0.0, 70.0)));
        // Once applied, the renderer's offset wins (a script set it).
        let mut later = node(1, None, 500.0);
        later.offset = Vec2::new(0.0, 10.0);
        c.update_tree(&[later, moved], seq, 0.0);
        assert_eq!(c.offset(1, 0.0), Some(Vec2::new(0.0, 10.0)));
        // A shorter range clamps the compositor's offset.
        c.wheel(&[1], 0.0, 300.0, 0.0, false);
        c.update_tree(&[node(1, None, 100.0)], seq, 0.0);
        assert_eq!(c.offset(1, 0.0), Some(Vec2::new(0.0, 100.0)));
        // Scrollers gone from the tree are forgotten.
        assert!(c.node(2).is_none());
    }
    #[test]
    fn wheel_gestures_latch_to_their_first_scroller() {
        let mut c = CompositorScrollers::new();
        c.update_tree(&[node(1, None, 500.0), node(2, Some(1), 100.0)], 0, 0.0);
        assert_eq!(
            c.wheel(&[1, 2], 0.0, 60.0, 0.0, false),
            WheelOutcome::Scrolled(2)
        );
        assert_eq!(
            c.wheel(&[1, 2], 0.0, 60.0, 0.1, false),
            WheelOutcome::Scrolled(2)
        );
        // At its end mid-gesture: no chaining to the outer one.
        assert_eq!(
            c.wheel(&[1, 2], 0.0, 60.0, 0.2, false),
            WheelOutcome::Scrolled(2)
        );
        assert_eq!(c.offset(1, 1.0), Some(Vec2::ZERO));
        // Even with the pointer elsewhere (over the document).
        assert_eq!(
            c.wheel(&[], 0.0, 60.0, 0.3, false),
            WheelOutcome::Scrolled(2)
        );
        // A pause ends the gesture: the next one chains.
        assert_eq!(
            c.wheel(&[1, 2], 0.0, 60.0, 1.0, false),
            WheelOutcome::Scrolled(1)
        );
        // A gesture started on the document stays there.
        c.scroll_to(1, Vec2::new(0.0, 500.0), 1.0, false);
        assert_eq!(
            c.wheel(&[1, 2], 0.0, 60.0, 2.0, false),
            WheelOutcome::Document
        );
        assert_eq!(
            c.wheel(&[1, 2], 0.0, -60.0, 2.1, false),
            WheelOutcome::Document
        );
        c.end_wheel_gesture();
        assert_eq!(
            c.wheel(&[1, 2], 0.0, -60.0, 2.2, false),
            WheelOutcome::Scrolled(2)
        );
        // An axis the latched scroller cannot take ends the gesture.
        let mut wide = node(3, None, 0.0);
        wide.max = Vec2::new(300.0, 0.0);
        c.update_tree(
            &[node(1, None, 500.0), node(2, Some(1), 100.0), wide],
            0,
            3.0,
        );
        assert_eq!(
            c.wheel(&[1, 2], 0.0, 10.0, 3.0, false),
            WheelOutcome::Scrolled(2)
        );
        assert_eq!(
            c.wheel(&[3], 40.0, 0.0, 3.1, false),
            WheelOutcome::Scrolled(3)
        );
    }

    #[test]
    fn keys_scroll_the_chain_by_lines_pages_and_ends() {
        let mut c = CompositorScrollers::new();
        let mut inner = node(2, Some(1), 1000.0);
        inner.main_thread = MainThreadReasons::STICKY_DESCENDANTS;
        // A scroller too small for the wheel still takes keys.
        let mut small = node(3, Some(2), 10.0);
        small.port = Size::new(100.0, 50.0);
        c.update_tree(&[node(1, None, 500.0), inner, small], 0, 0.0);
        assert_eq!(c.chain_of(3), vec![1, 2, 3]);
        assert!(c.chain_of(9).is_empty());
        let chain = c.chain_of(3);
        assert_eq!(
            c.key(&chain, KeyScroll::Line(0.0, 1.0), 0.0, true),
            WheelOutcome::Scrolled(3)
        );
        assert_eq!(c.offset(3, 1.0), Some(Vec2::new(0.0, 10.0)));
        // At its end: the enclosing one (drawn as painted until the
        // renderer took the offset), by a page of its port.
        assert_eq!(
            c.key(&chain, KeyScroll::Page(1.0), 1.0, true),
            WheelOutcome::Scrolled(2)
        );
        assert_eq!(c.offset(2, 2.0), Some(Vec2::new(0.0, 175.0)));
        assert_eq!(c.offsets(2.0).get(2), Some(Vec2::ZERO));
        assert_eq!(
            c.key(&chain, KeyScroll::End, 2.0, true),
            WheelOutcome::Scrolled(2)
        );
        assert_eq!(c.offset(2, 3.0), Some(Vec2::new(0.0, 1000.0)));
        assert_eq!(
            c.key(&chain, KeyScroll::End, 3.0, true),
            WheelOutcome::Scrolled(1)
        );
        assert_eq!(
            c.key(&chain, KeyScroll::End, 4.0, true),
            WheelOutcome::Document
        );
        assert_eq!(
            c.key(&chain, KeyScroll::Start, 5.0, true),
            WheelOutcome::Scrolled(3)
        );
        // No horizontal overflow anywhere.
        assert_eq!(
            c.key(&chain, KeyScroll::Line(1.0, 0.0), 6.0, true),
            WheelOutcome::Document
        );
        assert_eq!(
            c.key(&[FOREIGN_SCROLLER], KeyScroll::End, 6.0, true),
            WheelOutcome::MainThread
        );
    }
}
