//! Backgrounds, gradients, box shadows and masks.
//!
//! - Background layers follow CSS Backgrounds 3 §3: the bottom layer's clip
//!   area gets the background colour, then layers are painted bottom-up,
//!   each sized (§3.9), positioned (§3.6) and tiled (§3.4, including
//!   `space` and `round`) in its positioning area (`background-origin`) and
//!   clipped to its painting area (`background-clip`, rounded by
//!   `border-radius`). `background-clip: text` paints the background in an
//!   isolated group masked by the glyphs of the box's text.
//! - `background-attachment: fixed`: the positioning area is the viewport
//!   at the document scroll offset the tree is laid out for, and the image
//!   is drawn in a `PushFixed` group (clipped by the painting area, which
//!   scrolls with the page), so it stays in place while the browser's
//!   compositor scrolls the page.
//! - Gradients (CSS Images 3/4) map to gfx gradient brushes: colour stops are
//!   fixed up (§3.5.3), transition hints and non-sRGB interpolation spaces
//!   are approximated with extra stops, repeating gradients use the brush's
//!   repeat mode, elliptical radial gradients are drawn under a scale.
//! - Raster images are tiled with [`DisplayItem::TiledImage`] (one item per
//!   layer for `repeat`/`round`/`no-repeat`; one per tile for `space`).
//! - `box-shadow`: outer shadows below the background, inset shadows above
//!   it, first shadow on top.
//! - Masks (CSS Masking 1): the masked box paints in an isolated group,
//!   then its mask layers are drawn inside a destination-in mask layer
//!   ([`DisplayItem::PushMask`]). `luminance` mode converts images and
//!   gradient colours to alpha. `add` and `intersect` compositing are
//!   supported; `subtract`/`exclude` fall back to `add`.

use rustomium_gfx::{
    Affine, BoxShadow, Brush, Color, CornerRadii, DisplayList, Glyph, GlyphRun,
    Gradient as GGradient, GradientKind as GKind, GradientStop, Image, ImageSmoothing, Insets,
    Point as GPoint, Rect as GRect, Shape, Vec2,
};
use rustomium_layout::{
    BoxFragment, BoxFragmentKind, Fragment, FragmentKinds, FragmentTree, Point, Rect,
};
use rustomium_style::color::interpolate_rgba;
use rustomium_style::compositing::BlendMode;
use rustomium_style::computed::{
    BackgroundAttachment, BackgroundRepeat, BackgroundSize, BoxArea, ColorInterpolation,
    ComputedValues, CssImage, Gradient, GradientItem, GradientKind, ImageLayer, ImageLayers,
    ImageRendering, InterpolationSpace, LineDirection, MaskComposite, MaskMode, RadialShape,
    RadialSize, Rgba, Visibility,
};

use crate::{ImageProvider, color, grect, radii, snap};

/// Most tiles painted per layer (gradients and `space`d images).
const MAX_TILES: usize = 4096;

/// What background painting needs from the painter.
#[derive(Clone, Copy)]
pub(crate) struct BgContext<'a> {
    pub images: Option<&'a dyn ImageProvider>,
    /// The initial viewport in document coordinates (for `fixed`).
    pub viewport: Rect,
    /// Device pixels per CSS px (box edges snap to them, see
    /// [`crate::snap`]).
    pub scale: f32,
}

/// A layer's image, resolved.
enum Source<'a> {
    /// A decoded image and its URL.
    Raster(Image, &'a str),
    Gradient(&'a Gradient),
}

impl Source<'_> {
    fn intrinsic(&self) -> Option<(f32, f32)> {
        match self {
            Source::Raster(i, _) => Some((i.width() as f32, i.height() as f32)),
            Source::Gradient(_) => None,
        }
    }
}

fn resolve<'a>(img: &'a CssImage, cx: &BgContext<'_>) -> Option<Source<'a>> {
    match img {
        CssImage::Url(u) => {
            let i = cx.images?.css_image(u)?;
            (i.width() > 0 && i.height() > 0).then_some(Source::Raster(i, u))
        }
        CssImage::Gradient(g) => Some(Source::Gradient(g)),
    }
}

fn to_grect(r: Rect) -> GRect {
    grect(r)
}

/// The rectangle of `area` for box `b` whose (snapped) border box is `abs`.
fn area_rect(b: &BoxFragment, abs: Rect, area: BoxArea) -> Rect {
    match area {
        BoxArea::PaddingBox => abs.deflate(b.border),
        BoxArea::ContentBox => abs.deflate(b.border).deflate(b.padding),
        BoxArea::BorderBox | BoxArea::Text | BoxArea::NoClip | BoxArea::BorderArea => abs,
    }
}

fn insets(e: rustomium_layout::Edges) -> Insets {
    Insets::new(e.top, e.right, e.bottom, e.left)
}

fn area_radii(b: &BoxFragment, rad: CornerRadii, area: BoxArea) -> CornerRadii {
    match area {
        BoxArea::PaddingBox => rad.shrink(insets(b.border)),
        BoxArea::ContentBox => rad.shrink(insets(b.border.add(&b.padding))),
        _ => rad,
    }
}

/// The clip shape of `area` when a plain rectangle does not do: rounded
/// corners, or the border ring for `border-area`.
fn clip_shape(b: &BoxFragment, abs: Rect, rad: CornerRadii, area: BoxArea) -> Option<Shape> {
    if area == BoxArea::BorderArea {
        let inner = abs.deflate(b.border);
        let mut ring = rustomium_gfx::Path::rounded_rect(to_grect(abs), rad);
        if !inner.is_empty() {
            let inner_path =
                rustomium_gfx::Path::rounded_rect(to_grect(inner), rad.shrink(insets(b.border)));
            ring.extend(&reverse_path(&inner_path));
        }
        return Some(Shape::Path(ring));
    }
    let r = area_radii(b, rad, area);
    (!r.is_zero()).then(|| shape(area_rect(b, abs, area), r))
}

