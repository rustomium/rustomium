//! `clip-path` basic shapes and reference boxes for CSS boxes (CSS Masking 1
//! §5.1, <https://www.w3.org/TR/css-masking-1/#the-clip-path>; CSS Shapes 1
//! §3, <https://www.w3.org/TR/css-shapes-1/#basic-shape-functions>).
//!
//! `clip-path: <basic-shape> || <geometry-box>`: `inset()` (with `round`),
//! `rect()`, `xywh()`, `circle()`, `ellipse()` and `polygon()`, against the
//! border, padding, content or margin box (`fill-box`, `stroke-box` and
//! `view-box` mean the border box for CSS boxes; SVG elements use their
//! fill, stroke or view box). A box alone clips to that
//! box. URL references (`<clipPath>` elements) are kept in
//! [`crate::svg::SvgValues::clip_path`]; `path()` and `shape()` are not
//! supported (the declaration is dropped).
//!
//! Lengths are computed here; percentages and `closest-side` /
//! `farthest-side` resolve against the reference box when painting
//! ([`ClipShape::resolve`]).

use crate::background::{PositionComponent, parse_position};
use crate::computed::LengthPercentage;
use crate::input::Input;
use crate::svg::SvgFillRule;
use crate::values::{Context, SpecifiedLP, parse_length_percentage, parse_non_negative_lp};

/// Most `polygon()` vertices kept (longer lists are dropped).
const MAX_POINTS: usize = 4096;

/// The reference box of a `clip-path` (`<geometry-box>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShapeBox {
    /// `border-box`, the default (`stroke-box` for SVG elements).
    #[default]
    Border,
    /// `fill-box` (the border box for CSS boxes).
    Fill,
    /// `stroke-box` (the border box for CSS boxes).
    Stroke,
    /// `view-box` (the border box for CSS boxes).
    View,
    /// `padding-box`.
    Padding,
    /// `content-box`.
    Content,
    /// `margin-box`.
    Margin,
}

/// A radius of `circle()` / `ellipse()`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ShapeRadius {
    /// A length or percentage (of the reference box's width for `rx`, its
    /// height for `ry`, and their normalized diagonal for `circle()`).
    Length(LengthPercentage),
    /// `closest-side` (the default).
    ClosestSide,
    /// `farthest-side`.
    FarthestSide,
}

/// A computed `<basic-shape>`.
#[derive(Debug, Clone, PartialEq)]
pub enum BasicShape {
    /// `inset()` (`rect()` and `xywh()` compute to it): the insets from the
    /// top, right, bottom and left edges, and the corner radii (top-left,
    /// top-right, bottom-right, bottom-left; horizontal, vertical).
    Inset {
        /// Top, right, bottom, left.
        insets: [LengthPercentage; 4],
        /// Corner radii.
        radii: [(LengthPercentage, LengthPercentage); 4],
    },
    /// `circle()`.
    Circle {
        /// The radius.
        radius: ShapeRadius,
        /// The centre (offsets from the top-left corner).
        center: (LengthPercentage, LengthPercentage),
    },
    /// `ellipse()`.
    Ellipse {
        /// Horizontal radius.
        rx: ShapeRadius,
        /// Vertical radius.
        ry: ShapeRadius,
        /// The centre.
        center: (LengthPercentage, LengthPercentage),
    },
    /// `polygon()`.
    Polygon {
        /// The fill rule.
        rule: SvgFillRule,
        /// The vertices.
        points: Vec<(LengthPercentage, LengthPercentage)>,
    },
}

/// A computed `clip-path` that is not a URL: a shape (`None`: the
/// reference box itself) in a reference box.
#[derive(Debug, Clone, PartialEq)]
pub struct ClipShape {
    /// The shape.
    pub shape: Option<BasicShape>,
    /// The reference box.
    pub reference: ShapeBox,
}

/// A rectangle (x, y, width, height) for [`ClipShape::resolve`].
pub type BoxRect = (f32, f32, f32, f32);

