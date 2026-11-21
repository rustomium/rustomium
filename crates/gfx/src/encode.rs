//! Lowers a [`DisplayList`] to a small set of raster operations shared by the
//! GPU (Vello) and CPU (Vello CPU) backends, so both paths draw the same thing.

use vello::kurbo::{self, BezPath, Cap, Join, Stroke};
use vello::peniko::{self, Color as PColor, ColorStop, Extend, Fill, Gradient};

use crate::display_list::{
    Border, BoxShadow, Brush, DisplayItem, DisplayList, FillRule, GlyphRun, GradientKind,
    ImageSmoothing, LineCap, LineJoin, Shape, StrokeStyle,
};
use crate::geom::{Affine, Color, CornerRadii, Point, Rect};
use crate::image::Image;
use crate::path::{Path, PathEl};

/// Raster operations implemented by each backend. All geometry is in the
/// local coordinate space mapped to device pixels by `transform`.
pub(crate) trait Backend {
    fn fill(&mut self, path: &BezPath, rule: Fill, brush: &peniko::Brush, transform: kurbo::Affine);
    fn stroke(
        &mut self,
        path: &BezPath,
        stroke: &Stroke,
        brush: &peniko::Brush,
        transform: kurbo::Affine,
    );
    /// Paints `color` with the coverage of a blurred rounded rectangle, restricted to `area`.
    /// With `invert`, the inverse coverage is painted (inset shadows).
    #[allow(clippy::too_many_arguments)]
    fn blurred_rounded_rect(
        &mut self,
        area: &BezPath,
        rect: kurbo::Rect,
        radius: f64,
        std_dev: f64,
        color: PColor,
        invert: bool,
        transform: kurbo::Affine,
    );
    fn glyphs(&mut self, run: &GlyphRun, brush: &peniko::Brush, transform: kurbo::Affine);
    /// Draws `image` with its pixel grid mapped by `transform`.
    fn image(&mut self, image: &Image, transform: kurbo::Affine);
    /// Fills `area` with `image`, repeated along the axes flagged in
    /// `repeat` (padded otherwise); `brush` maps the image's pixel grid into
    /// the local space of `area`.
    #[allow(clippy::too_many_arguments)]
    fn image_pattern(
        &mut self,
        image: &Image,
        area: &BezPath,
        brush: kurbo::Affine,
        repeat: (bool, bool),
        smoothing: ImageSmoothing,
        transform: kurbo::Affine,
    );
    /// Starts a destination-in (alpha mask) layer clipped to `clip`.
    fn push_mask_layer(&mut self, clip: &BezPath, transform: kurbo::Affine);
    fn push_layer(&mut self, clip: &BezPath, rule: Fill, opacity: f32, transform: kurbo::Affine);
    fn pop_layer(&mut self);
}

enum Frame {
    Transform(kurbo::Affine),
    Layer,
}

pub(crate) fn to_kurbo_affine(a: Affine) -> kurbo::Affine {
    kurbo::Affine::new(a.0)
}

fn kp(p: Point) -> kurbo::Point {
    kurbo::Point::new(f64::from(p.x), f64::from(p.y))
}

fn kr(r: Rect) -> kurbo::Rect {
    kurbo::Rect::new(
        f64::from(r.x0),
        f64::from(r.y0),
        f64::from(r.x1),
        f64::from(r.y1),
    )
}

pub(crate) fn to_color(c: Color) -> PColor {
    PColor::from_rgba8(c.r, c.g, c.b, c.a)
}

pub(crate) fn to_bez(path: &Path) -> BezPath {
    let mut b = BezPath::new();
    for el in path.elements() {
        match *el {
            PathEl::MoveTo(p) => b.move_to(kp(p)),
            PathEl::LineTo(p) => b.line_to(kp(p)),
            PathEl::QuadTo(c, p) => b.quad_to(kp(c), kp(p)),
            PathEl::CurveTo(c1, c2, p) => b.curve_to(kp(c1), kp(c2), kp(p)),
            PathEl::Close => b.close_path(),
        }
    }
    b
}

