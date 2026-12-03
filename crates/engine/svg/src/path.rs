//! Path data (SVG 2 §9.3 grammar, including arcs) and path geometry:
//! transforms, bounding boxes and marker vertices.

use rustomium_gfx::{Affine, Path, PathEl, Point, Rect};

use crate::parse::Lexer;

/// Most path segments parsed from one `d` attribute.
const MAX_SEGMENTS: usize = 1_000_000;

/// Shortest path data worth keeping parsed (shorter ones parse faster
/// than a lookup costs).
const MIN_CACHED_PATH_DATA: usize = 24;
/// Most path data bytes kept parsed per thread.
const MAX_CACHED_PATH_BYTES: usize = 2 << 20;

/// Parsed path data by its text, and the bytes of text kept.
type PathCache = (std::collections::HashMap<Box<str>, Path>, usize);

thread_local! {
    static PATHS: std::cell::RefCell<PathCache> = Default::default();
}

/// [`parse_path`] keeping the result per thread: inline SVG is rendered
/// from the DOM on every frame that paints it, and its `d` attributes
/// rarely change (an attribute that does is a new text, parsed once).
pub(crate) fn parse_path_cached(d: &str) -> Path {
    if d.len() < MIN_CACHED_PATH_DATA || d.len() > MAX_CACHED_PATH_BYTES / 16 {
        return parse_path(d);
    }
    PATHS.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(p) = cache.0.get(d) {
            return p.clone();
        }
        let p = parse_path(d);
        if cache.1 + d.len() > MAX_CACHED_PATH_BYTES {
            cache.0.clear();
            cache.1 = 0;
        }
        cache.1 += d.len();
        cache.0.insert(d.into(), p.clone());
        p
    })
}

/// Parses SVG path data into a gfx path. On an error, the path up to the
/// error is returned (SVG 2 §9.5.4 error handling).
pub fn parse_path(d: &str) -> Path {
    let mut path = Path::new();
    let mut lx = Lexer::new(d);
    let (mut cx, mut cy) = (0.0f32, 0.0f32);
    let (mut sx, mut sy) = (0.0f32, 0.0f32);
    // Last control point for smooth curves, and the previous command.
    let mut last_ctrl: Option<(f32, f32)> = None;
    let mut prev = b' ';
    let mut cmd = b' ';
    let mut segments = 0;
    // A sub-path must start with a move-to.
    let mut open = false;
    while !lx.at_end() && segments < MAX_SEGMENTS {
        segments += 1;
        if let Some(c) = lx.command() {
            cmd = c;
        } else if cmd == b' ' {
            break;
        }
        if !open && !matches!(cmd, b'M' | b'm') {
            break;
        }
        let rel = cmd.is_ascii_lowercase();
        let (ox, oy) = if rel { (cx, cy) } else { (0.0, 0.0) };
        macro_rules! n {
            () => {
                match lx.number() {
                    Some(v) => v,
                    None => break,
                }
            };
        }
        match cmd.to_ascii_uppercase() {
            b'M' => {
                let (x, y) = (n!() + ox, n!() + oy);
                path.move_to(x, y);
                open = true;
                (cx, cy, sx, sy) = (x, y, x, y);
                last_ctrl = None;
                // Further pairs are implicit line-tos.
                cmd = if rel { b'l' } else { b'L' };
                prev = b'M';
                continue;
            }
            b'L' => {
                let (x, y) = (n!() + ox, n!() + oy);
                path.line_to(x, y);
                (cx, cy) = (x, y);
                last_ctrl = None;
            }
            b'H' => {
                let x = n!() + ox;
                path.line_to(x, cy);
                cx = x;
                last_ctrl = None;
            }
            b'V' => {
                let y = n!() + oy;
                path.line_to(cx, y);
                cy = y;
                last_ctrl = None;
            }
            b'C' => {
                let (x1, y1, x2, y2, x, y) = (
                    n!() + ox,
                    n!() + oy,
                    n!() + ox,
                    n!() + oy,
                    n!() + ox,
                    n!() + oy,
                );
                path.curve_to(x1, y1, x2, y2, x, y);
                last_ctrl = Some((x2, y2));
                (cx, cy) = (x, y);
            }
            b'S' => {
                let (x2, y2, x, y) = (n!() + ox, n!() + oy, n!() + ox, n!() + oy);
                let (x1, y1) = match (last_ctrl, prev.to_ascii_uppercase()) {
                    (Some((px, py)), b'C' | b'S') => (2.0 * cx - px, 2.0 * cy - py),
                    _ => (cx, cy),
                };
                path.curve_to(x1, y1, x2, y2, x, y);
                last_ctrl = Some((x2, y2));
                (cx, cy) = (x, y);
            }
            b'Q' => {
                let (x1, y1, x, y) = (n!() + ox, n!() + oy, n!() + ox, n!() + oy);
                path.quad_to(x1, y1, x, y);
                last_ctrl = Some((x1, y1));
                (cx, cy) = (x, y);
            }
            b'T' => {
                let (x, y) = (n!() + ox, n!() + oy);
                let (x1, y1) = match (last_ctrl, prev.to_ascii_uppercase()) {
                    (Some((px, py)), b'Q' | b'T') => (2.0 * cx - px, 2.0 * cy - py),
                    _ => (cx, cy),
                };
                path.quad_to(x1, y1, x, y);
                last_ctrl = Some((x1, y1));
                (cx, cy) = (x, y);
            }
            b'A' => {
                let (rx, ry, rot) = (n!(), n!(), n!());
                let (Some(large), Some(sweep)) = (lx.flag(), lx.flag()) else {
                    break;
                };
                let (x, y) = (n!() + ox, n!() + oy);
                arc_to(&mut path, (cx, cy), (rx, ry), rot, large, sweep, (x, y));
                (cx, cy) = (x, y);
                last_ctrl = None;
            }
            b'Z' => {
                path.close();
                (cx, cy) = (sx, sy);
                last_ctrl = None;
                prev = b'Z';
                // A following number (without a command) is an error.
                cmd = b' ';
                continue;
            }
            _ => break,
        }
        prev = cmd;
    }
    path
}