/// The same outline traversed backwards (closed subpaths), so that a hole
/// cut with it has the opposite winding.
fn reverse_path(p: &rustomium_gfx::Path) -> rustomium_gfx::Path {
    use rustomium_gfx::PathEl;
    let mut out = rustomium_gfx::Path::new();
    // Split into subpaths of (start point, segments).
    let mut subpaths: Vec<(GPoint, Vec<PathEl>)> = Vec::new();
    for el in p.elements() {
        match *el {
            PathEl::MoveTo(pt) => subpaths.push((pt, Vec::new())),
            PathEl::Close => {}
            other => {
                if let Some(s) = subpaths.last_mut() {
                    s.1.push(other);
                }
            }
        }
    }
    for (start, segs) in subpaths {
        let end_of = |el: &PathEl| match *el {
            PathEl::LineTo(p)
            | PathEl::QuadTo(_, p)
            | PathEl::CurveTo(_, _, p)
            | PathEl::MoveTo(p) => p,
            PathEl::Close => start,
        };
        let last = segs.last().map_or(start, end_of);
        out.move_to(last.x, last.y);
        for (i, el) in segs.iter().enumerate().rev() {
            let prev = if i == 0 { start } else { end_of(&segs[i - 1]) };
            match *el {
                PathEl::LineTo(_) => {
                    out.line_to(prev.x, prev.y);
                }
                PathEl::QuadTo(c, _) => {
                    out.quad_to(c.x, c.y, prev.x, prev.y);
                }
                PathEl::CurveTo(c1, c2, _) => {
                    out.curve_to(c2.x, c2.y, c1.x, c1.y, prev.x, prev.y);
                }
                _ => {}
            }
        }
        out.close();
    }
    out
}

fn shape(r: Rect, rad: CornerRadii) -> Shape {
    if rad.is_zero() {
        Shape::Rect(to_grect(r))
    } else {
        Shape::RoundedRect(to_grect(r), rad)
    }
}

fn smoothing(style: &ComputedValues) -> ImageSmoothing {
    match style.image_rendering {
        ImageRendering::Pixelated | ImageRendering::CrispEdges => ImageSmoothing::Pixelated,
        _ => ImageSmoothing::Smooth,
    }
}

// ------------------------------------------------------------------ sizing and tiling

/// The tile size of a layer (CSS Backgrounds 3 §3.9, plus `round`).
fn tile_size(
    size: BackgroundSize,
    repeat: (BackgroundRepeat, BackgroundRepeat),
    intrinsic: Option<(f32, f32)>,
    (aw, ah): (f32, f32),
) -> (f32, f32) {
    let ratio = intrinsic.and_then(|(w, h)| (w > 0.0 && h > 0.0).then_some(w / h));
    let (mut w, mut h, w_auto, h_auto) = match size {
        BackgroundSize::Cover | BackgroundSize::Contain => match (intrinsic, ratio) {
            (Some((iw, ih)), Some(_)) => {
                let s = if size == BackgroundSize::Cover {
                    (aw / iw).max(ah / ih)
                } else {
                    (aw / iw).min(ah / ih)
                };
                (iw * s, ih * s, false, false)
            }
            _ => (aw, ah, false, false),
        },
        BackgroundSize::Explicit(w, h) => {
            let w = w.map(|l| l.resolve(aw).max(0.0));
            let h = h.map(|l| l.resolve(ah).max(0.0));
            match (w, h) {
                (Some(w), Some(h)) => (w, h, false, false),
                (Some(w), None) => {
                    let h = match (ratio, intrinsic) {
                        (Some(r), _) => w / r,
                        (None, Some((_, ih))) => ih,
                        (None, None) => ah,
                    };
                    (w, h, false, true)
                }
                (None, Some(h)) => {
                    let w = match (ratio, intrinsic) {
                        (Some(r), _) => h * r,
                        (None, Some((iw, _))) => iw,
                        (None, None) => aw,
                    };
                    (w, h, true, false)
                }
                (None, None) => match intrinsic {
                    Some((iw, ih)) => (iw, ih, true, true),
                    None => (aw, ah, true, true),
                },
            }
        }
    };
    let rx = repeat.0 == BackgroundRepeat::Round && w > 0.0 && aw > 0.0;
    let ry = repeat.1 == BackgroundRepeat::Round && h > 0.0 && ah > 0.0;
    let (ow, oh) = (w, h);
    if rx {
        w = aw / (aw / w).round().max(1.0);
    }
    if ry {
        h = ah / (ah / h).round().max(1.0);
    }
    // Round in one dimension only, `auto` in the other: keep the ratio.
    if rx && !ry && h_auto && ow > 0.0 {
        h = oh * w / ow;
    } else if ry && !rx && w_auto && oh > 0.0 {
        w = ow * h / oh;
    }
    (w, h)
}

/// Tile positions along one axis covering `[clip0, clip1]`.
/// Returns `(first, step, count)`; `step` is 0 for a single tile.
#[allow(clippy::too_many_arguments)]
fn axis_tiles(
    repeat: BackgroundRepeat,
    area0: f32,
    area_len: f32,
    size: f32,
    pos: rustomium_style::computed::LengthPercentage,
    clip0: f32,
    clip1: f32,
    snap: bool,
) -> (f32, f32, usize) {
    let mut start = area0 + pos.resolve(area_len - size);
    if snap {
        // Raster images of whole-pixel size are anchored on whole pixels,
        // as browsers do.
        start = start.round();
    }
    let mut step = size;
    match repeat {
        BackgroundRepeat::NoRepeat => return (start, 0.0, 1),
        BackgroundRepeat::Space => {
            let n = if size > 0.0 {
                (area_len / size + 1e-4).floor()
            } else {
                0.0
            };
            if n >= 2.0 {
                step = size + (area_len - n * size) / (n - 1.0);
                start = area0;
            } else {
                return (start, 0.0, 1);
            }
        }
        BackgroundRepeat::Repeat | BackgroundRepeat::Round => {}
    }
    if step <= 0.0 || !step.is_finite() {
        return (start, 0.0, 1);
    }
    // Move the first tile to just before the clip start.
    let k = ((clip0 - start) / step).floor();
    start += k * step;
    let count = (((clip1 - start) / step).ceil().max(1.0) as usize).min(MAX_TILES);
    (start, step, count)
}

// ------------------------------------------------------------------ gradients

