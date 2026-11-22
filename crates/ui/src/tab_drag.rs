//! Tab dragging geometry (UI-004): reordering tabs in the strip, tearing a
//! tab off into a new window and dropping it into another window's strip.
//!
//! Everything here is a pure function of rectangles and pointer positions
//! (logical px), so the rules are testable without a window. The shell
//! keeps the drag state and applies these rules; the application moves
//! tabs between windows.

use rustomium_gfx::{Point, Rect, Size};

/// Distance (logical px, along either axis) the pointer must move with the
/// button down before a press on a tab becomes a drag; shorter movements
/// still select the tab.
pub const DRAG_THRESHOLD: f32 = 5.0;

/// Distance (logical px) the pointer must leave the tab strip vertically
/// (or the window horizontally) before a dragged tab is torn off into a
/// new window.
pub const TEAR_OFF_THRESHOLD: f32 = 36.0;

/// Vertical slack (logical px) around another window's tab strip in which
/// a dragged tab can be dropped into it.
pub const DROP_SLACK: f32 = 12.0;

/// Duration (seconds) of the slide of tabs moving out of the way.
pub const SLIDE_DURATION: f64 = 0.15;

/// Whether the pointer moved far enough from the `press` to start a drag.
pub fn exceeds_drag_threshold(press: Point, pos: Point) -> bool {
    (pos.x - press.x).abs() > DRAG_THRESHOLD || (pos.y - press.y).abs() > DRAG_THRESHOLD
}

/// Whether a tab dragged to `pos` is torn off: the pointer is more than
/// [`TEAR_OFF_THRESHOLD`] above or below the `strip`, or that far outside
/// the window (`window` is its logical size) horizontally.
pub fn is_tear_off(strip: Rect, window: Size, pos: Point) -> bool {
    pos.y < strip.y0 - TEAR_OFF_THRESHOLD
        || pos.y > strip.y1 + TEAR_OFF_THRESHOLD
        || pos.x < -TEAR_OFF_THRESHOLD
        || pos.x > window.width + TEAR_OFF_THRESHOLD
}

/// The left edge of a dragged tab of `width` whose left edge would be at
/// `x0`, kept within `[min, max]` (the extent of the tabs).
pub fn clamp_tab_x(x0: f32, width: f32, min: f32, max: f32) -> f32 {
    x0.min(max - width).max(min)
}

/// The slot a dragged tab whose centre is at `center_x` belongs to: the
/// first slot (tab rectangles in strip order, as laid out without drag
/// offsets) that ends right of the centre, or the last one. A tab moves
/// to its neighbour's slot once it covers half of it, in both directions.
pub fn slot_index(slots: &[Rect], center_x: f32) -> usize {
    slots
        .iter()
        .position(|r| center_x < r.x1)
        .unwrap_or(slots.len().saturating_sub(1))
}

/// The index at which a tab dropped at `x` is inserted among the tabs in
/// `slots`: before the first tab whose centre is right of `x`.
pub fn insertion_index(slots: &[Rect], x: f32) -> usize {
    slots.iter().filter(|r| r.center().x < x).count()
}

/// The x position of the insertion marker for inserting at `index`:
/// the left edge of that tab, or the right edge of the last one; `None`
/// without tabs.
pub fn insertion_x(slots: &[Rect], index: usize) -> Option<f32> {
    match slots.get(index) {
        Some(r) => Some(r.x0),
        None => slots.last().map(|r| r.x1),
    }
}

/// Whether `pos` is over a tab strip (`strip` in the same window's
/// coordinates) for dropping a tab, with [`DROP_SLACK`] above and below.
pub fn over_strip(strip: Rect, pos: Point) -> bool {
    pos.x >= strip.x0
        && pos.x < strip.x1
        && pos.y >= strip.y0 - DROP_SLACK
        && pos.y < strip.y1 + DROP_SLACK
}

/// Moves the element at `from` to index `to` (both clamped), shifting the
/// ones in between.
pub fn move_item<T>(items: &mut Vec<T>, from: usize, to: usize) {
    if items.is_empty() || from >= items.len() {
        return;
    }
    let to = to.min(items.len() - 1);
    let item = items.remove(from);
    items.insert(to, item);
}

/// Where the element at `index` ends up after [`move_item`] moved `from`
/// to `to` (e.g. the active tab).
pub fn index_after_move(index: usize, from: usize, to: usize) -> usize {
    if index == from {
        to
    } else if from < index && index <= to {
        index - 1
    } else if to <= index && index < from {
        index + 1
    } else {
        index
    }
}

/// The index for moving the tab at `index` one step left (`delta < 0`) or
/// right, clamped to the `count` tabs (Ctrl+Shift+PageUp/PageDown).
pub fn step_index(index: usize, delta: i32, count: usize) -> usize {
    let last = count.saturating_sub(1) as i64;
    (index as i64 + i64::from(delta)).clamp(0, last) as usize
}

/// A slide animation of a tab moving out of the way: its visual offset
/// starts at `from` px and eases to zero over [`SLIDE_DURATION`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Slide {
    /// Offset (px) at the start.
    pub from: f32,
    /// Start time (seconds).
    pub start: f64,
}

impl Slide {
    /// The offset at `time` (ease-out cubic).
    pub fn offset(&self, time: f64) -> f32 {
        let t = ((time - self.start) / SLIDE_DURATION).clamp(0.0, 1.0) as f32;
        self.from * (1.0 - t).powi(3)
    }

    /// Whether the slide has finished at `time`.
    pub fn done(&self, time: f64) -> bool {
        time >= self.start + SLIDE_DURATION
    }
}
