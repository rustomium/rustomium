//! Path building (HTML §4.12.5.1.13 "Building paths"): the current default
//! path of a context and `Path2D` objects.
//!
//! A builder optionally maps every point by a matrix as it is added (the
//! context's current transformation matrix; `Path2D` objects use none).

use std::f64::consts::{PI, TAU};

use rustomium_gfx::canvas::{CanvasPath, Matrix, PathEl, apply, invert};

/// Most elements in one path (protects against runaway scripts).
pub const MAX_ELEMENTS: usize = 4_000_000;

/// A path under construction.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PathBuilder {
    /// The path (in the builder's output space).
    pub path: CanvasPath,
    /// Start of the current subpath (output space).
    start: Option<(f64, f64)>,
    /// The last point (output space), if there is a subpath.
    last: Option<(f64, f64)>,
}

fn finite(v: &[f64]) -> bool {
    v.iter().all(|x| x.is_finite())
}

/// A corner radius `(rx, ry)` of `roundRect()`.
pub type Radius = (f64, f64);

/// Errors of path methods (thrown as DOM exceptions / RangeErrors by the
/// bindings).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathError {
    /// A negative radius (`IndexSizeError`).
    NegativeRadius,
}

impl PathBuilder {
    /// An empty path.
    pub fn new() -> Self {
        Self::default()
    }

    /// Empties the path (`beginPath()`).
    pub fn clear(&mut self) {
        self.path.els.clear();
        self.start = None;
        self.last = None;
    }

    /// Whether the path has any subpath.
    pub fn has_subpaths(&self) -> bool {
        self.last.is_some()
    }

    /// The last point, in output space.
    pub fn last_point(&self) -> Option<(f64, f64)> {
        self.last
    }

    fn push(&mut self, el: PathEl) {
        if self.path.els.len() < MAX_ELEMENTS {
            self.path.els.push(el);
        }
    }

    fn move_out(&mut self, x: f64, y: f64) {
        // Consecutive move-tos: only the last one matters.
        if let Some(PathEl::MoveTo(..)) = self.path.els.last() {
            self.path.els.pop();
        }
        self.push(PathEl::MoveTo(x, y));
        self.start = Some((x, y));
        self.last = Some((x, y));
    }

    fn line_out(&mut self, x: f64, y: f64) {
        if self.last.is_none() {
            self.move_out(x, y);
            return;
        }
        self.push(PathEl::LineTo(x, y));
        self.last = Some((x, y));
    }

    fn cubic_out(&mut self, p: [(f64, f64); 3]) {
        self.push(PathEl::CubicTo(
            p[0].0, p[0].1, p[1].0, p[1].1, p[2].0, p[2].1,
        ));
        self.last = Some(p[2]);
    }

    /// `moveTo()`.
    pub fn move_to(&mut self, m: &Matrix, x: f64, y: f64) {
        if !finite(&[x, y]) {
            return;
        }
        let (x, y) = apply(m, x, y);
        self.move_out(x, y);
    }

    /// `lineTo()`.
    pub fn line_to(&mut self, m: &Matrix, x: f64, y: f64) {
        if !finite(&[x, y]) {
            return;
        }
        let (x, y) = apply(m, x, y);
        if self.last.is_none() {
            self.move_out(x, y);
        }
        self.line_out(x, y);
    }

    /// `closePath()`.
    pub fn close_path(&mut self) {
        if self.last.is_none() {
            return;
        }
        if let Some(PathEl::Close) = self.path.els.last() {
            return;
        }
        self.push(PathEl::Close);
        if let Some((x, y)) = self.start {
            // A new subpath starts at the closed one's first point.
            self.push(PathEl::MoveTo(x, y));
            self.last = Some((x, y));
        }
    }