/// Fixed-up stops: `(offset, colour)` with offsets in gradient-length units.
fn resolve_stops(g: &Gradient, length: f32) -> Vec<(f32, Rgba)> {
    let conic = matches!(g.kind, GradientKind::Conic { .. });
    let off = |p: rustomium_style::computed::LengthPercentage| {
        if conic {
            p.fraction
        } else if length > 0.0 {
            p.resolve(length) / length
        } else {
            p.fraction
        }
    };
    // Stops with optional positions, and hints.
    let mut stops: Vec<(Option<f32>, Rgba)> = Vec::new();
    let mut hints: Vec<(usize, f32)> = Vec::new();
    for item in &g.items {
        match *item {
            GradientItem::Stop {
                color, position, ..
            } => stops.push((position.map(off), color)),
            GradientItem::Hint(p) => hints.push((stops.len(), off(p))),
        }
    }
    if stops.is_empty() {
        return Vec::new();
    }
    let n = stops.len();
    if stops[0].0.is_none() {
        stops[0].0 = Some(0.0);
    }
    if stops[n - 1].0.is_none() {
        stops[n - 1].0 = Some(if n == 1 { 0.0 } else { 1.0 });
    }
    let mut max = f32::NEG_INFINITY;
    for s in &mut stops {
        if let Some(p) = &mut s.0 {
            if *p < max {
                *p = max;
            }
            max = *p;
        }
    }
    let mut i = 0;
    while i < n {
        if stops[i].0.is_none() {
            let prev = i - 1;
            let mut next = i;
            while stops[next].0.is_none() {
                next += 1;
            }
            let (a, b) = (stops[prev].0.unwrap_or(0.0), stops[next].0.unwrap_or(1.0));
            let span = (next - prev) as f32;
            for (k, s) in stops.iter_mut().enumerate().take(next).skip(i) {
                s.0 = Some(a + (b - a) * (k - prev) as f32 / span);
            }
            i = next;
        }
        i += 1;
    }
    let mut out: Vec<(f32, Rgba)> = stops.iter().map(|(p, c)| (p.unwrap_or(0.0), *c)).collect();
    if n == 1 {
        out.push((out[0].0, out[0].1));
    }
    // Transition hints and interpolation spaces: expand segments.
    let srgb = g.interpolation == ColorInterpolation::SRGB
        || g.interpolation.space == InterpolationSpace::OtherRgb;
    let mut expanded = Vec::with_capacity(out.len());
    for (idx, w) in out.windows(2).enumerate() {
        let ((pa, ca), (pb, cb)) = (w[0], w[1]);
        expanded.push((pa, ca));
        let hint = hints.iter().find(|(at, _)| *at == idx + 1).map(|h| h.1);
        let span = pb - pa;
        if span <= 0.0 {
            continue;
        }
        let hint_frac = hint.map(|h| ((h - pa) / span).clamp(0.0, 1.0));
        if hint.is_none() && srgb {
            continue;
        }
        if let Some(hf) = hint_frac {
            if hf <= 0.0 {
                expanded.push((pa, cb));
                continue;
            }
            if hf >= 1.0 {
                expanded.push((pb, ca));
                continue;
            }
        }
        const SUB: usize = 16;
        for k in 1..SUB {
            let t = k as f32 / SUB as f32;
            let mix = match hint_frac {
                Some(hf) if (hf - 0.5).abs() > 1e-4 => t.powf(0.5f32.ln() / hf.ln()),
                _ => t,
            };
            expanded.push((
                pa + span * t,
                interpolate_rgba(ca, cb, mix, g.interpolation),
            ));
        }
    }
    if let Some(last) = out.last() {
        expanded.push(*last);
    }
    expanded
}

/// Colour at `t` of piecewise-linear stops.
fn sample(stops: &[(f32, Rgba)], t: f32) -> Rgba {
    let Some(first) = stops.first() else {
        return Rgba::TRANSPARENT;
    };
    if t <= first.0 {
        return first.1;
    }
    for w in stops.windows(2) {
        let ((pa, ca), (pb, cb)) = (w[0], w[1]);
        if t <= pb {
            if pb <= pa {
                return cb;
            }
            return interpolate_rgba(ca, cb, (t - pa) / (pb - pa), ColorInterpolation::SRGB);
        }
    }
    stops[stops.len() - 1].1
}

fn gstop(offset: f32, c: Rgba, luminance: bool) -> GradientStop {
    let c = if luminance {
        let l = 0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b;
        Rgba {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: l * c.a,
        }
    } else {
        c
    };
    GradientStop::new(offset.clamp(0.0, 1.0), color(c))
}

/// Maps stops (offsets in gradient-length units) to gfx stops for a brush
/// whose 0–1 range covers `[0, scale]` (non-repeating, clamped) or one
/// period (repeating). Returns the stops and the period (in units) the
/// brush geometry must span, or `None` for a degenerate repeating gradient
/// (painted with its last colour).
fn brush_stops(
    stops: &[(f32, Rgba)],
    repeating: bool,
    scale: f32,
    luminance: bool,
) -> Option<(Vec<GradientStop>, f32)> {
    let first = stops.first()?.0;
    let last = stops.last()?.0;
    if !repeating {
        let scale = scale.max(1e-6);
        let mut out = vec![gstop(0.0, sample(stops, 0.0), luminance)];
        for &(p, c) in stops {
            if p > 0.0 && p < scale {
                out.push(gstop(p / scale, c, luminance));
            }
        }
        out.push(gstop(1.0, sample(stops, scale), luminance));
        return Some((out, scale));
    }
    let period = last - first;
    if period <= 1e-6 {
        return None;
    }
    // Brush offset u ∈ [0,1) covers distance [0, period); the original
    // position is first + ((u - phase) mod 1) × period.
    let phase = (first / period).rem_euclid(1.0);
    let v_at = |v: f32| sample(stops, first + v * period);
    let mut out = Vec::new();
    out.push(gstop(0.0, v_at(1.0 - phase), luminance));
    for &(p, c) in stops {
        let v = (p - first) / period;
        if v > 1.0 - phase && v <= 1.0 {
            out.push(gstop(v - 1.0 + phase, c, luminance));
        }
    }
    out.push(gstop(phase, v_at(1.0), luminance));
    out.push(gstop(phase, v_at(0.0), luminance));
    for &(p, c) in stops {
        let v = (p - first) / period;
        if (0.0..1.0 - phase).contains(&v) {
            out.push(gstop(v + phase, c, luminance));
        }
    }
    out.push(gstop(1.0, v_at(1.0 - phase), luminance));
    Some((out, period))
}