/// Appends an SVG elliptical arc as cubic Béziers (SVG 2 §B.2.4 out-of-range
/// handling and the endpoint-to-centre conversion of §B.2.4).
#[allow(clippy::too_many_arguments)]
pub(crate) fn arc_to(
    path: &mut Path,
    (x1, y1): (f32, f32),
    (rx, ry): (f32, f32),
    rotation: f32,
    large: bool,
    sweep: bool,
    (x2, y2): (f32, f32),
) {
    let (mut rx, mut ry) = (f64::from(rx).abs(), f64::from(ry).abs());
    if x1 == x2 && y1 == y2 {
        return;
    }
    if rx == 0.0 || ry == 0.0 {
        path.line_to(x2, y2);
        return;
    }
    let phi = f64::from(rotation).to_radians();
    let (sin, cos) = phi.sin_cos();
    let (x1, y1, x2, y2) = (f64::from(x1), f64::from(y1), f64::from(x2), f64::from(y2));
    let dx = (x1 - x2) / 2.0;
    let dy = (y1 - y2) / 2.0;
    let x1p = cos * dx + sin * dy;
    let y1p = -sin * dx + cos * dy;
    let lambda = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry);
    if lambda > 1.0 {
        let s = lambda.sqrt();
        rx *= s;
        ry *= s;
    }
    let num = rx * rx * ry * ry - rx * rx * y1p * y1p - ry * ry * x1p * x1p;
    let den = rx * rx * y1p * y1p + ry * ry * x1p * x1p;
    let mut coef = if den > 0.0 {
        (num / den).max(0.0).sqrt()
    } else {
        0.0
    };
    if large == sweep {
        coef = -coef;
    }
    let cxp = coef * rx * y1p / ry;
    let cyp = -coef * ry * x1p / rx;
    let cx = cos * cxp - sin * cyp + (x1 + x2) / 2.0;
    let cy = sin * cxp + cos * cyp + (y1 + y2) / 2.0;
    let angle = |ux: f64, uy: f64, vx: f64, vy: f64| {
        let dot = ux * vx + uy * vy;
        let len = (ux * ux + uy * uy).sqrt() * (vx * vx + vy * vy).sqrt();
        if len == 0.0 {
            return 0.0;
        }
        let mut a = (dot / len).clamp(-1.0, 1.0).acos();
        if ux * vy - uy * vx < 0.0 {
            a = -a;
        }
        a
    };
    let theta1 = angle(1.0, 0.0, (x1p - cxp) / rx, (y1p - cyp) / ry);
    let mut delta = angle(
        (x1p - cxp) / rx,
        (y1p - cyp) / ry,
        (-x1p - cxp) / rx,
        (-y1p - cyp) / ry,
    );
    if !sweep && delta > 0.0 {
        delta -= std::f64::consts::TAU;
    } else if sweep && delta < 0.0 {
        delta += std::f64::consts::TAU;
    }
    if !delta.is_finite() || !cx.is_finite() || !cy.is_finite() {
        path.line_to(x2 as f32, y2 as f32);
        return;
    }
    let segments = (delta.abs() / std::f64::consts::FRAC_PI_2)
        .ceil()
        .clamp(1.0, 8.0) as usize;
    let step = delta / segments as f64;
    let k = 4.0 / 3.0 * (step / 4.0).tan();
    let point = |t: f64| {
        let (s, c) = t.sin_cos();
        (rx * c, ry * s)
    };
    let map = |(x, y): (f64, f64)| -> (f32, f32) {
        (
            (cos * x - sin * y + cx) as f32,
            (sin * x + cos * y + cy) as f32,
        )
    };
    let mut t = theta1;
    for i in 0..segments {
        let (ax, ay) = point(t);
        let (bx, by) = point(t + step);
        let c1 = (ax - k * rx * t.sin(), ay + k * ry * t.cos());
        let c2 = (
            bx + k * rx * (t + step).sin(),
            by - k * ry * (t + step).cos(),
        );
        let (c1x, c1y) = map(c1);
        let (c2x, c2y) = map(c2);
        // End exactly on the target point.
        let (ex, ey) = if i + 1 == segments {
            (x2 as f32, y2 as f32)
        } else {
            map((bx, by))
        };
        path.curve_to(c1x, c1y, c2x, c2y, ex, ey);
        t += step;
    }
}