fn shape_bez(shape: &Shape) -> BezPath {
    match shape {
        Shape::Rect(r) => {
            let mut b = BezPath::new();
            let r = kr(*r);
            b.move_to((r.x0, r.y0));
            b.line_to((r.x1, r.y0));
            b.line_to((r.x1, r.y1));
            b.line_to((r.x0, r.y1));
            b.close_path();
            b
        }
        other => to_bez(&other.to_path()),
    }
}

fn stops(stops: &[crate::display_list::GradientStop]) -> Vec<ColorStop> {
    stops
        .iter()
        .map(|s| ColorStop::from((s.offset, to_color(s.color))))
        .collect()
}

pub(crate) fn to_brush(brush: &Brush) -> peniko::Brush {
    match brush {
        Brush::Solid(c) => peniko::Brush::Solid(to_color(*c)),
        Brush::LinearGradient {
            start,
            end,
            stops: s,
        } => peniko::Brush::Gradient(
            Gradient::new_linear(kp(*start), kp(*end)).with_stops(stops(s).as_slice()),
        ),
        Brush::RadialGradient {
            center,
            radius,
            stops: s,
        } => peniko::Brush::Gradient(
            Gradient::new_radial(kp(*center), *radius).with_stops(stops(s).as_slice()),
        ),
        Brush::Gradient(g) => {
            let base = match g.kind {
                GradientKind::Linear { start, end } => Gradient::new_linear(kp(start), kp(end)),
                GradientKind::Radial { center, radius } => {
                    Gradient::new_radial(kp(center), radius.max(1e-3))
                }
                GradientKind::Sweep {
                    center,
                    start_angle,
                    end_angle,
                } => Gradient::new_sweep(kp(center), start_angle, end_angle),
            };
            peniko::Brush::Gradient(
                base.with_extend(if g.repeat {
                    Extend::Repeat
                } else {
                    Extend::Pad
                })
                .with_stops(stops(&g.stops).as_slice()),
            )
        }
    }
}

fn to_stroke(style: &StrokeStyle) -> Stroke {
    let mut s = Stroke::new(f64::from(style.width))
        .with_caps(match style.cap {
            LineCap::Butt => Cap::Butt,
            LineCap::Round => Cap::Round,
            LineCap::Square => Cap::Square,
        })
        .with_join(match style.join {
            LineJoin::Miter => Join::Miter,
            LineJoin::Round => Join::Round,
            LineJoin::Bevel => Join::Bevel,
        });
    if style.miter_limit.is_finite() && style.miter_limit >= 1.0 {
        s = s.with_miter_limit(f64::from(style.miter_limit));
    }
    if !style.dashes.is_empty() {
        let offset = if style.dash_offset.is_finite() {
            f64::from(style.dash_offset)
        } else {
            0.0
        };
        s = s.with_dashes(offset, style.dashes.iter().map(|&d| f64::from(d)));
    }
    s
}

fn rule(r: FillRule) -> Fill {
    match r {
        FillRule::NonZero => Fill::NonZero,
        FillRule::EvenOdd => Fill::EvenOdd,
    }
}

/// Encodes `list` into `backend`. `root` maps logical to device pixels and
/// `device_size` is the target size in device pixels.
pub(crate) fn encode(
    list: &DisplayList,
    root: kurbo::Affine,
    device_size: (u32, u32),
    backend: &mut impl Backend,
) {
    let device_rect = {
        let mut b = BezPath::new();
        let (w, h) = (f64::from(device_size.0), f64::from(device_size.1));
        b.move_to((-1.0, -1.0));
        b.line_to((w + 1.0, -1.0));
        b.line_to((w + 1.0, h + 1.0));
        b.line_to((-1.0, h + 1.0));
        b.close_path();
        b
    };
    encode_list(list, root, &device_rect, backend, 0);
}

/// Deepest nesting of [`DisplayItem::List`] that is drawn.
const MAX_LIST_NESTING: usize = 8;

