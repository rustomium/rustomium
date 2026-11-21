//! Vector paths (used for icons and arbitrary shapes).

use crate::geom::{CornerRadii, Point, Rect};
use serde::{Deserialize, Serialize};

/// One path element.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum PathEl {
    /// Start a new sub-path.
    MoveTo(Point),
    /// Straight line.
    LineTo(Point),
    /// Quadratic Bézier (control, end).
    QuadTo(Point, Point),
    /// Cubic Bézier (control 1, control 2, end).
    CurveTo(Point, Point, Point),
    /// Close the current sub-path.
    Close,
}

/// A vector path made of [`PathEl`]s.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Path {
    els: Vec<PathEl>,
}

/// Cubic Bézier circle constant (4/3 · (√2 − 1)).
const KAPPA: f32 = 0.552_284_8;

impl Path {
    /// An empty path.
    pub fn new() -> Self {
        Self::default()
    }

    /// The path elements.
    pub fn elements(&self) -> &[PathEl] {
        &self.els
    }

    /// Whether the path has no elements.
    pub fn is_empty(&self) -> bool {
        self.els.is_empty()
    }

    /// Starts a sub-path at `(x, y)`.
    pub fn move_to(&mut self, x: f32, y: f32) -> &mut Self {
        self.els.push(PathEl::MoveTo(Point::new(x, y)));
        self
    }

    /// Adds a line to `(x, y)`.
    pub fn line_to(&mut self, x: f32, y: f32) -> &mut Self {
        self.els.push(PathEl::LineTo(Point::new(x, y)));
        self
    }