/// `path` with every point mapped by `t`.
pub(crate) fn transform_path(path: &Path, t: Affine) -> Path {
    let mut out = Path::new();
    for el in path.elements() {
        match *el {
            PathEl::MoveTo(p) => {
                let p = t.apply(p);
                out.move_to(p.x, p.y);
            }
            PathEl::LineTo(p) => {
                let p = t.apply(p);
                out.line_to(p.x, p.y);
            }
            PathEl::QuadTo(c, p) => {
                let (c, p) = (t.apply(c), t.apply(p));
                out.quad_to(c.x, c.y, p.x, p.y);
            }
            PathEl::CurveTo(c1, c2, p) => {
                let (c1, c2, p) = (t.apply(c1), t.apply(c2), t.apply(p));
                out.curve_to(c1.x, c1.y, c2.x, c2.y, p.x, p.y);
            }
            PathEl::Close => {
                out.close();
            }
        }
    }
    out
}

/// The inverse of an affine transform, if it is invertible.
pub(crate) fn invert(t: Affine) -> Option<Affine> {
    let [a, b, c, d, e, f] = t.0;
    let det = a * d - b * c;
    if det.abs() < 1e-12 || !det.is_finite() {
        return None;
    }
    let ia = d / det;
    let ib = -b / det;
    let ic = -c / det;
    let id = a / det;
    Some(Affine([
        ia,
        ib,
        ic,
        id,
        -(ia * e + ic * f),
        -(ib * e + id * f),
    ]))
}

/// The uniform scale factor of `t` (square root of the determinant).
pub(crate) fn scale_factor(t: Affine) -> f32 {
    let [a, b, c, d, _, _] = t.0;
    ((a * d - b * c).abs().sqrt()) as f32
}