/// Paints gradient `g` into tile `r` (already clipped by the caller).
fn paint_gradient(list: &mut DisplayList, g: &Gradient, r: Rect, fill: Rect, luminance: bool) {
    let (w, h) = (r.width, r.height);
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let solid = |list: &mut DisplayList, stops: &[(f32, Rgba)]| {
        if let Some(&(_, c)) = stops.last() {
            list.fill_rect(to_grect(fill), gstop(0.0, c, luminance).color);
        }
    };
    match g.kind {
        GradientKind::Linear(dir) => {
            let deg = match dir {
                LineDirection::Angle(a) => a,
                LineDirection::Corner { right, bottom } => {
                    let dx = if right { h } else { -h };
                    let dy = if bottom { w } else { -w };
                    dx.atan2(-dy).to_degrees()
                }
            };
            let th = deg.to_radians();
            let (s, c) = th.sin_cos();
            let len = (w * s).abs() + (h * c).abs();
            let stops = resolve_stops(g, len);
            let Some((gs, span)) = brush_stops(&stops, g.repeating, 1.0, luminance) else {
                solid(list, &stops);
                return;
            };
            let (cx, cy) = (r.x + w / 2.0, r.y + h / 2.0);
            let (dx, dy) = (s, -c);
            let start = GPoint::new(cx - dx * len / 2.0, cy - dy * len / 2.0);
            let end = GPoint::new(start.x + dx * len * span, start.y + dy * len * span);
            list.fill_rect(
                to_grect(fill),
                Brush::Gradient(Box::new(GGradient {
                    kind: GKind::Linear { start, end },
                    stops: gs,
                    repeat: g.repeating,
                })),
            );
        }
        GradientKind::Radial {
            shape,
            size,
            position,
        } => {
            let cx = r.x + position.0.resolve(w);
            let cy = r.y + position.1.resolve(h);
            let (l, t, rr, b) = (cx - r.x, cy - r.y, r.right() - cx, r.bottom() - cy);
            let (sx_min, sy_min) = (l.abs().min(rr.abs()), t.abs().min(b.abs()));
            let (sx_max, sy_max) = (l.abs().max(rr.abs()), t.abs().max(b.abs()));
            let circle = shape == RadialShape::Circle;
            let corner = |far: bool| {
                let xs = [l.abs(), rr.abs()];
                let ys = [t.abs(), b.abs()];
                let mut best = (0.0f32, 0.0f32, if far { -1.0f32 } else { f32::INFINITY });
                for x in xs {
                    for y in ys {
                        let d = (x * x + y * y).sqrt();
                        if (far && d > best.2) || (!far && d < best.2) {
                            best = (x, y, d);
                        }
                    }
                }
                best
            };
            let (rx, ry) = match size {
                RadialSize::Circle(px) => (px, px),
                RadialSize::Ellipse(a, bb) => (a.resolve(w).max(0.0), bb.resolve(h).max(0.0)),
                RadialSize::ClosestSide if circle => {
                    let v = sx_min.min(sy_min);
                    (v, v)
                }
                RadialSize::FarthestSide if circle => {
                    let v = sx_max.max(sy_max);
                    (v, v)
                }
                RadialSize::ClosestSide => (sx_min, sy_min),
                RadialSize::FarthestSide => (sx_max, sy_max),
                RadialSize::ClosestCorner | RadialSize::FarthestCorner => {
                    let far = size == RadialSize::FarthestCorner;
                    let (x, y, d) = corner(far);
                    if circle {
                        (d, d)
                    } else {
                        let (sx, sy) = if far {
                            (sx_max, sy_max)
                        } else {
                            (sx_min, sy_min)
                        };
                        if sx <= 0.0 || sy <= 0.0 {
                            (d, d)
                        } else {
                            let k = sy / sx;
                            let rx = (x * x + (y / k) * (y / k)).sqrt();
                            (rx, rx * k)
                        }
                    }
                }
            };
            let stops = resolve_stops(g, rx);
            if rx <= 0.0 || ry <= 0.0 {
                solid(list, &stops);
                return;
            }
            let last = stops.last().map_or(1.0, |s| s.0).max(1.0);
            let Some((gs, span)) = brush_stops(&stops, g.repeating, last, luminance) else {
                solid(list, &stops);
                return;
            };
            let brush = Brush::Gradient(Box::new(GGradient {
                kind: GKind::Radial {
                    center: GPoint::new(cx, cy),
                    radius: rx * span,
                },
                stops: gs,
                repeat: g.repeating,
            }));
            let k = ry / rx;
            if (k - 1.0).abs() < 1e-4 {
                list.fill_rect(to_grect(fill), brush);
            } else {
                // Elliptical: scale y about the centre.
                list.push_transform(
                    Affine::translate(cx, cy)
                        * Affine::scale_non_uniform(1.0, k)
                        * Affine::translate(-cx, -cy),
                );
                let inv = |y: f32| cy + (y - cy) / k;
                list.fill_rect(
                    GRect::new(fill.x, inv(fill.y), fill.right(), inv(fill.bottom())),
                    brush,
                );
                list.pop();
            }
        }
        GradientKind::Conic { from, position } => {
            let cx = r.x + position.0.resolve(w);
            let cy = r.y + position.1.resolve(h);
            let stops = resolve_stops(g, 1.0);
            let Some((gs, span)) = brush_stops(&stops, g.repeating, 1.0, luminance) else {
                solid(list, &stops);
                return;
            };
            let start = (from - 90.0).to_radians();
            let end = start + std::f32::consts::TAU * span;
            list.fill_rect(
                to_grect(fill),
                Brush::Gradient(Box::new(GGradient {
                    kind: GKind::Sweep {
                        center: GPoint::new(cx, cy),
                        start_angle: start,
                        end_angle: end,
                    },
                    stops: gs,
                    repeat: g.repeating,
                })),
            );
        }
    }
}

// ------------------------------------------------------------------ layers

/// Geometry of one layer.
struct LayerGeometry {
    /// Positioning area.
    positioning: Rect,
    /// Painting area (clip) bounds.
    clip: Rect,
    /// The exact clip when not `clip` itself (rounded, border ring).
    clip_shape: Option<Shape>,
}