    /// Adds a quadratic Bézier.
    pub fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) -> &mut Self {
        self.els
            .push(PathEl::QuadTo(Point::new(cx, cy), Point::new(x, y)));
        self
    }

    /// Adds a cubic Bézier.
    pub fn curve_to(
        &mut self,
        c1x: f32,
        c1y: f32,
        c2x: f32,
        c2y: f32,
        x: f32,
        y: f32,
    ) -> &mut Self {
        self.els.push(PathEl::CurveTo(
            Point::new(c1x, c1y),
            Point::new(c2x, c2y),
            Point::new(x, y),
        ));
        self
    }

    /// Closes the current sub-path.
    pub fn close(&mut self) -> &mut Self {
        self.els.push(PathEl::Close);
        self
    }

    /// Appends all elements of `other`.
    pub fn extend(&mut self, other: &Path) -> &mut Self {
        self.els.extend_from_slice(&other.els);
        self
    }

    /// Adds a circular arc around `center` from angle `start` sweeping `sweep`
    /// radians (positive is clockwise in y-down coordinates). Starts with a
    /// line (or move, if the path is empty) to the arc start.
    pub fn arc(&mut self, center: Point, radius: f32, start: f32, sweep: f32) -> &mut Self {
        let segments = ((sweep.abs() / std::f32::consts::FRAC_PI_2).ceil() as usize).max(1);
        let step = sweep / segments as f32;
        let k = 4.0 / 3.0 * (step / 4.0).tan();
        let pt = |a: f32| Point::new(center.x + radius * a.cos(), center.y + radius * a.sin());
        let p0 = pt(start);
        if self.els.is_empty() {
            self.move_to(p0.x, p0.y);
        } else {
            self.line_to(p0.x, p0.y);
        }
        let mut a = start;
        for _ in 0..segments {
            let b = a + step;
            let (pa, pb) = (pt(a), pt(b));
            let c1 = Point::new(pa.x - k * radius * a.sin(), pa.y + k * radius * a.cos());
            let c2 = Point::new(pb.x + k * radius * b.sin(), pb.y - k * radius * b.cos());
            self.curve_to(c1.x, c1.y, c2.x, c2.y, pb.x, pb.y);
            a = b;
        }
        self
    }

    /// A rectangle path.
    pub fn rect(r: Rect) -> Self {
        let mut p = Self::new();
        p.move_to(r.x0, r.y0)
            .line_to(r.x1, r.y0)
            .line_to(r.x1, r.y1)
            .line_to(r.x0, r.y1)
            .close();
        p
    }

    /// A rounded-rectangle path (radii are clamped to fit, CSS-style).
    pub fn rounded_rect(r: Rect, radii: CornerRadii) -> Self {
        let radii = clamp_radii(r, radii);
        if radii.is_zero() {
            return Self::rect(r);
        }
        let mut p = Self::new();
        let CornerRadii {
            top_left: tl,
            top_right: tr,
            bottom_right: br,
            bottom_left: bl,
        } = radii;
        p.move_to(r.x0 + tl, r.y0);
        p.line_to(r.x1 - tr, r.y0);
        if tr > 0.0 {
            p.curve_to(
                r.x1 - tr * (1.0 - KAPPA),
                r.y0,
                r.x1,
                r.y0 + tr * (1.0 - KAPPA),
                r.x1,
                r.y0 + tr,
            );
        }
        p.line_to(r.x1, r.y1 - br);
        if br > 0.0 {
            p.curve_to(
                r.x1,
                r.y1 - br * (1.0 - KAPPA),
                r.x1 - br * (1.0 - KAPPA),
                r.y1,
                r.x1 - br,
                r.y1,
            );
        }
        p.line_to(r.x0 + bl, r.y1);
        if bl > 0.0 {
            p.curve_to(
                r.x0 + bl * (1.0 - KAPPA),
                r.y1,
                r.x0,
                r.y1 - bl * (1.0 - KAPPA),
                r.x0,
                r.y1 - bl,
            );
        }
        p.line_to(r.x0, r.y0 + tl);
        if tl > 0.0 {
            p.curve_to(
                r.x0,
                r.y0 + tl * (1.0 - KAPPA),
                r.x0 + tl * (1.0 - KAPPA),
                r.y0,
                r.x0 + tl,
                r.y0,
            );
        }
        p.close();
        p
    }

    /// An ellipse inscribed in `r`.
    pub fn ellipse(r: Rect) -> Self {
        let (cx, cy) = ((r.x0 + r.x1) / 2.0, (r.y0 + r.y1) / 2.0);
        let (rx, ry) = (r.width() / 2.0, r.height() / 2.0);
        let (kx, ky) = (rx * KAPPA, ry * KAPPA);
        let mut p = Self::new();
        p.move_to(cx + rx, cy)
            .curve_to(cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry)
            .curve_to(cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy)
            .curve_to(cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry)
            .curve_to(cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy)
            .close();
        p
    }

    /// A circle.
    pub fn circle(center: Point, radius: f32) -> Self {
        Self::ellipse(Rect::new(
            center.x - radius,
            center.y - radius,
            center.x + radius,
            center.y + radius,
        ))
    }

    /// A closed polygon.
    pub fn polygon(points: &[Point]) -> Self {
        let mut p = Self::new();
        for (i, pt) in points.iter().enumerate() {
            if i == 0 {
                p.move_to(pt.x, pt.y);
            } else {
                p.line_to(pt.x, pt.y);
            }
        }
        if !points.is_empty() {
            p.close();
        }
        p
    }
}

/// Scales radii down uniformly so adjacent radii never overlap (CSS rule).
pub(crate) fn clamp_radii(r: Rect, radii: CornerRadii) -> CornerRadii {
    let (w, h) = (r.width().max(0.0), r.height().max(0.0));
    let mut f: f32 = 1.0;
    let check = |sum: f32, len: f32, f: &mut f32| {
        if sum > len && sum > 0.0 {
            *f = f.min(len / sum);
        }
    };
    check(radii.top_left + radii.top_right, w, &mut f);
    check(radii.bottom_left + radii.bottom_right, w, &mut f);
    check(radii.top_left + radii.bottom_left, h, &mut f);
    check(radii.top_right + radii.bottom_right, h, &mut f);
    CornerRadii {
        top_left: radii.top_left.max(0.0) * f,
        top_right: radii.top_right.max(0.0) * f,
        bottom_right: radii.bottom_right.max(0.0) * f,
        bottom_left: radii.bottom_left.max(0.0) * f,
    }
}