/// Whether `t` preserves angles (no skew or non-uniform scale).
pub(crate) fn is_conformal(t: Affine) -> bool {
    let [a, b, c, d, _, _] = t.0;
    let l1 = (a * a + b * b).sqrt();
    let l2 = (c * c + d * d).sqrt();
    (l1 - l2).abs() < 1e-6 * l1.max(1e-9) && (a * c + b * d).abs() < 1e-6 * l1.max(1e-9) * l2
}

/// Exact bounding box of a path (curve extrema included); `None` if empty.
pub(crate) fn bbox(path: &Path) -> Option<Rect> {
    let mut b: Option<Rect> = None;
    let mut add = |p: Point| {
        b = Some(match b {
            None => Rect::new(p.x, p.y, p.x, p.y),
            Some(r) => Rect::new(r.x0.min(p.x), r.y0.min(p.y), r.x1.max(p.x), r.y1.max(p.y)),
        });
    };
    let mut cur = Point::new(0.0, 0.0);
    let mut start = cur;
    for el in path.elements() {
        match *el {
            PathEl::MoveTo(p) => {
                add(p);
                cur = p;
                start = p;
            }
            PathEl::LineTo(p) => {
                add(p);
                cur = p;
            }
            PathEl::QuadTo(c, p) => {
                // Elevate to a cubic.
                let c1 = Point::new(
                    cur.x + 2.0 / 3.0 * (c.x - cur.x),
                    cur.y + 2.0 / 3.0 * (c.y - cur.y),
                );
                let c2 = Point::new(p.x + 2.0 / 3.0 * (c.x - p.x), p.y + 2.0 / 3.0 * (c.y - p.y));
                for q in cubic_extrema(cur, c1, c2, p) {
                    add(q);
                }
                add(p);
                cur = p;
            }
            PathEl::CurveTo(c1, c2, p) => {
                for q in cubic_extrema(cur, c1, c2, p) {
                    add(q);
                }
                add(p);
                cur = p;
            }
            PathEl::Close => cur = start,
        }
    }
    b
}

/// Points of a cubic at its x/y extrema.
fn cubic_extrema(p0: Point, p1: Point, p2: Point, p3: Point) -> Vec<Point> {
    let mut ts = Vec::new();
    for (a0, a1, a2, a3) in [(p0.x, p1.x, p2.x, p3.x), (p0.y, p1.y, p2.y, p3.y)] {
        let (a0, a1, a2, a3) = (f64::from(a0), f64::from(a1), f64::from(a2), f64::from(a3));
        // Derivative coefficients: a t² + b t + c.
        let a = -a0 + 3.0 * a1 - 3.0 * a2 + a3;
        let b = 2.0 * (a0 - 2.0 * a1 + a2);
        let c = a1 - a0;
        if a.abs() < 1e-12 {
            if b.abs() > 1e-12 {
                ts.push(-c / b);
            }
        } else {
            let disc = b * b - 4.0 * a * c;
            if disc >= 0.0 {
                let s = disc.sqrt();
                ts.push((-b + s) / (2.0 * a));
                ts.push((-b - s) / (2.0 * a));
            }
        }
    }
    ts.into_iter()
        .filter(|t| *t > 0.0 && *t < 1.0)
        .map(|t| cubic_at(p0, p1, p2, p3, t))
        .collect()
}

fn cubic_at(p0: Point, p1: Point, p2: Point, p3: Point, t: f64) -> Point {
    let mt = 1.0 - t;
    let f = |a: f32, b: f32, c: f32, d: f32| {
        (mt * mt * mt * f64::from(a)
            + 3.0 * mt * mt * t * f64::from(b)
            + 3.0 * mt * t * t * f64::from(c)
            + t * t * t * f64::from(d)) as f32
    };
    Point::new(f(p0.x, p1.x, p2.x, p3.x), f(p0.y, p1.y, p2.y, p3.y))
}