/// Paints one image layer.
fn paint_layer(
    list: &mut DisplayList,
    layer: &ImageLayer<'_>,
    src: &Source<'_>,
    geo: &LayerGeometry,
    smooth: ImageSmoothing,
    luminance: bool,
    images: Option<&dyn ImageProvider>,
) {
    if layer.attachment == BackgroundAttachment::Fixed {
        // Fixed to the viewport (the positioning area, at the scroll
        // offset painted at): the painting area clips it and scrolls with
        // the page, the image is drawn over the viewport in a fixed group
        // so it stays in place while the compositor scrolls the page.
        if geo.clip.is_empty() {
            return;
        }
        let area = geo.positioning;
        list.push_clip(
            geo.clip_shape
                .clone()
                .unwrap_or(Shape::Rect(to_grect(geo.clip))),
        );
        list.push_fixed(Vec2::new(area.x, area.y));
        let inner = LayerGeometry {
            positioning: area,
            clip: area,
            clip_shape: None,
        };
        paint_layer_tiles(list, layer, src, &inner, smooth, luminance, images);
        list.pop();
        list.pop();
        return;
    }
    paint_layer_tiles(list, layer, src, geo, smooth, luminance, images);
}

/// Paints one image layer's tiles (see [`paint_layer`]).
fn paint_layer_tiles(
    list: &mut DisplayList,
    layer: &ImageLayer<'_>,
    src: &Source<'_>,
    geo: &LayerGeometry,
    smooth: ImageSmoothing,
    luminance: bool,
    images: Option<&dyn ImageProvider>,
) {
    let area = geo.positioning;
    let clip = geo.clip;
    if clip.is_empty() {
        return;
    }
    let (tw, th) = tile_size(
        layer.size,
        layer.repeat,
        src.intrinsic(),
        (area.width, area.height),
    );
    if !(tw > 0.0 && th > 0.0 && tw.is_finite() && th.is_finite()) {
        return;
    }
    let (x0, sx, nx) = axis_tiles(
        layer.repeat.0,
        area.x,
        area.width,
        tw,
        layer.position_x,
        clip.x,
        clip.right(),
        matches!(src, Source::Raster(..)) && (tw - tw.round()).abs() < 1e-3,
    );
    let (y0, sy, ny) = axis_tiles(
        layer.repeat.1,
        area.y,
        area.height,
        th,
        layer.position_y,
        clip.y,
        clip.bottom(),
        matches!(src, Source::Raster(..)) && (th - th.round()).abs() < 1e-3,
    );
    let rounded = geo.clip_shape.is_some();
    if let Some(s) = &geo.clip_shape {
        list.push_clip(s.clone());
    }
    match src {
        Source::Raster(image, url) => {
            // Vector images are re-rendered for the tile size.
            let sized = images.and_then(|p| p.css_image_sized(url, tw, th));
            let image = sized.as_ref().unwrap_or(image);
            let image = if luminance {
                image.luminance_to_alpha()
            } else {
                image.clone()
            };
            let contiguous = |step: f32, size: f32, n: usize| n == 1 || (step - size).abs() < 1e-3;
            if contiguous(sx, tw, nx) && contiguous(sy, th, ny) {
                // One tiled item covers the whole layer.
                let ext_x = if nx == 1 && sx == 0.0 {
                    (x0, x0 + tw)
                } else {
                    (clip.x, clip.right())
                };
                let ext_y = if ny == 1 && sy == 0.0 {
                    (y0, y0 + th)
                } else {
                    (clip.y, clip.bottom())
                };
                let a = GRect::new(
                    ext_x.0.max(clip.x),
                    ext_y.0.max(clip.y),
                    ext_x.1.min(clip.right()),
                    ext_y.1.min(clip.bottom()),
                );
                if !a.is_empty() {
                    list.tiled_image(image, GRect::new(x0, y0, x0 + tw, y0 + th), a, smooth);
                }
            } else {
                let mut n = 0;
                'outer: for j in 0..ny {
                    for i in 0..nx {
                        n += 1;
                        if n > MAX_TILES {
                            break 'outer;
                        }
                        let x = x0 + sx * i as f32;
                        let y = y0 + sy * j as f32;
                        let t = GRect::new(x, y, x + tw, y + th);
                        let a = t.intersect(&to_grect(clip));
                        if !a.is_empty() {
                            list.tiled_image(image.clone(), t, a, smooth);
                        }
                    }
                }
            }
        }
        Source::Gradient(g) => {
            let mut n = 0;
            'outer: for j in 0..ny {
                for i in 0..nx {
                    n += 1;
                    if n > MAX_TILES {
                        break 'outer;
                    }
                    let x = x0 + sx * i as f32;
                    let y = y0 + sy * j as f32;
                    let t = Rect::new(x, y, tw, th);
                    let f = t.intersect(&clip);
                    if f.width > 0.0 && f.height > 0.0 {
                        paint_gradient(list, g, t, f, luminance);
                    }
                }
            }
        }
    }
    if rounded {
        list.pop();
    }
}

fn positioning_area(
    b: &BoxFragment,
    abs: Rect,
    layer: &ImageLayer<'_>,
    cx: &BgContext<'_>,
) -> Rect {
    match layer.attachment {
        BackgroundAttachment::Fixed => cx.viewport,
        BackgroundAttachment::Local if b.clips_overflow() => {
            // The scrollable overflow area (the box is painted unscrolled).
            let area = area_rect(b, abs, layer.origin);
            let mut r = area;
            let origin = Point::new(abs.x, abs.y);
            extend_overflow(&b.children, origin, &mut r, 0);
            // Content edges grow the area; padding at the end is kept.
            let pad_r = abs.deflate(b.border).right() - area.right();
            let pad_b = abs.deflate(b.border).bottom() - area.bottom();
            if r.right() > area.right() {
                r.width += pad_r.max(0.0);
            }
            if r.bottom() > area.bottom() {
                r.height += pad_b.max(0.0);
            }
            r
        }
        _ => area_rect(b, abs, layer.origin),
    }
}

/// Grows `r` by the border boxes of `children` (scrollable overflow).
fn extend_overflow(children: &[Fragment], origin: Point, r: &mut Rect, depth: usize) {
    if depth > 64 {
        return;
    }
    for c in children {
        let fr = c.rect().translate(origin.x, origin.y);
        if fr.width > 0.0 || fr.height > 0.0 {
            *r = r.union(&fr);
        }
        if let Fragment::Box(b) = c
            && b.clips_overflow()
        {
            continue;
        }
        extend_overflow(c.children(), fr.origin(), r, depth + 1);
    }
}

/// Whether the box has background images (any non-`none` layer).
pub(crate) fn has_images(style: &ComputedValues) -> bool {
    !style.backgrounds.background.is_none()
}