fn encode_list(
    list: &DisplayList,
    root: kurbo::Affine,
    device_rect: &BezPath,
    backend: &mut impl Backend,
    nesting: usize,
) {
    let mut transform = root;
    let mut stack: Vec<Frame> = Vec::new();
    for item in list.items() {
        match item {
            DisplayItem::Fill {
                shape,
                brush,
                rule: r,
            } => backend.fill(&shape_bez(shape), rule(*r), &to_brush(brush), transform),
            DisplayItem::Stroke {
                shape,
                brush,
                style,
            } => {
                if style.width > 0.0 {
                    backend.stroke(
                        &shape_bez(shape),
                        &to_stroke(style),
                        &to_brush(brush),
                        transform,
                    );
                }
            }
            DisplayItem::Border(border) => encode_border(border, transform, backend),
            DisplayItem::BoxShadow(shadow) => encode_shadow(shadow, transform, backend),
            DisplayItem::Glyphs(run) => {
                let t = transform
                    * kurbo::Affine::translate((f64::from(run.origin.x), f64::from(run.origin.y)));
                backend.glyphs(run, &to_brush(&run.brush), t);
            }
            DisplayItem::Image { image, dest } => {
                if image.width() == 0 || image.height() == 0 || dest.is_empty() {
                    continue;
                }
                let t = transform
                    * kurbo::Affine::translate((f64::from(dest.x0), f64::from(dest.y0)))
                    * kurbo::Affine::scale_non_uniform(
                        f64::from(dest.width()) / f64::from(image.width()),
                        f64::from(dest.height()) / f64::from(image.height()),
                    );
                backend.image(image, t);
            }
            DisplayItem::TiledImage {
                image,
                tile,
                area,
                smoothing,
            } => {
                if image.width() == 0
                    || image.height() == 0
                    || tile.is_empty()
                    || area.is_empty()
                    || !(tile.width().is_finite() && tile.height().is_finite())
                {
                    continue;
                }
                let brush = kurbo::Affine::translate((f64::from(tile.x0), f64::from(tile.y0)))
                    * kurbo::Affine::scale_non_uniform(
                        f64::from(tile.width()) / f64::from(image.width()),
                        f64::from(tile.height()) / f64::from(image.height()),
                    );
                // Repeat only along axes where the area leaves the tile.
                const EPS: f32 = 0.01;
                let repeat = (
                    area.x0 < tile.x0 - EPS || area.x1 > tile.x1 + EPS,
                    area.y0 < tile.y0 - EPS || area.y1 > tile.y1 + EPS,
                );
                backend.image_pattern(
                    image,
                    &shape_bez(&Shape::Rect(*area)),
                    brush,
                    repeat,
                    *smoothing,
                    transform,
                );
            }
            DisplayItem::PushClip(shape) => {
                backend.push_layer(&shape_bez(shape), Fill::NonZero, 1.0, transform);
                stack.push(Frame::Layer);
            }
            DisplayItem::PushMask(shape) => {
                backend.push_mask_layer(&shape_bez(shape), transform);
                stack.push(Frame::Layer);
            }
            DisplayItem::PushOpacity(opacity) => {
                backend.push_layer(
                    device_rect,
                    Fill::NonZero,
                    opacity.clamp(0.0, 1.0),
                    kurbo::Affine::IDENTITY,
                );
                stack.push(Frame::Layer);
            }
            DisplayItem::PushTransform(t) => {
                stack.push(Frame::Transform(transform));
                transform *= to_kurbo_affine(*t);
            }
            DisplayItem::List(sub) => {
                if nesting < MAX_LIST_NESTING {
                    encode_list(sub, transform, device_rect, backend, nesting + 1);
                }
            }
            DisplayItem::Pop => match stack.pop() {
                Some(Frame::Transform(prev)) => transform = prev,
                Some(Frame::Layer) => backend.pop_layer(),
                None => {}
            },
        }
    }
    // Close anything left open so backends always see balanced layers.
    while let Some(frame) = stack.pop() {
        if let Frame::Layer = frame {
            backend.pop_layer();
        }
    }
}

fn ring(outer: Rect, radii: CornerRadii, widths: crate::geom::Insets) -> BezPath {
    let mut path = to_bez(&Path::rounded_rect(outer, radii));
    let inner = outer.inset(widths);
    if !inner.is_empty() {
        path.extend(to_bez(&Path::rounded_rect(inner, radii.shrink(widths))));
    }
    path
}