/// The bounding box of `r` mapped by `t`.
pub(crate) fn map_rect(t: Affine, r: Rect) -> Rect {
    let pts = [
        t.apply(Point::new(r.x0, r.y0)),
        t.apply(Point::new(r.x1, r.y0)),
        t.apply(Point::new(r.x1, r.y1)),
        t.apply(Point::new(r.x0, r.y1)),
    ];
    let mut out = Rect::new(pts[0].x, pts[0].y, pts[0].x, pts[0].y);
    for p in &pts[1..] {
        out = Rect::new(
            out.x0.min(p.x),
            out.y0.min(p.y),
            out.x1.max(p.x),
            out.y1.max(p.y),
        );
    }
    out
}

/// The union of two optional rectangles.
pub(crate) fn union(a: Option<Rect>, b: Option<Rect>) -> Option<Rect> {
    match (a, b) {
        (Some(a), Some(b)) => Some(Rect::new(
            a.x0.min(b.x0),
            a.y0.min(b.y0),
            a.x1.max(b.x1),
            a.y1.max(b.y1),
        )),
        (a, None) => a,
        (None, b) => b,
    }
}

/// A marker position on a path: the vertex and the marker angle (radians).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Vertex {
    pub(crate) point: Point,
    /// Direction of the path at the vertex (bisector at inner vertices).
    pub(crate) angle: f32,
    /// Direction of the incoming segment (for `auto-start-reverse` this is
    /// only used at the start).
    pub(crate) kind: VertexKind,
}

/// Where on the path a [`Vertex`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VertexKind {
    Start,
    Mid,
    End,
}

/// One segment with its endpoints and end tangent directions.
#[derive(Clone, Copy)]
struct Seg {
    from: Point,
    to: Point,
    /// Direction leaving `from`.
    dir_in: Option<f32>,
    /// Direction arriving at `to`.
    dir_out: Option<f32>,
    /// Whether this segment starts a new sub-path (after a move-to).
    starts_subpath: bool,
    closes: bool,
}

fn dir(a: Point, b: Point) -> Option<f32> {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    (dx.abs() > 1e-9 || dy.abs() > 1e-9).then(|| dy.atan2(dx))
}

fn first_dir(pts: &[Point]) -> Option<f32> {
    pts.windows(2).find_map(|w| dir(w[0], w[1]))
}

fn last_dir(pts: &[Point]) -> Option<f32> {
    pts.windows(2).rev().find_map(|w| dir(w[0], w[1]))
}

/// The bisector of two directions (SVG 2 §11.6.2 "auto").
fn bisect(a: f32, b: f32) -> f32 {
    let (s, c) = (a.sin() + b.sin(), a.cos() + b.cos());
    if s.abs() < 1e-9 && c.abs() < 1e-9 {
        a
    } else {
        s.atan2(c)
    }
}