/// Paints the background of `b` (colour and image layers). `abs` is the
/// snapped border box and `rad` its outer radii.
pub(crate) fn paint_background(
    list: &mut DisplayList,
    b: &BoxFragment,
    abs: Rect,
    rad: CornerRadii,
    cx: &BgContext<'_>,
) {
    let style = &b.style;
    let layers = &style.backgrounds.background;
    let has_color = !style.background_color.is_transparent();
    if !has_color && layers.is_none() {
        return;
    }
    let text_clip = (0..layers.len()).any(|i| layers.layer(i).clip == BoxArea::Text);
    if text_clip {
        // Isolated group masked by the glyphs.
        list.push_clip(Shape::Rect(to_grect(abs)));
    }
    // Compositing and Blending 1 §7: layers blend with the layers below
    // them and the colour only, in an isolated group.
    let blend = |i: usize| style.compositing.background_blend(i);
    let blending =
        (0..layers.len()).any(|i| layers.layer(i).image.is_some() && blend(i) != BlendMode::Normal);
    if blending {
        list.push_blend(rustomium_gfx::BlendMode::Normal);
    }
    let bottom = layers.layer(layers.len().saturating_sub(1));
    if has_color {
        let area = if bottom.clip == BoxArea::Text {
            BoxArea::BorderBox
        } else {
            bottom.clip
        };
        let r = area_rect(b, abs, area);
        if !r.is_empty() {
            let s = clip_shape(b, abs, rad, area).unwrap_or(Shape::Rect(to_grect(r)));
            list.fill(s, color(style.background_color));
        }
    }
    let smooth = smoothing(style);
    for i in (0..layers.len()).rev() {
        let layer = layers.layer(i);
        let Some(img) = layer.image else { continue };
        let Some(src) = resolve(img, cx) else {
            continue;
        };
        let clip_area = if layer.clip == BoxArea::Text {
            BoxArea::BorderBox
        } else {
            layer.clip
        };
        let geo = LayerGeometry {
            positioning: positioning_area(b, abs, &layer, cx),
            clip: area_rect(b, abs, clip_area),
            clip_shape: clip_shape(b, abs, rad, clip_area),
        };
        paint_blended_layer(list, blend(i), |list| {
            paint_layer(list, &layer, &src, &geo, smooth, false, cx.images);
        });
    }
    if blending {
        list.pop();
    }
    if text_clip {
        list.push_mask(Shape::Rect(to_grect(abs)));
        text_glyphs(list, &b.children, abs.origin(), 0);
        list.pop();
        list.pop();
    }
}

/// Emits the glyphs of the text under `children` (for `background-clip: text`).
fn text_glyphs(list: &mut DisplayList, children: &[Fragment], origin: Point, depth: usize) {
    if depth > 256 {
        return;
    }
    for c in children {
        match c {
            Fragment::Text(t) => {
                if t.style.visibility != Visibility::Visible {
                    continue;
                }
                let abs = t.rect.translate(origin.x, origin.y);
                for run in &t.runs {
                    if run.glyphs.is_empty() {
                        continue;
                    }
                    list.glyph_run(GlyphRun {
                        font: run.font.clone(),
                        size: run.size,
                        origin: GPoint::new(abs.x, abs.y + t.baseline),
                        glyphs: run
                            .glyphs
                            .iter()
                            .map(|g| Glyph {
                                id: g.id,
                                x: g.x,
                                y: g.y,
                            })
                            .collect(),
                        brush: Color::BLACK.into(),
                    });
                }
            }
            other => {
                let r = other.rect().translate(origin.x, origin.y);
                text_glyphs(list, other.children(), r.origin(), depth + 1);
            }
        }
    }
}

/// Paints the canvas background images (root or propagated `<body>`
/// layers) over `canvas` (CSS Backgrounds 3 §2.11). The canvas colour is
/// painted by the caller.
pub(crate) fn paint_canvas(
    list: &mut DisplayList,
    tree: &FragmentTree,
    canvas: Rect,
    cx: &BgContext<'_>,
) {
    let Some(root) = tree.root.children.iter().find_map(|c| match c {
        Fragment::Box(b) if b.background_propagated => Some(b),
        _ => None,
    }) else {
        return;
    };
    let root_abs = snap(root.rect, cx.scale);
    // The `<body>` whose background propagated, if the root's own is empty.
    let source = if !root.style.background_color.is_transparent() || has_images(&root.style) {
        root
    } else {
        root.children
            .iter()
            .find_map(|c| match c {
                Fragment::Box(b) if b.background_propagated => Some(b),
                _ => None,
            })
            .unwrap_or(root)
    };
    let layers = &source.style.backgrounds.background;
    if layers.is_none() {
        return;
    }
    let smooth = smoothing(&source.style);
    for i in (0..layers.len()).rev() {
        let layer = layers.layer(i);
        let Some(img) = layer.image else { continue };
        let Some(src) = resolve(img, cx) else {
            continue;
        };
        // Positioned against the root element's boxes.
        let positioning = if layer.attachment == BackgroundAttachment::Fixed {
            cx.viewport
        } else {
            area_rect(root, root_abs, layer.origin)
        };
        let geo = LayerGeometry {
            positioning,
            clip: canvas,
            clip_shape: None,
        };
        let mode = source.style.compositing.background_blend(i);
        paint_blended_layer(list, mode, |list| {
            paint_layer(list, &layer, &src, &geo, smooth, false, cx.images);
        });
    }
}

/// Paints a background layer with `paint`, blended with what is under it
/// with `mode` (`background-blend-mode`).
fn paint_blended_layer(
    list: &mut DisplayList,
    mode: BlendMode,
    paint: impl FnOnce(&mut DisplayList),
) {
    if mode == BlendMode::Normal {
        return paint(list);
    }
    let start = list.len();
    list.push_blend(crate::compositing::blend(mode));
    paint(list);
    if list.draws_since(start) {
        list.pop();
    } else {
        list.truncate(start);
    }
}