    /// `quadraticCurveTo()`.
    pub fn quadratic_curve_to(&mut self, m: &Matrix, cx: f64, cy: f64, x: f64, y: f64) {
        if !finite(&[cx, cy, x, y]) {
            return;
        }
        let (cx, cy) = apply(m, cx, cy);
        let (x, y) = apply(m, x, y);
        if self.last.is_none() {
            self.move_out(cx, cy);
        }
        self.push(PathEl::QuadTo(cx, cy, x, y));
        self.last = Some((x, y));
    }

    /// `bezierCurveTo()`.
    #[allow(clippy::too_many_arguments)]
    pub fn bezier_curve_to(
        &mut self,
        m: &Matrix,
        c1x: f64,
        c1y: f64,
        c2x: f64,
        c2y: f64,
        x: f64,
        y: f64,
    ) {
        if !finite(&[c1x, c1y, c2x, c2y, x, y]) {
            return;
        }
        let c1 = apply(m, c1x, c1y);
        let c2 = apply(m, c2x, c2y);
        let e = apply(m, x, y);
        if self.last.is_none() {
            self.move_out(c1.0, c1.1);
        }
        self.cubic_out([c1, c2, e]);
    }

    /// `arcTo()`.
    #[allow(clippy::too_many_arguments)]
    pub fn arc_to(
        &mut self,
        m: &Matrix,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        r: f64,
    ) -> Result<(), PathError> {
        if !finite(&[x1, y1, x2, y2, r]) {
            return Ok(());
        }
        if r < 0.0 {
            return Err(PathError::NegativeRadius);
        }
        if self.last.is_none() {
            let (dx, dy) = apply(m, x1, y1);
            self.move_out(dx, dy);
        }
        // The last point in user space.
        let Some(last) = self.last else {
            return Ok(());
        };
        let Some(inv) = invert(m) else {
            return Ok(());
        };
        let (x0, y0) = apply(&inv, last.0, last.1);
        let same = |a: (f64, f64), b: (f64, f64)| a == b;
        let p0 = (x0, y0);
        let p1 = (x1, y1);
        let p2 = (x2, y2);
        // Collinear points (or a zero radius): a straight line to p1.
        let cross = (p1.0 - p0.0) * (p2.1 - p1.1) - (p1.1 - p0.1) * (p2.0 - p1.0);
        if same(p0, p1) || same(p1, p2) || r == 0.0 || cross.abs() < 1e-12 * (1.0 + r * r) {
            let (dx, dy) = apply(m, x1, y1);
            self.line_out(dx, dy);
            return Ok(());
        }
        // Tangent points of the circle touching both lines.
        let v0 = (p0.0 - p1.0, p0.1 - p1.1);
        let v2 = (p2.0 - p1.0, p2.1 - p1.1);
        let l0 = (v0.0 * v0.0 + v0.1 * v0.1).sqrt();
        let l2 = (v2.0 * v2.0 + v2.1 * v2.1).sqrt();
        let cos = ((v0.0 * v2.0 + v0.1 * v2.1) / (l0 * l2)).clamp(-1.0, 1.0);
        let angle = cos.acos();
        let tan_half = (angle / 2.0).tan();
        if tan_half == 0.0 || !tan_half.is_finite() {
            let (dx, dy) = apply(m, x1, y1);
            self.line_out(dx, dy);
            return Ok(());
        }
        let d = r / tan_half;
        let t0 = (p1.0 + v0.0 / l0 * d, p1.1 + v0.1 / l0 * d);
        let t2 = (p1.0 + v2.0 / l2 * d, p1.1 + v2.1 / l2 * d);
        // Centre: from t0 perpendicular to v0 towards p2's side.
        let (nx, ny) = (-v0.1 / l0, v0.0 / l0);
        let side = if nx * v2.0 + ny * v2.1 > 0.0 {
            1.0
        } else {
            -1.0
        };
        let c = (t0.0 + nx * r * side, t0.1 + ny * r * side);
        let a0 = (t0.1 - c.1).atan2(t0.0 - c.0);
        let a1 = (t2.1 - c.1).atan2(t2.0 - c.0);
        let ccw = cross < 0.0;
        let (dx, dy) = apply(m, t0.0, t0.1);
        self.line_out(dx, dy);
        let mut sweep = a1 - a0;
        if ccw && sweep > 0.0 {
            sweep -= TAU;
        } else if !ccw && sweep < 0.0 {
            sweep += TAU;
        }
        self.arc_segments(m, c, (r, r), 0.0, a0, sweep);
        Ok(())
    }