fn encode_border(border: &Border, transform: kurbo::Affine, backend: &mut impl Backend) {
    let w = border.widths;
    if w.top <= 0.0 && w.right <= 0.0 && w.bottom <= 0.0 && w.left <= 0.0 {
        return;
    }
    let ring = ring(border.rect, border.radii, w);
    let [top, right, bottom, left] = border.colors;
    if top == right && right == bottom && bottom == left {
        backend.fill(
            &ring,
            Fill::EvenOdd,
            &peniko::Brush::Solid(to_color(top)),
            transform,
        );
        return;
    }
    // Different colours: clip the ring to one trapezoid per side.
    let o = border.rect;
    let i = o.inset(w);
    let sides = [
        (
            top,
            w.top,
            [
                o.origin(),
                Point::new(o.x1, o.y0),
                Point::new(i.x1, i.y0),
                i.origin(),
            ],
        ),
        (
            right,
            w.right,
            [
                Point::new(o.x1, o.y0),
                Point::new(o.x1, o.y1),
                Point::new(i.x1, i.y1),
                Point::new(i.x1, i.y0),
            ],
        ),
        (
            bottom,
            w.bottom,
            [
                Point::new(o.x1, o.y1),
                Point::new(o.x0, o.y1),
                Point::new(i.x0, i.y1),
                Point::new(i.x1, i.y1),
            ],
        ),
        (
            left,
            w.left,
            [
                Point::new(o.x0, o.y1),
                o.origin(),
                i.origin(),
                Point::new(i.x0, i.y1),
            ],
        ),
    ];
    for (color, width, quad) in sides {
        if width <= 0.0 || color.a == 0 {
            continue;
        }
        backend.push_layer(
            &to_bez(&Path::polygon(&quad)),
            Fill::NonZero,
            1.0,
            transform,
        );
        backend.fill(
            &ring,
            Fill::EvenOdd,
            &peniko::Brush::Solid(to_color(color)),
            transform,
        );
        backend.pop_layer();
    }
}

fn encode_shadow(shadow: &BoxShadow, transform: kurbo::Affine, backend: &mut impl Backend) {
    if shadow.color.a == 0 {
        return;
    }
    let std_dev = f64::from(shadow.blur.max(0.0)) / 2.0;
    let box_path = to_bez(&Path::rounded_rect(shadow.rect, shadow.radii));
    if shadow.inset {
        let inner = shadow
            .rect
            .translate(shadow.offset)
            .inflate(-shadow.spread, -shadow.spread);
        let radius = shadow.radii.grow(-shadow.spread).max();
        backend.push_layer(&box_path, Fill::NonZero, 1.0, transform);
        backend.blurred_rounded_rect(
            &box_path,
            kr(inner),
            f64::from(radius),
            std_dev.max(0.01),
            to_color(shadow.color),
            true,
            transform,
        );
        backend.pop_layer();
        return;
    }
    let rect = shadow
        .rect
        .translate(shadow.offset)
        .inflate(shadow.spread, shadow.spread);
    let radius = shadow.radii.grow(shadow.spread).max();
    // Clip out the box itself: a drop shadow is only visible outside it.
    let extent = (std_dev * 3.0) as f32 + 2.0;
    let outer = rect.union(&shadow.rect).inflate(extent, extent);
    let mut clip = to_bez(&Path::rect(outer));
    clip.extend(box_path.iter());
    backend.push_layer(&clip, Fill::EvenOdd, 1.0, transform);
    if std_dev <= 0.0 {
        let path = to_bez(&Path::rounded_rect(rect, CornerRadii::uniform(radius)));
        backend.fill(
            &path,
            Fill::NonZero,
            &peniko::Brush::Solid(to_color(shadow.color)),
            transform,
        );
    } else {
        let area = to_bez(&Path::rect(rect.inflate(extent, extent)));
        backend.blurred_rounded_rect(
            &area,
            kr(rect),
            f64::from(radius),
            std_dev,
            to_color(shadow.color),
            false,
            transform,
        );
    }
    backend.pop_layer();
}