/// The URLs of the CSS images (`background-image`, `mask-image`) used by
/// the rendered boxes of `tree`, deduplicated, in tree order. URLs are as
/// computed: absolute when the stylesheet had a base URL, otherwise as
/// written (resolve those against the document base URL).
pub fn css_image_urls(tree: &FragmentTree) -> Vec<std::sync::Arc<str>> {
    let mut out: Vec<std::sync::Arc<str>> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    // Only the subtrees with boxes that have background or mask images.
    let kinds = rustomium_layout::FragmentKinds::IMAGES;
    let mut stack: Vec<&Fragment> = if tree.root.children.has(kinds) {
        tree.root.children.iter().collect()
    } else {
        Vec::new()
    };
    while let Some(f) = stack.pop() {
        if let Fragment::Box(b) = f {
            let bg = &b.style.backgrounds;
            let images = bg
                .background
                .images
                .iter()
                .chain(bg.mask.layers.images.iter())
                .flatten();
            for img in images {
                if let Some(u) = img.url()
                    && !u.is_empty()
                    && seen.insert(u.clone())
                {
                    out.push(u.clone());
                }
            }
        }
        if f.subtree_has(kinds) {
            stack.extend(f.children().iter().rev());
        }
    }
    out
}

/// `text-shadow` of a text fragment (below its text and decorations, first
/// shadow on top). Blur is approximated by a few offset copies at reduced
/// opacity (glyphs cannot be blurred by the rasterizer).
pub(crate) fn paint_text_shadows(
    list: &mut DisplayList,
    t: &rustomium_layout::TextFragment,
    x: f32,
    baseline: f32,
    turned: Option<bool>,
) {
    if t.style.text_shadow.is_empty() {
        return;
    }
    for s in t.style.text_shadow.iter().rev() {
        if s.color.is_transparent() {
            continue;
        }
        // Offsets are physical: in the space of turned text, rotated back.
        let (ox, oy) = match turned {
            None => (s.offset_x, s.offset_y),
            Some(false) => (s.offset_y, -s.offset_x),
            Some(true) => (-s.offset_y, s.offset_x),
        };
        let taps: Vec<(f32, f32, f32)> = if s.blur <= 0.5 {
            vec![(0.0, 0.0, 1.0)]
        } else {
            let r = s.blur / 2.0;
            let mut v = vec![(0.0, 0.0, 0.3)];
            for k in 0..8 {
                let a = k as f32 * std::f32::consts::FRAC_PI_4;
                v.push((r * a.cos(), r * a.sin(), 0.12));
            }
            v
        };
        for (dx, dy, alpha) in taps {
            let c = Rgba {
                a: s.color.a * alpha,
                ..s.color
            };
            for run in &t.runs {
                if run.glyphs.is_empty() {
                    continue;
                }
                list.glyph_run(GlyphRun {
                    font: run.font.clone(),
                    size: run.size,
                    origin: GPoint::new(x + ox + dx, baseline + oy + dy),
                    glyphs: run
                        .glyphs
                        .iter()
                        .map(|g| Glyph {
                            id: g.id,
                            x: g.x,
                            y: g.y,
                        })
                        .collect(),
                    brush: color(c).into(),
                });
            }
        }
    }
}

// ------------------------------------------------------------------ shadows

/// Fragment counts of inline boxes with box shadows, to slice their
/// shadows at line breaks (`box-decoration-break: slice`).
pub(crate) struct InlineFragments {
    total: std::collections::HashMap<rustomium_dom::NodeId, usize>,
    seen: std::collections::HashMap<rustomium_dom::NodeId, usize>,
}

impl InlineFragments {
    pub(crate) fn new(tree: &FragmentTree) -> Self {
        let mut total = std::collections::HashMap::new();
        // (Only below lists that hold boxes with shadows.)
        let mut stack: Vec<&Fragment> = Vec::new();
        if tree.root.children.has(FragmentKinds::SHADOWS) {
            stack.extend(tree.root.children.iter());
        }
        while let Some(f) = stack.pop() {
            if let Fragment::Box(b) = f
                && b.kind == BoxFragmentKind::Inline
                && b.pseudo.is_none()
                && !b.style.backgrounds.box_shadow.is_empty()
                && !b.style.backgrounds.decoration_break_clone
                && let Some(n) = b.node
            {
                *total.entry(n).or_insert(0) += 1;
            }
            if f.subtree_has(FragmentKinds::SHADOWS) {
                stack.extend(f.children());
            }
        }
        InlineFragments {
            total,
            seen: std::collections::HashMap::new(),
        }
    }

    /// Whether `b` is one of the boxes with shadows sliced.
    pub(crate) fn slices(&self, b: &BoxFragment) -> bool {
        !self.total.is_empty()
            && b.kind == BoxFragmentKind::Inline
            && b.pseudo.is_none()
            && b.node.is_some_and(|n| self.total.contains_key(&n))
    }

    /// For the next painted fragment of an inline box: whether its start
    /// and end sides are broken (open).
    pub(crate) fn next(&mut self, b: &BoxFragment) -> (bool, bool) {
        let Some(n) = b
            .node
            .filter(|_| b.kind == BoxFragmentKind::Inline && b.pseudo.is_none())
        else {
            return (false, false);
        };
        let Some(&total) = self.total.get(&n) else {
            return (false, false);
        };
        let seen = self.seen.entry(n).or_insert(0);
        let index = *seen;
        *seen += 1;
        (index > 0, index + 1 < total)
    }
}

fn shadows(
    list: &mut DisplayList,
    b: &BoxFragment,
    abs: Rect,
    rad: CornerRadii,
    inset: bool,
    (open_left, open_right): (bool, bool),
) {
    if b.kind == BoxFragmentKind::Viewport {
        return;
    }
    // Sliced inline fragments: extend the shadow past the broken sides and
    // clip it there, as if the box continued.
    const FAR: f32 = 1e4;
    let sliced = !inset && (open_left || open_right);
    if sliced {
        let x0 = if open_left { abs.x } else { abs.x - FAR };
        let x1 = if open_right {
            abs.right()
        } else {
            abs.right() + FAR
        };
        list.push_clip(Shape::Rect(GRect::new(
            x0,
            abs.y - FAR,
            x1,
            abs.bottom() + FAR,
        )));
    }
    let abs = if sliced {
        let l = if open_left { FAR } else { 0.0 };
        let r = if open_right { FAR } else { 0.0 };
        Rect::new(abs.x - l, abs.y, abs.width + l + r, abs.height)
    } else {
        abs
    };
    for s in b.style.backgrounds.box_shadow.iter().rev() {
        if s.inset != inset || s.color.is_transparent() {
            continue;
        }
        let (rect, radii) = if inset {
            let pr = abs.deflate(b.border);
            (pr, rad.shrink(insets(b.border)))
        } else {
            (abs, rad)
        };
        if rect.is_empty() {
            continue;
        }
        list.box_shadow(BoxShadow {
            rect: to_grect(rect),
            radii,
            offset: Vec2::new(s.offset_x, s.offset_y),
            blur: s.blur,
            spread: s.spread,
            color: color(s.color),
            inset,
        });
    }
    if sliced {
        list.pop();
    }
}