    /// `arc()`.
    #[allow(clippy::too_many_arguments)]
    pub fn arc(
        &mut self,
        m: &Matrix,
        x: f64,
        y: f64,
        r: f64,
        start: f64,
        end: f64,
        ccw: bool,
    ) -> Result<(), PathError> {
        self.ellipse(m, x, y, r, r, 0.0, start, end, ccw)
    }

    /// `ellipse()`.
    #[allow(clippy::too_many_arguments)]
    pub fn ellipse(
        &mut self,
        m: &Matrix,
        x: f64,
        y: f64,
        rx: f64,
        ry: f64,
        rotation: f64,
        start: f64,
        end: f64,
        ccw: bool,
    ) -> Result<(), PathError> {
        if !finite(&[x, y, rx, ry, rotation, start, end]) {
            return Ok(());
        }
        if rx < 0.0 || ry < 0.0 {
            return Err(PathError::NegativeRadius);
        }
        let sweep = sweep_angle(start, end, ccw);
        let start_pt = ellipse_point((x, y), (rx, ry), rotation, start);
        let (sx, sy) = apply(m, start_pt.0, start_pt.1);
        if self.last.is_some() {
            self.line_out(sx, sy);
        } else {
            self.move_out(sx, sy);
        }
        if sweep == 0.0 || (rx == 0.0 && ry == 0.0) {
            if rx == 0.0 || ry == 0.0 {
                // Degenerate: a line along the end point.
                let e = ellipse_point((x, y), (rx, ry), rotation, start + sweep);
                let (ex, ey) = apply(m, e.0, e.1);
                self.line_out(ex, ey);
            }
            return Ok(());
        }
        self.arc_segments(m, (x, y), (rx, ry), rotation, start, sweep);
        Ok(())
    }

    /// Appends cubic segments of an elliptical arc (the current point is
    /// at its start).
    fn arc_segments(
        &mut self,
        m: &Matrix,
        c: (f64, f64),
        r: (f64, f64),
        rotation: f64,
        start: f64,
        sweep: f64,
    ) {
        let n = ((sweep.abs() / (PI / 2.0)).ceil() as usize).clamp(1, 64);
        let step = sweep / n as f64;
        let k = 4.0 / 3.0 * (step / 4.0).tan();
        let (cr, sr) = (rotation.cos(), rotation.sin());
        let map = |px: f64, py: f64| {
            let (ux, uy) = (px * r.0, py * r.1);
            let ex = c.0 + ux * cr - uy * sr;
            let ey = c.1 + ux * sr + uy * cr;
            apply(m, ex, ey)
        };
        let mut a = start;
        for _ in 0..n {
            let b = a + step;
            let (ca, sa) = (a.cos(), a.sin());
            let (cb, sb) = (b.cos(), b.sin());
            let p1 = map(ca - k * sa, sa + k * ca);
            let p2 = map(cb + k * sb, sb - k * cb);
            let p3 = map(cb, sb);
            self.cubic_out([p1, p2, p3]);
            a = b;
        }
    }

    /// `rect()`.
    pub fn rect(&mut self, m: &Matrix, x: f64, y: f64, w: f64, h: f64) {
        if !finite(&[x, y, w, h]) {
            return;
        }
        let p = |px: f64, py: f64| apply(m, px, py);
        let (a, b, c, d) = (p(x, y), p(x + w, y), p(x + w, y + h), p(x, y + h));
        self.move_out(a.0, a.1);
        self.push(PathEl::LineTo(b.0, b.1));
        self.push(PathEl::LineTo(c.0, c.1));
        self.push(PathEl::LineTo(d.0, d.1));
        self.push(PathEl::Close);
        self.push(PathEl::MoveTo(a.0, a.1));
        self.start = Some(a);
        self.last = Some(a);
    }