/// The marker vertices of a path (start, mids, end).
#[allow(clippy::needless_range_loop)]
pub(crate) fn vertices(path: &Path) -> Vec<Vertex> {
    let mut segs: Vec<Seg> = Vec::new();
    let mut cur = Point::new(0.0, 0.0);
    let mut start = cur;
    let mut new_sub = true;
    // Sub-path starts that have no segments (lone move-tos).
    let mut lone: Vec<(usize, Point)> = Vec::new();
    for el in path.elements() {
        match *el {
            PathEl::MoveTo(p) => {
                if new_sub && segs.last().is_none_or(|s| !s.starts_subpath) && segs.is_empty() {
                    // Consecutive move-tos at the start: only vertices.
                }
                if !new_sub || segs.is_empty() {
                    lone.push((segs.len(), p));
                }
                cur = p;
                start = p;
                new_sub = true;
            }
            PathEl::LineTo(p) => {
                let d = dir(cur, p);
                segs.push(Seg {
                    from: cur,
                    to: p,
                    dir_in: d,
                    dir_out: d,
                    starts_subpath: new_sub,
                    closes: false,
                });
                new_sub = false;
                cur = p;
            }
            PathEl::QuadTo(c, p) => {
                let pts = [cur, c, p];
                segs.push(Seg {
                    from: cur,
                    to: p,
                    dir_in: first_dir(&pts),
                    dir_out: last_dir(&pts),
                    starts_subpath: new_sub,
                    closes: false,
                });
                new_sub = false;
                cur = p;
            }
            PathEl::CurveTo(c1, c2, p) => {
                let pts = [cur, c1, c2, p];
                segs.push(Seg {
                    from: cur,
                    to: p,
                    dir_in: first_dir(&pts),
                    dir_out: last_dir(&pts),
                    starts_subpath: new_sub,
                    closes: false,
                });
                new_sub = false;
                cur = p;
            }
            PathEl::Close => {
                let d = dir(cur, start);
                segs.push(Seg {
                    from: cur,
                    to: start,
                    dir_in: d,
                    dir_out: d,
                    starts_subpath: new_sub,
                    closes: true,
                });
                new_sub = true;
                cur = start;
            }
        }
    }
    let _ = lone;
    let mut out = Vec::new();
    if segs.is_empty() {
        // A path of move-tos only: markers at each point, angle 0.
        let pts: Vec<Point> = path
            .elements()
            .iter()
            .filter_map(|e| match e {
                PathEl::MoveTo(p) => Some(*p),
                _ => None,
            })
            .collect();
        let n = pts.len();
        for (i, p) in pts.into_iter().enumerate() {
            let kind = if i == 0 {
                VertexKind::Start
            } else if i + 1 == n {
                VertexKind::End
            } else {
                VertexKind::Mid
            };
            out.push(Vertex {
                point: p,
                angle: 0.0,
                kind,
            });
        }
        return out;
    }
    // Directions with fallbacks for zero-length segments.
    let n = segs.len();
    let din = |i: usize| -> f32 {
        segs[i]
            .dir_in
            .or_else(|| segs[i..].iter().find_map(|s| s.dir_in))
            .or_else(|| segs[..i].iter().rev().find_map(|s| s.dir_out))
            .unwrap_or(0.0)
    };
    let dout = |i: usize| -> f32 {
        segs[i]
            .dir_out
            .or_else(|| segs[..=i].iter().rev().find_map(|s| s.dir_out))
            .or_else(|| segs[i..].iter().find_map(|s| s.dir_in))
            .unwrap_or(0.0)
    };
    // Sub-path ranges.
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut s0 = 0;
    for i in 1..n {
        if segs[i].starts_subpath {
            ranges.push((s0, i));
            s0 = i;
        }
    }
    ranges.push((s0, n));
    let total_ranges = ranges.len();
    for (ri, (a, b)) in ranges.into_iter().enumerate() {
        let closed = segs[b - 1].closes;
        // Start vertex of this sub-path.
        let start_angle = if closed {
            bisect(dout(b - 1), din(a))
        } else {
            din(a)
        };
        out.push(Vertex {
            point: segs[a].from,
            angle: start_angle,
            kind: if ri == 0 {
                VertexKind::Start
            } else {
                VertexKind::Mid
            },
        });
        for i in a..b {
            let last_of_path = ri + 1 == total_ranges && i + 1 == b;
            let angle = if i + 1 < b {
                bisect(dout(i), din(i + 1))
            } else if closed {
                bisect(dout(i), din(a))
            } else {
                dout(i)
            };
            out.push(Vertex {
                point: segs[i].to,
                angle,
                kind: if last_of_path {
                    VertexKind::End
                } else {
                    VertexKind::Mid
                },
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_paths_equal_parsed_ones() {
        for d in [
            "M0 0",
            "M10 10 L 20 20 C 30 30 40 40 50 50 Z m 1 1 h 5 v 5 z",
            "M10 10 L 20 20 C 30 30 40 40 50 50 Z m 1 1 h 5 v 5 z garbage 1 2",
            "M1e1-1e1L-.5.5 A 5 5 0 1 0 20 20 Q 1 2 3 4 T 5 6 S 7 8 9 10",
        ] {
            for _ in 0..2 {
                assert_eq!(
                    format!("{:?}", parse_path_cached(d)),
                    format!("{:?}", parse_path(d))
                );
            }
        }
    }

    #[test]
    fn path_grammar() {
        let p = parse_path(
            "M10 10h5v5H10zm1,1 l2-2 c1 1 2 2 3 3 s1 1 2 2 q1 1 2 2 t1 1 a5 5 0 0 1 10 0 1 1 0 1.5.5",
        );
        assert!(p.elements().len() > 10);
        assert!(parse_path("").is_empty());
        assert!(parse_path("garbage").is_empty());
        // Must start with a move-to.
        assert!(parse_path("L 10 10").is_empty());
        // Compact arc flags (`a1 1 0 00 1 1`) and implicit line-tos.
        let p = parse_path("M0 0 10 0 10 10");
        assert_eq!(p.elements().len(), 3);
        let p = parse_path("M0 0a1 1 0 001 1");
        assert!(matches!(p.elements().last(), Some(PathEl::CurveTo(..))));
        // Errors keep the valid prefix.
        let p = parse_path("M0 0 L10 10 L 20");
        assert_eq!(p.elements().len(), 2);
        // Commands after Z continue from the sub-path start.
        let p = parse_path("M5 5 L10 5 Z l1 0");
        assert_eq!(
            p.elements().last(),
            Some(&PathEl::LineTo(Point::new(6.0, 5.0)))
        );
        // Exponents and signs without separators.
        let p = parse_path("M1e1-1e1L-.5.5");
        assert_eq!(
            p.elements(),
            &[
                PathEl::MoveTo(Point::new(10.0, -10.0)),
                PathEl::LineTo(Point::new(-0.5, 0.5))
            ]
        );
        // Smooth curves reflect the previous control point.
        let p = parse_path("M0 0 C0 10 10 10 10 0 S20 -10 20 0");
        assert_eq!(
            p.elements()[2],
            PathEl::CurveTo(
                Point::new(10.0, -10.0),
                Point::new(20.0, -10.0),
                Point::new(20.0, 0.0)
            )
        );
    }

    #[test]
    fn arcs_end_on_target() {
        let p = parse_path("M0 0 A10 10 0 0 1 20 0");
        let last = p.elements().last().copied();
        assert!(matches!(last, Some(PathEl::CurveTo(_, _, e)) if e == Point::new(20.0, 0.0)));
        let b = bbox(&p).expect("bbox");
        // A half circle above or below the chord.
        assert!((b.height() - 10.0).abs() < 0.05, "{b:?}");
        // Radii too small are scaled up; zero radii make a line.
        let p = parse_path("M0 0 A1 1 0 0 1 20 0");
        assert!((bbox(&p).expect("bbox").height() - 10.0).abs() < 0.05);
        let p = parse_path("M0 0 A0 5 0 0 1 20 0");
        assert_eq!(p.elements()[1], PathEl::LineTo(Point::new(20.0, 0.0)));
    }

    #[test]
    fn geometry_helpers() {
        let t = Affine([2.0, 0.0, 0.0, 3.0, 5.0, 7.0]);
        let i = invert(t).expect("invertible");
        let p = (t * i).apply(Point::new(3.0, 4.0));
        assert!((p.x - 3.0).abs() < 1e-5 && (p.y - 4.0).abs() < 1e-5);
        assert!(invert(Affine([0.0, 0.0, 0.0, 0.0, 1.0, 1.0])).is_none());
        assert!(is_conformal(Affine::rotate(0.3) * Affine::scale(2.0)));
        assert!(!is_conformal(Affine::scale_non_uniform(1.0, 2.0)));
        let b = bbox(&parse_path("M0 0 C0 10 10 10 10 0")).expect("bbox");
        assert!((b.y1 - 7.5).abs() < 1e-3, "{b:?}");
    }

    #[test]
    fn marker_vertices() {
        let v = vertices(&parse_path("M0 0 L10 0 L10 10"));
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].kind, VertexKind::Start);
        assert_eq!(v[1].kind, VertexKind::Mid);
        assert_eq!(v[2].kind, VertexKind::End);
        assert!(v[0].angle.abs() < 1e-5);
        assert!((v[1].angle - std::f32::consts::FRAC_PI_4).abs() < 1e-5);
        assert!((v[2].angle - std::f32::consts::FRAC_PI_2).abs() < 1e-5);
        // A closed triangle: start and end coincide.
        let v = vertices(&parse_path("M0 0 L10 0 L10 10 Z"));
        assert_eq!(v.len(), 4);
        assert_eq!(v[3].point, Point::new(0.0, 0.0));
    }
}