/// Outer `box-shadow`s (below the background); `slice` gives the broken
/// (open) start and end sides of an inline fragment.
pub(crate) fn paint_outer_shadows(
    list: &mut DisplayList,
    b: &BoxFragment,
    abs: Rect,
    rad: CornerRadii,
    slice: (bool, bool),
) {
    if !b.style.backgrounds.box_shadow.is_empty() {
        shadows(list, b, abs, rad, false, slice);
    }
}

/// Inset `box-shadow`s (above the background, below the border).
pub(crate) fn paint_inset_shadows(
    list: &mut DisplayList,
    b: &BoxFragment,
    abs: Rect,
    rad: CornerRadii,
) {
    if !b.style.backgrounds.box_shadow.is_empty() {
        shadows(list, b, abs, rad, true, (false, false));
    }
}

// ------------------------------------------------------------------ masks

/// Whether `style` has a mask (some `mask-image` layer is not `none`).
pub(crate) fn has_mask(style: &ComputedValues) -> bool {
    !style.backgrounds.mask.layers.is_none()
}

fn mask_extent(b: &BoxFragment, abs: Rect) -> Rect {
    let layers = &b.style.backgrounds.mask.layers;
    if (0..layers.len()).any(|i| layers.layer(i).clip == BoxArea::NoClip) {
        // Effectively unclipped.
        abs.inflate(rustomium_layout::Edges::new(1e5, 1e5, 1e5, 1e5))
    } else {
        abs
    }
}

/// Starts the isolated group of a masked box (balanced by [`end_mask`]
/// followed by one `Pop`).
pub(crate) fn begin_mask(list: &mut DisplayList, b: &BoxFragment, abs: Rect, scale: f32) {
    list.push_clip(Shape::Rect(to_grect(mask_extent(b, snap(abs, scale)))));
}

/// Applies the mask layers of `b` to the group started by [`begin_mask`].
pub(crate) fn end_mask(list: &mut DisplayList, b: &BoxFragment, abs: Rect, cx: &BgContext<'_>) {
    let abs = snap(abs, cx.scale);
    let mask = &b.style.backgrounds.mask;
    let layers: &ImageLayers = &mask.layers;
    let extent = mask_extent(b, abs);
    let rad = if b.kind == BoxFragmentKind::Inline {
        CornerRadii::ZERO
    } else {
        radii(&b.style, abs)
    };
    let smooth = smoothing(&b.style);
    list.push_mask(Shape::Rect(to_grect(extent)));
    for i in (0..layers.len()).rev() {
        let layer = layers.layer(i);
        let composite = mask.composite(i);
        // Intersect with what the layers below produced.
        let intersect = composite == MaskComposite::Intersect && i + 1 < layers.len();
        if intersect {
            list.push_mask(Shape::Rect(to_grect(extent)));
        }
        if let Some(src) = layer.image.and_then(|img| resolve(img, cx)) {
            let clip_area = if layer.clip == BoxArea::NoClip {
                BoxArea::BorderBox
            } else {
                layer.clip
            };
            let geo = LayerGeometry {
                positioning: area_rect(b, abs, layer.origin),
                clip: if layer.clip == BoxArea::NoClip {
                    extent
                } else {
                    area_rect(b, abs, clip_area)
                },
                clip_shape: if layer.clip == BoxArea::NoClip {
                    None
                } else {
                    clip_shape(b, abs, rad, clip_area)
                },
            };
            let luminance = mask.mode(i) == MaskMode::Luminance;
            paint_layer(list, &layer, &src, &geo, smooth, luminance, cx.images);
        }
        if intersect {
            list.pop();
        }
    }
    list.pop();
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustomium_style::computed::LengthPercentage;

    #[test]
    fn tile_sizes() {
        use BackgroundRepeat::{NoRepeat, Repeat, Round};
        let auto = BackgroundSize::AUTO;
        assert_eq!(
            tile_size(auto, (Repeat, Repeat), Some((10.0, 20.0)), (100.0, 100.0)),
            (10.0, 20.0)
        );
        assert_eq!(
            tile_size(
                BackgroundSize::Cover,
                (Repeat, Repeat),
                Some((10.0, 20.0)),
                (100.0, 100.0)
            ),
            (100.0, 200.0)
        );
        assert_eq!(
            tile_size(
                BackgroundSize::Contain,
                (Repeat, Repeat),
                Some((10.0, 20.0)),
                (100.0, 100.0)
            ),
            (50.0, 100.0)
        );
        // Gradients size to the area.
        assert_eq!(
            tile_size(auto, (Repeat, Repeat), None, (30.0, 40.0)),
            (30.0, 40.0)
        );
        // One explicit dimension keeps the ratio.
        assert_eq!(
            tile_size(
                BackgroundSize::Explicit(Some(LengthPercentage::px(30.0)), None),
                (NoRepeat, NoRepeat),
                Some((10.0, 20.0)),
                (100.0, 100.0)
            ),
            (30.0, 60.0)
        );
        // Round: 100 / 30 → 3 tiles of 33.33; auto height follows.
        let (w, h) = tile_size(auto, (Round, NoRepeat), Some((30.0, 30.0)), (100.0, 100.0));
        assert!((w - 100.0 / 3.0).abs() < 1e-3 && (h - w).abs() < 1e-3);
    }

    #[test]
    fn spacing_tiles() {
        let (x, step, n) = axis_tiles(
            BackgroundRepeat::Space,
            0.0,
            100.0,
            30.0,
            LengthPercentage::ZERO,
            0.0,
            100.0,
            false,
        );
        assert_eq!((x, n), (0.0, 3));
        assert!((step - 35.0).abs() < 1e-4);
        let (x, step, n) = axis_tiles(
            BackgroundRepeat::Repeat,
            0.0,
            100.0,
            30.0,
            LengthPercentage::percent(50.0),
            0.0,
            100.0,
            false,
        );
        assert_eq!((step, n), (30.0, 5));
        assert!((x - (35.0 - 60.0)).abs() < 1e-4);
    }
}