/// A [`ClipShape`] resolved against its reference box, in the same
/// coordinates as the box.
#[derive(Debug, Clone, PartialEq)]
pub enum ResolvedShape {
    /// A rectangle with corner radii (horizontal, vertical; top-left,
    /// top-right, bottom-right, bottom-left).
    Rect {
        /// x, y, width, height.
        rect: BoxRect,
        /// Corner radii.
        radii: [(f32, f32); 4],
    },
    /// An ellipse: centre and radii.
    Ellipse {
        /// Centre x.
        cx: f32,
        /// Centre y.
        cy: f32,
        /// Horizontal radius.
        rx: f32,
        /// Vertical radius.
        ry: f32,
    },
    /// A polygon.
    Polygon {
        /// The fill rule.
        rule: SvgFillRule,
        /// The vertices.
        points: Vec<(f32, f32)>,
    },
}

fn fin(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

fn lp(v: LengthPercentage, basis: f32) -> f32 {
    fin(v.resolve(basis))
}

impl ClipShape {
    /// Resolves the shape against `reference` (the reference box chosen by
    /// [`ClipShape::reference`]).
    pub fn resolve(&self, reference: BoxRect) -> ResolvedShape {
        let (x, y, w, h) = reference;
        let (w, h) = (w.max(0.0), h.max(0.0));
        let Some(shape) = &self.shape else {
            return ResolvedShape::Rect {
                rect: (x, y, w, h),
                radii: [(0.0, 0.0); 4],
            };
        };
        match shape {
            BasicShape::Inset { insets, radii } => {
                let [t, r, b, l] = insets;
                let (mut t, mut r, mut b, mut l) = (lp(*t, h), lp(*r, w), lp(*b, h), lp(*l, w));
                // CSS Shapes 1 §3.1: insets adding up to more than the
                // dimension shrink proportionally.
                if l + r > w && l + r > 0.0 {
                    let f = w / (l + r);
                    l *= f;
                    r *= f;
                }
                if t + b > h && t + b > 0.0 {
                    let f = h / (t + b);
                    t *= f;
                    b *= f;
                }
                let rw = (w - l - r).max(0.0);
                let rh = (h - t - b).max(0.0);
                let mut rad = radii.map(|(rx, ry)| (lp(rx, rw).max(0.0), lp(ry, rh).max(0.0)));
                // CSS Backgrounds 3 §5.5: overlapping radii scale down.
                let mut f: f32 = 1.0;
                let mut check = |sum: f32, len: f32| {
                    if sum > len && sum > 0.0 {
                        f = f.min(len / sum);
                    }
                };
                check(rad[0].0 + rad[1].0, rw);
                check(rad[3].0 + rad[2].0, rw);
                check(rad[0].1 + rad[3].1, rh);
                check(rad[1].1 + rad[2].1, rh);
                if f < 1.0 {
                    for c in &mut rad {
                        *c = (c.0 * f, c.1 * f);
                    }
                }
                ResolvedShape::Rect {
                    rect: (x + l, y + t, rw, rh),
                    radii: rad,
                }
            }
            BasicShape::Circle { radius, center } => {
                let (cx, cy) = (lp(center.0, w), lp(center.1, h));
                let (dx, dy) = ((cx).abs().min((w - cx).abs()), cy.abs().min((h - cy).abs()));
                let (fx, fy) = (cx.abs().max((w - cx).abs()), cy.abs().max((h - cy).abs()));
                let r = match radius {
                    ShapeRadius::Length(v) => {
                        lp(*v, (w * w + h * h).sqrt() / std::f32::consts::SQRT_2)
                    }
                    ShapeRadius::ClosestSide => dx.min(dy),
                    ShapeRadius::FarthestSide => fx.max(fy),
                }
                .max(0.0);
                ResolvedShape::Ellipse {
                    cx: x + cx,
                    cy: y + cy,
                    rx: r,
                    ry: r,
                }
            }
            BasicShape::Ellipse { rx, ry, center } => {
                let (cx, cy) = (lp(center.0, w), lp(center.1, h));
                let radius = |r: &ShapeRadius, c: f32, len: f32| -> f32 {
                    match r {
                        ShapeRadius::Length(v) => lp(*v, len),
                        ShapeRadius::ClosestSide => c.abs().min((len - c).abs()),
                        ShapeRadius::FarthestSide => c.abs().max((len - c).abs()),
                    }
                    .max(0.0)
                };
                ResolvedShape::Ellipse {
                    cx: x + cx,
                    cy: y + cy,
                    rx: radius(rx, cx, w),
                    ry: radius(ry, cy, h),
                }
            }
            BasicShape::Polygon { rule, points } => ResolvedShape::Polygon {
                rule: *rule,
                points: points
                    .iter()
                    .map(|(px, py)| (x + lp(*px, w), y + lp(*py, h)))
                    .collect(),
            },
        }
    }
}

impl ResolvedShape {
    /// Whether the point (`x`, `y`) is inside the shape (for hit testing:
    /// clipped-out parts of a box and its descendants are not hit).
    pub fn contains(&self, x: f32, y: f32) -> bool {
        match self {
            ResolvedShape::Rect {
                rect: (rx, ry, w, h),
                radii,
            } => {
                if x < *rx || y < *ry || x >= rx + w || y >= ry + h {
                    return false;
                }
                // The corner ellipses (top-left, top-right, bottom-right,
                // bottom-left).
                let corners = [
                    (
                        rx + radii[0].0,
                        ry + radii[0].1,
                        radii[0],
                        x < rx + radii[0].0 && y < ry + radii[0].1,
                    ),
                    (
                        rx + w - radii[1].0,
                        ry + radii[1].1,
                        radii[1],
                        x > rx + w - radii[1].0 && y < ry + radii[1].1,
                    ),
                    (
                        rx + w - radii[2].0,
                        ry + h - radii[2].1,
                        radii[2],
                        x > rx + w - radii[2].0 && y > ry + h - radii[2].1,
                    ),
                    (
                        rx + radii[3].0,
                        ry + h - radii[3].1,
                        radii[3],
                        x < rx + radii[3].0 && y > ry + h - radii[3].1,
                    ),
                ];
                corners.iter().all(|&(cx, cy, (a, b), inside)| {
                    !inside || a <= 0.0 || b <= 0.0 || {
                        let (dx, dy) = ((x - cx) / a, (y - cy) / b);
                        dx * dx + dy * dy <= 1.0
                    }
                })
            }
            ResolvedShape::Ellipse { cx, cy, rx, ry } => {
                if *rx <= 0.0 || *ry <= 0.0 {
                    return false;
                }
                let (dx, dy) = ((x - cx) / rx, (y - cy) / ry);
                dx * dx + dy * dy <= 1.0
            }
            ResolvedShape::Polygon { rule, points } => {
                // Winding number (even-odd: its parity).
                let mut winding = 0i32;
                let n = points.len();
                for i in 0..n {
                    let (x0, y0) = points[i];
                    let (x1, y1) = points[(i + 1) % n];
                    let side = (x1 - x0) * (y - y0) - (x - x0) * (y1 - y0);
                    if y0 <= y {
                        if y1 > y && side > 0.0 {
                            winding += 1;
                        }
                    } else if y1 <= y && side < 0.0 {
                        winding -= 1;
                    }
                }
                match rule {
                    SvgFillRule::NonZero => winding != 0,
                    SvgFillRule::EvenOdd => winding % 2 != 0,
                }
            }
        }
    }
}

// ------------------------------------------------------------------ specified values

/// A specified radius of `circle()` / `ellipse()`.
#[derive(Debug, Clone, PartialEq)]
pub enum SpecifiedRadius {
    /// A length or percentage.
    Length(SpecifiedLP),
    /// `closest-side`.
    ClosestSide,
    /// `farthest-side`.
    FarthestSide,
}

/// The four inset edges of `rect()` (`None` = `auto`).
type RectEdges = [Option<SpecifiedLP>; 4];

/// A specified `<basic-shape>`.
#[derive(Debug, Clone, PartialEq)]
pub enum SpecifiedShape {
    /// `inset()`: insets and radii.
    Inset([SpecifiedLP; 4], Box<[(SpecifiedLP, SpecifiedLP); 4]>),
    /// `rect()`: top, right, bottom, left edges from the top/left (`auto`:
    /// the box's edge), and radii.
    Rect(RectEdges, Box<[(SpecifiedLP, SpecifiedLP); 4]>),
    /// `xywh()`: x, y, width, height and radii.
    Xywh([SpecifiedLP; 4], Box<[(SpecifiedLP, SpecifiedLP); 4]>),
    /// `circle()`.
    Circle(
        SpecifiedRadius,
        Option<(PositionComponent, PositionComponent)>,
    ),
    /// `ellipse()`.
    Ellipse(
        SpecifiedRadius,
        SpecifiedRadius,
        Option<(PositionComponent, PositionComponent)>,
    ),
    /// `polygon()`.
    Polygon(SvgFillRule, Vec<(SpecifiedLP, SpecifiedLP)>),
}

/// A specified `clip-path` that is not a URL.
#[derive(Debug, Clone, PartialEq)]
pub struct SpecifiedClipShape {
    /// The shape.
    pub shape: Option<SpecifiedShape>,
    /// The reference box.
    pub reference: ShapeBox,
}

fn zero_radii() -> Box<[(SpecifiedLP, SpecifiedLP); 4]> {
    Box::new(std::array::from_fn(|_| {
        (SpecifiedLP::ZERO, SpecifiedLP::ZERO)
    }))
}

/// `<geometry-box>`.
fn parse_box(input: &mut Input<'_>) -> Option<ShapeBox> {
    input.try_parse(|i| {
        Some(match i.ident()?.to_ascii_lowercase().as_str() {
            "border-box" => ShapeBox::Border,
            "fill-box" => ShapeBox::Fill,
            "stroke-box" => ShapeBox::Stroke,
            "view-box" => ShapeBox::View,
            "padding-box" => ShapeBox::Padding,
            "content-box" => ShapeBox::Content,
            "margin-box" => ShapeBox::Margin,
            _ => return None,
        })
    })
}

/// One to four values in the order top, right, bottom, left.
fn one_to_four<T: Clone>(v: Vec<T>) -> Option<[T; 4]> {
    Some(match v.len() {
        1 => [v[0].clone(), v[0].clone(), v[0].clone(), v[0].clone()],
        2 => [v[0].clone(), v[1].clone(), v[0].clone(), v[1].clone()],
        3 => [v[0].clone(), v[1].clone(), v[2].clone(), v[1].clone()],
        4 => [v[0].clone(), v[1].clone(), v[2].clone(), v[3].clone()],
        _ => return None,
    })
}

fn up_to_four<T>(
    input: &mut Input<'_>,
    mut parse: impl FnMut(&mut Input<'_>) -> Option<T>,
) -> Vec<T> {
    let mut v = Vec::new();
    while v.len() < 4 {
        match input.try_parse(&mut parse) {
            Some(x) => v.push(x),
            None => break,
        }
    }
    v
}

/// `[ round <'border-radius'> ]?` (the rest of the arguments).
fn parse_round(input: &mut Input<'_>) -> Option<Box<[(SpecifiedLP, SpecifiedLP); 4]>> {
    if input.is_exhausted() {
        return Some(zero_radii());
    }
    if !input.expect_ident("round") {
        return None;
    }
    let h = one_to_four(up_to_four(input, parse_non_negative_lp))?;
    let v = if input.delim('/') {
        one_to_four(up_to_four(input, parse_non_negative_lp))?
    } else {
        h.clone()
    };
    if !input.is_exhausted() {
        return None;
    }
    let [a, b, c, d] = h;
    let [e, f, g, k] = v;
    Some(Box::new([(a, e), (b, f), (c, g), (d, k)]))
}

fn parse_radius(input: &mut Input<'_>) -> Option<SpecifiedRadius> {
    if input.expect_ident("closest-side") {
        return Some(SpecifiedRadius::ClosestSide);
    }
    if input.expect_ident("farthest-side") {
        return Some(SpecifiedRadius::FarthestSide);
    }
    parse_non_negative_lp(input).map(SpecifiedRadius::Length)
}

/// `[ at <position> ]?` and the end of the arguments.
fn parse_at(input: &mut Input<'_>) -> Option<Option<(PositionComponent, PositionComponent)>> {
    if input.is_exhausted() {
        return Some(None);
    }
    if !input.expect_ident("at") {
        return None;
    }
    let p = parse_position(input, false)?;
    input.is_exhausted().then_some(Some(p))
}

/// A `<basic-shape>` function.
fn parse_shape(input: &mut Input<'_>) -> Option<SpecifiedShape> {
    input.try_parse(|i| {
        let f = i.function()?;
        let mut a = Input::new(&f.arguments);
        let a = &mut a;
        Some(match f.name.to_ascii_lowercase().as_str() {
            "inset" => {
                let insets = one_to_four(up_to_four(a, parse_length_percentage))?;
                SpecifiedShape::Inset(insets, parse_round(a)?)
            }
            "rect" => {
                let edge = |i: &mut Input<'_>| {
                    if i.expect_ident("auto") {
                        Some(None)
                    } else {
                        parse_length_percentage(i).map(Some)
                    }
                };
                let e = up_to_four(a, edge);
                let edges: RectEdges = e.try_into().ok()?;
                SpecifiedShape::Rect(edges, parse_round(a)?)
            }
            "xywh" => {
                let x = parse_length_percentage(a)?;
                let y = parse_length_percentage(a)?;
                let w = parse_non_negative_lp(a)?;
                let h = parse_non_negative_lp(a)?;
                SpecifiedShape::Xywh([x, y, w, h], parse_round(a)?)
            }
            "circle" => {
                let r = a
                    .try_parse(parse_radius)
                    .unwrap_or(SpecifiedRadius::ClosestSide);
                SpecifiedShape::Circle(r, parse_at(a)?)
            }
            "ellipse" => {
                let (rx, ry) = match a.try_parse(parse_radius) {
                    Some(rx) => (rx, parse_radius(a)?),
                    None => (SpecifiedRadius::ClosestSide, SpecifiedRadius::ClosestSide),
                };
                SpecifiedShape::Ellipse(rx, ry, parse_at(a)?)
            }
            "polygon" => {
                let mut rule = SvgFillRule::NonZero;
                if a.expect_ident("evenodd") {
                    rule = SvgFillRule::EvenOdd;
                    if !a.comma() {
                        return None;
                    }
                } else if a.expect_ident("nonzero") && !a.comma() {
                    return None;
                }
                let mut points = Vec::new();
                loop {
                    let x = parse_length_percentage(a)?;
                    let y = parse_length_percentage(a)?;
                    if points.len() < MAX_POINTS {
                        points.push((x, y));
                    }
                    if a.is_exhausted() {
                        break;
                    }
                    if !a.comma() {
                        return None;
                    }
                }
                SpecifiedShape::Polygon(rule, points)
            }
            _ => return None,
        })
    })
}

/// `<basic-shape> || <geometry-box>` (not `none` or a URL); the caller
/// checks that the input is exhausted.
pub fn parse_clip_shape(input: &mut Input<'_>) -> Option<SpecifiedClipShape> {
    let mut shape = None;
    let mut reference = None;
    loop {
        if shape.is_none()
            && let Some(s) = parse_shape(input)
        {
            shape = Some(s);
            continue;
        }
        if reference.is_none()
            && let Some(b) = parse_box(input)
        {
            reference = Some(b);
            continue;
        }
        break;
    }
    if shape.is_none() && reference.is_none() {
        return None;
    }
    Some(SpecifiedClipShape {
        shape,
        reference: reference.unwrap_or_default(),
    })
}

fn position(
    p: &Option<(PositionComponent, PositionComponent)>,
    ctx: &Context,
) -> (LengthPercentage, LengthPercentage) {
    match p {
        Some((x, y)) => (x.compute(ctx), y.compute(ctx)),
        None => (
            LengthPercentage::percent(50.0),
            LengthPercentage::percent(50.0),
        ),
    }
}

fn radius(r: &SpecifiedRadius, ctx: &Context) -> ShapeRadius {
    match r {
        SpecifiedRadius::Length(v) => ShapeRadius::Length(v.compute(ctx)),
        SpecifiedRadius::ClosestSide => ShapeRadius::ClosestSide,
        SpecifiedRadius::FarthestSide => ShapeRadius::FarthestSide,
    }
}

/// `100% - v` (an inset from the far edge of an offset from the near one).
fn from_end(v: LengthPercentage) -> LengthPercentage {
    LengthPercentage {
        px: -v.px,
        fraction: 1.0 - v.fraction,
    }
}

/// `100% - (a + b)`.
fn remaining(a: LengthPercentage, b: LengthPercentage) -> LengthPercentage {
    LengthPercentage {
        px: -(a.px + b.px),
        fraction: 1.0 - (a.fraction + b.fraction),
    }
}

impl SpecifiedClipShape {
    /// The computed value.
    pub fn compute(&self, ctx: &Context) -> ClipShape {
        let radii = |r: &[(SpecifiedLP, SpecifiedLP); 4]| {
            r.clone().map(|(h, v)| (h.compute(ctx), v.compute(ctx)))
        };
        let shape = self.shape.as_ref().map(|s| match s {
            SpecifiedShape::Inset(insets, r) => BasicShape::Inset {
                insets: insets.clone().map(|v| v.compute(ctx)),
                radii: radii(r),
            },
            SpecifiedShape::Rect(edges, r) => {
                // CSS Shapes 1 §3.1: `rect(t r b l)` is `inset(t calc(100% - r)
                // calc(100% - b) l)`; `auto` is the box's edge.
                let [t, rt, b, l] = edges.clone().map(|e| e.map(|v| v.compute(ctx)));
                BasicShape::Inset {
                    insets: [
                        t.unwrap_or(LengthPercentage::ZERO),
                        rt.map_or(LengthPercentage::ZERO, from_end),
                        b.map_or(LengthPercentage::ZERO, from_end),
                        l.unwrap_or(LengthPercentage::ZERO),
                    ],
                    radii: radii(r),
                }
            }
            SpecifiedShape::Xywh(v, r) => {
                let [x, y, w, h] = v.clone().map(|v| v.compute(ctx));
                BasicShape::Inset {
                    insets: [y, remaining(x, w), remaining(y, h), x],
                    radii: radii(r),
                }
            }
            SpecifiedShape::Circle(r, at) => BasicShape::Circle {
                radius: radius(r, ctx),
                center: position(at, ctx),
            },
            SpecifiedShape::Ellipse(rx, ry, at) => BasicShape::Ellipse {
                rx: radius(rx, ctx),
                ry: radius(ry, ctx),
                center: position(at, ctx),
            },
            SpecifiedShape::Polygon(rule, points) => BasicShape::Polygon {
                rule: *rule,
                points: points
                    .iter()
                    .map(|(x, y)| (x.compute(ctx), y.compute(ctx)))
                    .collect(),
            },
        });
        ClipShape {
            shape,
            reference: self.reference,
        }
    }
}