    /// `roundRect()` with normalized radii `[upper left, upper right, lower
    /// right, lower left]` (validated by the caller).
    pub fn round_rect(&mut self, m: &Matrix, x: f64, y: f64, w: f64, h: f64, radii: [Radius; 4]) {
        if !finite(&[x, y, w, h]) {
            return;
        }
        let [mut ul, mut ur, mut lr, mut ll] = radii;
        let (mut x0, mut y0, mut w0, mut h0) = (x, y, w, h);
        // Negative sizes flip the rectangle (and its corners).
        if w0 < 0.0 {
            std::mem::swap(&mut ul, &mut ur);
            std::mem::swap(&mut ll, &mut lr);
            x0 += w0;
            w0 = -w0;
        }
        if h0 < 0.0 {
            std::mem::swap(&mut ul, &mut ll);
            std::mem::swap(&mut ur, &mut lr);
            y0 += h0;
            h0 = -h0;
        }
        // Scale overlapping radii down.
        let top = ul.0 + ur.0;
        let right = ur.1 + lr.1;
        let bottom = lr.0 + ll.0;
        let left = ul.1 + ll.1;
        let mut scale = 1.0f64;
        for (len, sum) in [(w0, top), (h0, right), (w0, bottom), (h0, left)] {
            if sum > 0.0 {
                scale = scale.min(len / sum);
            }
        }
        if scale < 1.0 {
            for r in [&mut ul, &mut ur, &mut lr, &mut ll] {
                r.0 *= scale;
                r.1 *= scale;
            }
        }
        let (x1, y1) = (x0 + w0, y0 + h0);
        let p = |px: f64, py: f64| apply(m, px, py);
        let first = self.path.els.len();
        let s = p(x0 + ul.0, y0);
        self.move_out(s.0, s.1);
        let e = p(x1 - ur.0, y0);
        self.line_out(e.0, e.1);
        self.corner(m, (x1 - ur.0, y0 + ur.1), ur, -PI / 2.0);
        let e = p(x1, y1 - lr.1);
        self.line_out(e.0, e.1);
        self.corner(m, (x1 - lr.0, y1 - lr.1), lr, 0.0);
        let e = p(x0 + ll.0, y1);
        self.line_out(e.0, e.1);
        self.corner(m, (x0 + ll.0, y1 - ll.1), ll, PI / 2.0);
        let e = p(x0, y0 + ul.1);
        self.line_out(e.0, e.1);
        self.corner(m, (x0 + ul.0, y0 + ul.1), ul, PI);
        // Flipping one axis reverses the direction (for the winding rule).
        if (w < 0.0) != (h < 0.0) {
            reverse_subpath(&mut self.path.els, first);
        }
        self.close_path();
        let o = p(x, y);
        self.move_out(o.0, o.1);
    }

    fn corner(&mut self, m: &Matrix, c: (f64, f64), r: Radius, start: f64) {
        if r.0 <= 0.0 || r.1 <= 0.0 {
            return;
        }
        self.arc_segments(m, c, r, 0.0, start, PI / 2.0);
    }

    /// Appends `other` mapped by `t` (then by this builder's matrix `m`),
    /// as `Path2D.addPath()`.
    pub fn add_path(&mut self, m: &Matrix, other: &CanvasPath, t: &Matrix) {
        let full = rustomium_gfx::canvas::multiply(m, t);
        let mapped = other.transformed(&full);
        for el in mapped.els {
            match el {
                PathEl::MoveTo(x, y) => self.move_out(x, y),
                PathEl::LineTo(x, y) => self.line_out(x, y),
                PathEl::QuadTo(a, b, x, y) => {
                    if self.last.is_none() {
                        self.move_out(a, b);
                    }
                    self.push(PathEl::QuadTo(a, b, x, y));
                    self.last = Some((x, y));
                }
                PathEl::CubicTo(a, b, c, d, x, y) => {
                    if self.last.is_none() {
                        self.move_out(a, b);
                    }
                    self.cubic_out([(a, b), (c, d), (x, y)]);
                }
                PathEl::Close => self.close_path(),
            }
        }
    }
}

