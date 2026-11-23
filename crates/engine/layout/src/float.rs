//! Float placement within a block formatting context.
//!
//! CSS 2 §9.5.1 (float rules): <https://www.w3.org/TR/CSS2/visuren.html#float-rules>
//! CSS 2 §9.5.2 (clear): <https://www.w3.org/TR/CSS2/visuren.html#flow-control>
//!
//! Coordinates are those of the formatting context root (its border box).

use rustomium_style::computed::{Clear, Float};

use crate::geom::Rect;

#[derive(Debug, Clone, Copy)]
struct Placed {
    /// Margin box.
    rect: Rect,
    side: Float,
}

/// The floats placed so far in one block formatting context.
#[derive(Debug, Default)]
pub(crate) struct FloatContext {
    floats: Vec<Placed>,
    /// Rule 5: a float's top may not be above the top of an earlier float.
    last_top: f32,
    /// Rule 6/7 helpers: lowest bottom per side.
    left_bottom: f32,
    right_bottom: f32,
    /// The smallest y at which the floats were queried since the last
    /// [`FloatContext::take_queries`] (see `incremental`: a layout that
    /// only queried below every float was not affected by them).
    queried: std::cell::Cell<Option<f32>>,
}

impl FloatContext {
    pub(crate) fn is_empty(&self) -> bool {
        self.floats.is_empty()
    }

    /// Number of floats placed.
    pub(crate) fn len(&self) -> usize {
        self.floats.len()
    }

    /// Notes a query of the floats at `y`.
    pub(crate) fn note_query(&self, y: f32) {
        let q = self.queried.get().map_or(y, |q| q.min(y));
        self.queried.set(Some(q));
    }

    /// The smallest y queried since the last call (and starts over).
    pub(crate) fn take_queries(&self) -> Option<f32> {
        self.queried.take()
    }

    /// Left and right limits of the space available between `left` and
    /// `right` for the band `[top, bottom)` (`bottom > top`).
    pub(crate) fn available(&self, top: f32, bottom: f32, left: f32, right: f32) -> (f32, f32) {
        self.note_query(top);
        let bottom = bottom.max(top + 0.01);
        let (mut l, mut r) = (left, right);
        if top >= self.left_bottom.max(self.right_bottom) {
            return (l, r);
        }
        for f in &self.floats {
            if f.rect.y < bottom && f.rect.bottom() > top && f.rect.height > 0.0 {
                match f.side {
                    Float::Left => l = l.max(f.rect.right()),
                    Float::Right => r = r.min(f.rect.x),
                    Float::None => {}
                }
            }
        }
        (l, r)
    }

    /// The smallest float bottom below `y`, if any (where space may widen).
    pub(crate) fn next_bottom_after(&self, y: f32) -> Option<f32> {
        self.floats
            .iter()
            .map(|f| f.rect.bottom())
            .filter(|&b| b > y)
            .min_by(f32::total_cmp)
    }

    /// Places a float with a margin box of `width` × `height`, not above
    /// `min_y`, inside `[left, right]`. Returns the margin box.
    pub(crate) fn place(
        &mut self,
        side: Float,
        width: f32,
        height: f32,
        min_y: f32,
        left: f32,
        right: f32,
    ) -> Rect {
        let mut y = min_y.max(self.last_top);
        // Bounded: each iteration moves below at least one float.
        for _ in 0..=self.floats.len() + 1 {
            let (l, r) = self.available(y, y + height.max(0.01), left, right);
            let fits = r - l >= width - 0.01;
            // A float wider than the containing block is placed as soon as no
            // other float narrows the space.
            if fits || (l <= left && r >= right) {
                let x = match side {
                    Float::Right => r - width,
                    _ => l,
                };
                let rect = Rect::new(x, y, width, height);
                self.push(side, rect);
                return rect;
            }
            match self.next_bottom_after(y) {
                Some(b) => y = b,
                None => break,
            }
        }
        let x = match side {
            Float::Right => right - width,
            _ => left,
        };
        let rect = Rect::new(x, y, width, height);
        self.push(side, rect);
        rect
    }

    fn push(&mut self, side: Float, rect: Rect) {
        self.last_top = self.last_top.max(rect.y);
        match side {
            Float::Left => self.left_bottom = self.left_bottom.max(rect.bottom()),
            Float::Right => self.right_bottom = self.right_bottom.max(rect.bottom()),
            Float::None => {}
        }
        self.floats.push(Placed { rect, side });
    }

    /// The y a box with `clear` must be moved to (bottom of the relevant
    /// floats), if any float is affected.
    pub(crate) fn clearance_y(&self, clear: Clear) -> Option<f32> {
        if self.floats.is_empty() {
            return None;
        }
        let y = match clear {
            Clear::None => return None,
            Clear::Left => self.left_bottom,
            Clear::Right => self.right_bottom,
            Clear::Both => self.left_bottom.max(self.right_bottom),
        };
        let any = self.floats.iter().any(|f| match clear {
            Clear::Left => f.side == Float::Left,
            Clear::Right => f.side == Float::Right,
            _ => true,
        });
        any.then_some(y)
    }

    /// Lowest float bottom (BFC roots grow to contain their floats, §10.6.7).
    pub(crate) fn max_bottom(&self) -> Option<f32> {
        if self.floats.is_empty() {
            None
        } else {
            Some(self.left_bottom.max(self.right_bottom))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_stack_side_by_side_then_wrap() {
        let mut fc = FloatContext::default();
        let a = fc.place(Float::Left, 100.0, 50.0, 0.0, 0.0, 250.0);
        let b = fc.place(Float::Left, 100.0, 30.0, 0.0, 0.0, 250.0);
        let c = fc.place(Float::Left, 100.0, 10.0, 0.0, 0.0, 250.0);
        assert_eq!((a.x, a.y), (0.0, 0.0));
        assert_eq!((b.x, b.y), (100.0, 0.0));
        // Does not fit next to a and b; moves below b (the first bottom).
        assert_eq!((c.x, c.y), (100.0, 30.0));
        let r = fc.place(Float::Right, 40.0, 10.0, 0.0, 0.0, 250.0);
        // Rule 5: not above the earlier float's top.
        assert_eq!((r.x, r.y), (210.0, 30.0));
        assert_eq!(fc.available(0.0, 10.0, 0.0, 250.0), (200.0, 250.0));
        assert_eq!(fc.clearance_y(Clear::Left), Some(50.0));
        assert_eq!(fc.clearance_y(Clear::Right), Some(40.0));
    }
}