/// Reverses the open subpath starting at `els[from]` (a move-to followed
/// by lines and curves).
fn reverse_subpath(els: &mut Vec<PathEl>, from: usize) {
    let seg = els.split_off(from);
    let mut pts = Vec::new();
    let mut cur = (0.0, 0.0);
    for el in &seg {
        match *el {
            PathEl::MoveTo(x, y) => cur = (x, y),
            PathEl::LineTo(x, y) => {
                pts.push((cur, *el));
                cur = (x, y);
            }
            PathEl::QuadTo(_, _, x, y) | PathEl::CubicTo(_, _, _, _, x, y) => {
                pts.push((cur, *el));
                cur = (x, y);
            }
            PathEl::Close => {}
        }
    }
    els.push(PathEl::MoveTo(cur.0, cur.1));
    for (start, el) in pts.into_iter().rev() {
        els.push(match el {
            PathEl::QuadTo(a, b, _, _) => PathEl::QuadTo(a, b, start.0, start.1),
            PathEl::CubicTo(a, b, c, d, _, _) => PathEl::CubicTo(c, d, a, b, start.0, start.1),
            _ => PathEl::LineTo(start.0, start.1),
        });
    }
}

fn ellipse_point(c: (f64, f64), r: (f64, f64), rotation: f64, angle: f64) -> (f64, f64) {
    let (ux, uy) = (r.0 * angle.cos(), r.1 * angle.sin());
    let (cr, sr) = (rotation.cos(), rotation.sin());
    (c.0 + ux * cr - uy * sr, c.1 + ux * sr + uy * cr)
}

/// The signed sweep of an arc from `start` to `end` (HTML: at most a full
/// turn, in the requested direction).
fn sweep_angle(start: f64, end: f64, ccw: bool) -> f64 {
    let d = end - start;
    if !ccw {
        if d >= TAU {
            TAU
        } else if d < 0.0 {
            let r = (start - end) % TAU;
            if r == 0.0 { TAU } else { TAU - r }
        } else {
            d
        }
    } else if -d >= TAU {
        -TAU
    } else if d > 0.0 {
        let r = (end - start) % TAU;
        if r == 0.0 { -TAU } else { -(TAU - r) }
    } else {
        d
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustomium_gfx::canvas::IDENTITY;

    #[test]
    fn sweeps() {
        assert_eq!(sweep_angle(0.0, PI, false), PI);
        assert_eq!(sweep_angle(0.0, PI, true), -PI);
        assert_eq!(sweep_angle(0.0, 3.0 * TAU, false), TAU);
        assert_eq!(sweep_angle(PI, 0.0, false), PI);
        assert_eq!(sweep_angle(0.0, -TAU, false), TAU);
        assert_eq!(sweep_angle(0.0, 0.0, false), 0.0);
    }

    #[test]
    fn rect_starts_new_subpath() {
        let mut p = PathBuilder::new();
        p.rect(&IDENTITY, 1.0, 2.0, 3.0, 4.0);
        assert_eq!(p.last_point(), Some((1.0, 2.0)));
        assert!(p.path.contains(2.0, 3.0, rustomium_gfx::FillRule::NonZero));
    }

    #[test]
    fn negative_radius_is_an_error() {
        let mut p = PathBuilder::new();
        assert_eq!(
            p.arc(&IDENTITY, 0.0, 0.0, -1.0, 0.0, 1.0, false),
            Err(PathError::NegativeRadius)
        );
        assert_eq!(
            p.arc(&IDENTITY, 0.0, f64::NAN, -1.0, 0.0, 1.0, false),
            Ok(())
        );
    }
}
