//! Interpolation of computed values (CSS Values 4 §3 "Combining Values",
//! CSS Transitions 1 §3, CSS Transforms 2 §16).
//!
//! Animations interpolate between two complete [`ComputedValues`] (the
//! keyframes or a transition's start and end styles, each computed in the
//! element's context) property by property. Properties without an
//! interpolation (or with incompatible values, such as `auto` and a length)
//! animate discretely: the start value until progress 0.5, then the end
//! value.

use std::sync::Arc;

use crate::computed::{
    ComputedValues, Display, LengthPercentage, LengthPercentageAuto, LineHeight, MaxSize, Rgba,
    Rotate, Shadow, Size, TransformFunction, Visibility,
};
use crate::properties::LonghandId;
use crate::svg::{FilterFunction, SvgColor, SvgPaint};

type L = LonghandId;

fn lerp(a: f32, b: f32, p: f64) -> f32 {
    (a as f64 + (b as f64 - a as f64) * p) as f32
}

/// The initial value of a filter function for interpolation (Filter
/// Effects 1 §8): its "no effect" value.
fn filter_initial(f: &FilterFunction) -> Option<FilterFunction> {
    Some(match f {
        FilterFunction::Url(_) => return None,
        FilterFunction::Blur(_) => FilterFunction::Blur(0.0),
        FilterFunction::Brightness(_) => FilterFunction::Brightness(1.0),
        FilterFunction::Contrast(_) => FilterFunction::Contrast(1.0),
        FilterFunction::Grayscale(_) => FilterFunction::Grayscale(0.0),
        FilterFunction::HueRotate(_) => FilterFunction::HueRotate(0.0),
        FilterFunction::Invert(_) => FilterFunction::Invert(0.0),
        FilterFunction::Opacity(_) => FilterFunction::Opacity(1.0),
        FilterFunction::Saturate(_) => FilterFunction::Saturate(1.0),
        FilterFunction::Sepia(_) => FilterFunction::Sepia(0.0),
        FilterFunction::DropShadow { .. } => FilterFunction::DropShadow {
            color: SvgColor::Color(Rgba::TRANSPARENT),
            dx: 0.0,
            dy: 0.0,
            blur: 0.0,
        },
    })
}

fn lerp_filter(
    a: &FilterFunction,
    b: &FilterFunction,
    colors: (Rgba, Rgba),
    p: f64,
) -> Option<FilterFunction> {
    use FilterFunction as F;
    Some(match (a, b) {
        (F::Blur(x), F::Blur(y)) => F::Blur(lerp(*x, *y, p).max(0.0)),
        (F::Brightness(x), F::Brightness(y)) => F::Brightness(lerp(*x, *y, p).max(0.0)),
        (F::Contrast(x), F::Contrast(y)) => F::Contrast(lerp(*x, *y, p).max(0.0)),
        (F::Grayscale(x), F::Grayscale(y)) => F::Grayscale(lerp(*x, *y, p).clamp(0.0, 1.0)),
        (F::HueRotate(x), F::HueRotate(y)) => F::HueRotate(lerp(*x, *y, p)),
        (F::Invert(x), F::Invert(y)) => F::Invert(lerp(*x, *y, p).clamp(0.0, 1.0)),
        (F::Opacity(x), F::Opacity(y)) => F::Opacity(lerp(*x, *y, p).clamp(0.0, 1.0)),
        (F::Saturate(x), F::Saturate(y)) => F::Saturate(lerp(*x, *y, p).max(0.0)),
        (F::Sepia(x), F::Sepia(y)) => F::Sepia(lerp(*x, *y, p).clamp(0.0, 1.0)),
        (
            F::DropShadow {
                color: c1,
                dx: x1,
                dy: y1,
                blur: b1,
            },
            F::DropShadow {
                color: c2,
                dx: x2,
                dy: y2,
                blur: b2,
            },
        ) => F::DropShadow {
            color: SvgColor::Color(lerp_color(
                svg_color(c1, colors.0),
                svg_color(c2, colors.1),
                p,
            )),
            dx: lerp(*x1, *x2, p),
            dy: lerp(*y1, *y2, p),
            blur: lerp(*b1, *b2, p).max(0.0),
        },
        _ => return None,
    })
}

/// Interpolates `filter` lists: function by function when one list is
/// a prefix of the other in kinds (the missing ones from their initial
/// values), `none` as the initial values of the other list. `None`:
/// discrete.
#[allow(clippy::type_complexity)]
fn lerp_filters(
    a: Option<&[FilterFunction]>,
    b: Option<&[FilterFunction]>,
    colors: (Rgba, Rgba),
    p: f64,
) -> Option<Option<Arc<[FilterFunction]>>> {
    let a = a.unwrap_or(&[]);
    let b = b.unwrap_or(&[]);
    if a.is_empty() && b.is_empty() {
        return Some(None);
    }
    let n = a.len().max(b.len());
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let (x, y) = match (a.get(i), b.get(i)) {
            (Some(x), Some(y)) => (x.clone(), y.clone()),
            (Some(x), None) => (x.clone(), filter_initial(x)?),
            (None, Some(y)) => (filter_initial(y)?, y.clone()),
            (None, None) => return None,
        };
        out.push(lerp_filter(&x, &y, colors, p)?);
    }
    Some(Some(out.into()))
}

fn lerp_lp(a: LengthPercentage, b: LengthPercentage, p: f64) -> LengthPercentage {
    LengthPercentage {
        px: lerp(a.px, b.px, p),
        fraction: lerp(a.fraction, b.fraction, p),
    }
}

/// [`lerp_lp`] for properties that take no negative values: what is negative
/// at any percentage basis is 0.
fn lerp_positive(a: LengthPercentage, b: LengthPercentage, p: f64) -> LengthPercentage {
    let mut v = lerp_lp(a, b, p);
    if v.fraction <= 0.0 {
        v.px = v.px.max(0.0);
    }
    if v.px <= 0.0 {
        v.fraction = v.fraction.max(0.0);
    }
    v
}

fn lerp_lpa(
    a: LengthPercentageAuto,
    b: LengthPercentageAuto,
    p: f64,
) -> Option<LengthPercentageAuto> {
    match (a, b) {
        (LengthPercentageAuto::LengthPercentage(x), LengthPercentageAuto::LengthPercentage(y)) => {
            Some(LengthPercentageAuto::LengthPercentage(lerp_lp(x, y, p)))
        }
        _ => None,
    }
}

fn lerp_size(a: Size, b: Size, p: f64, non_negative: bool) -> Option<Size> {
    match (a, b) {
        (Size::LengthPercentage(x), Size::LengthPercentage(y)) => {
            let f = if non_negative { lerp_positive } else { lerp_lp };
            Some(Size::LengthPercentage(f(x, y, p)))
        }
        _ => None,
    }
}

fn lerp_max(a: MaxSize, b: MaxSize, p: f64) -> Option<MaxSize> {
    match (a, b) {
        (MaxSize::LengthPercentage(x), MaxSize::LengthPercentage(y)) => {
            Some(MaxSize::LengthPercentage(lerp_positive(x, y, p)))
        }
        _ => None,
    }
}

/// Interpolates colours in premultiplied sRGB (legacy colour syntax; CSS
/// Color 4 §12.3).
pub fn lerp_color(a: Rgba, b: Rgba, p: f64) -> Rgba {
    let alpha = lerp(a.a, b.a, p).clamp(0.0, 1.0);
    if alpha <= 0.0 {
        return Rgba::TRANSPARENT;
    }
    let c = |x: f32, xa: f32, y: f32, ya: f32| -> f32 {
        (lerp(x * xa, y * ya, p) / alpha).clamp(0.0, 1.0)
    };
    Rgba {
        r: c(a.r, a.a, b.r, b.a),
        g: c(a.g, a.a, b.g, b.a),
        b: c(a.b, a.a, b.b, b.a),
        a: alpha,
    }
}

/// Interpolates computed colours kept with their colour space (see
/// [`ComputedValues::color_exact`]): legacy sRGB colours as
/// [`lerp_color`] does, others in Oklab (CSS Color 4 §12.1).
fn lerp_exact_color(
    a: (Rgba, Option<&crate::color::AbsoluteColor>),
    b: (Rgba, Option<&crate::color::AbsoluteColor>),
    p: f64,
) -> (Rgba, Option<Arc<crate::color::AbsoluteColor>>) {
    let ea = crate::computed::exact_or(a.0, a.1);
    let eb = crate::computed::exact_or(b.0, b.1);
    if ea.space.is_legacy() && eb.space.is_legacy() {
        return (lerp_color(a.0, b.0, p), None);
    }
    let c = crate::color::interpolate_oklab(&ea, &eb, p);
    (c.to_rgba(), Some(Arc::new(c)))
}

fn lerp_shadows(a: &[Shadow], b: &[Shadow], p: f64) -> Option<Vec<Shadow>> {
    let n = a.len().max(b.len());
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let none = |s: &Shadow| Shadow {
            offset_x: 0.0,
            offset_y: 0.0,
            blur: 0.0,
            spread: 0.0,
            color: Rgba::TRANSPARENT,
            inset: s.inset,
            current_color: false,
        };
        let (x, y) = match (a.get(i), b.get(i)) {
            (Some(x), Some(y)) => (*x, *y),
            (Some(x), None) => (*x, none(x)),
            (None, Some(y)) => (none(y), *y),
            (None, None) => break,
        };
        if x.inset != y.inset {
            return None;
        }
        out.push(Shadow {
            offset_x: lerp(x.offset_x, y.offset_x, p),
            offset_y: lerp(x.offset_y, y.offset_y, p),
            blur: lerp(x.blur, y.blur, p).max(0.0),
            spread: lerp(x.spread, y.spread, p),
            color: lerp_color(x.color, y.color, p),
            inset: x.inset,
            current_color: false,
        });
    }
    Some(out)
}

// ----- transforms -----

type Affine = [f64; 6];

fn mul(m: &Affine, n: &Affine) -> Affine {
    [
        m[0] * n[0] + m[2] * n[1],
        m[1] * n[0] + m[3] * n[1],
        m[0] * n[2] + m[2] * n[3],
        m[1] * n[2] + m[3] * n[3],
        m[0] * n[4] + m[2] * n[5] + m[4],
        m[1] * n[4] + m[3] * n[5] + m[5],
    ]
}

/// The 2D matrix of a transform list with percentages resolved against a
/// zero-sized box, and the sum of the translation percentages (fractions
/// of the reference box, as x and y).
fn list_matrix(list: &[TransformFunction]) -> Option<(Affine, (f32, f32))> {
    let mut m: Affine = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    let mut frac = (0.0f32, 0.0f32);
    for f in list {
        let fm: Affine = match *f {
            TransformFunction::Matrix(v) => v.map(f64::from),
            TransformFunction::Matrix3d(a) => {
                // Only 2D-compatible 3D matrices.
                let z_free = a[2] == 0.0
                    && a[3] == 0.0
                    && a[6] == 0.0
                    && a[7] == 0.0
                    && a[8] == 0.0
                    && a[9] == 0.0
                    && a[10] == 1.0
                    && a[11] == 0.0
                    && a[14] == 0.0
                    && a[15] == 1.0;
                if !z_free {
                    return None;
                }
                [a[0], a[1], a[4], a[5], a[12], a[13]].map(f64::from)
            }
            TransformFunction::Translate(x, y, _) => {
                frac.0 += x.fraction;
                frac.1 += y.fraction;
                [1.0, 0.0, 0.0, 1.0, x.px as f64, y.px as f64]
            }
            TransformFunction::Scale(x, y, _) => [x as f64, 0.0, 0.0, y as f64, 0.0, 0.0],
            TransformFunction::Rotate(a) | TransformFunction::Rotate3d(0.0, 0.0, _, a) => {
                let r = (a as f64).to_radians();
                [r.cos(), r.sin(), -r.sin(), r.cos(), 0.0, 0.0]
            }
            TransformFunction::Rotate3d(..) => return None,
            TransformFunction::Skew(ax, ay) => {
                let tx = (ax as f64).to_radians().tan();
                let ty = (ay as f64).to_radians().tan();
                [1.0, ty, tx, 1.0, 0.0, 0.0]
            }
            TransformFunction::Perspective(_) => [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        };
        m = mul(&m, &fm);
    }
    Some((m, frac))
}

/// A decomposed 2D matrix (CSS Transforms 1, "Unmatrix" for 2D).
#[derive(Debug, Clone, Copy)]
struct Decomposed {
    translate: (f64, f64),
    scale: (f64, f64),
    angle: f64,
    /// The remaining 2×2 matrix (column-major: m11, m12, m21, m22).
    k: [f64; 4],
}

fn decompose(m: &Affine) -> Option<Decomposed> {
    let (mut c0x, mut c0y, mut c1x, mut c1y) = (m[0], m[1], m[2], m[3]);
    let mut sx = (c0x * c0x + c0y * c0y).sqrt();
    let mut sy = (c1x * c1x + c1y * c1y).sqrt();
    let det = c0x * c1y - c0y * c1x;
    if det < 0.0 {
        if c0x < c1y {
            sx = -sx;
        } else {
            sy = -sy;
        }
    }
    if sx != 0.0 {
        c0x /= sx;
        c0y /= sx;
    }
    if sy != 0.0 {
        c1x /= sy;
        c1y /= sy;
    }
    let angle = c0y.atan2(c0x);
    // K = R(-angle) · L'
    let (s, c) = angle.sin_cos();
    let k = [
        c * c0x + s * c0y,
        -s * c0x + c * c0y,
        c * c1x + s * c1y,
        -s * c1x + c * c1y,
    ];
    let d = Decomposed {
        translate: (m[4], m[5]),
        scale: (sx, sy),
        angle: angle.to_degrees(),
        k,
    };
    [
        d.scale.0, d.scale.1, d.angle, d.k[0], d.k[1], d.k[2], d.k[3],
    ]
    .iter()
    .all(|v| v.is_finite())
    .then_some(d)
}

fn recompose(d: &Decomposed) -> Affine {
    let r = d.angle.to_radians();
    let (s, c) = r.sin_cos();
    // L = R(angle) · K · diag(scale)
    let rot: Affine = [c, s, -s, c, 0.0, 0.0];
    let k: Affine = [d.k[0], d.k[1], d.k[2], d.k[3], 0.0, 0.0];
    let sc: Affine = [d.scale.0, 0.0, 0.0, d.scale.1, 0.0, 0.0];
    let mut l = mul(&mul(&rot, &k), &sc);
    l[4] = d.translate.0;
    l[5] = d.translate.1;
    l
}

fn lerp_decomposed(mut a: Decomposed, mut b: Decomposed, p: f64) -> Decomposed {
    if (a.scale.0 < 0.0 && b.scale.1 < 0.0) || (a.scale.1 < 0.0 && b.scale.0 < 0.0) {
        a.scale = (-a.scale.0, -a.scale.1);
        a.angle += if a.angle < 0.0 { 180.0 } else { -180.0 };
    }
    if a.angle == 0.0 {
        a.angle = 360.0;
    }
    if b.angle == 0.0 {
        b.angle = 360.0;
    }
    if (a.angle - b.angle).abs() > 180.0 {
        if a.angle > b.angle {
            a.angle -= 360.0;
        } else {
            b.angle -= 360.0;
        }
    }
    let l = |x: f64, y: f64| x + (y - x) * p;
    Decomposed {
        translate: (
            l(a.translate.0, b.translate.0),
            l(a.translate.1, b.translate.1),
        ),
        scale: (l(a.scale.0, b.scale.0), l(a.scale.1, b.scale.1)),
        angle: l(a.angle, b.angle),
        k: [
            l(a.k[0], b.k[0]),
            l(a.k[1], b.k[1]),
            l(a.k[2], b.k[2]),
            l(a.k[3], b.k[3]),
        ],
    }
}

/// Interpolates two 2D matrices by decomposition.
fn lerp_matrix(a: &Affine, b: &Affine, p: f64) -> Option<Affine> {
    let (da, db) = (decompose(a)?, decompose(b)?);
    Some(recompose(&lerp_decomposed(da, db, p)))
}

fn to_f32(m: Affine) -> [f32; 6] {
    m.map(|v| v as f32)
}

/// Whether `f` is a matrix without inverse, which nothing interpolates to
/// (CSS Transforms 1 §12.2).
fn is_singular(f: &TransformFunction) -> bool {
    match f {
        TransformFunction::Matrix(m) => m[0] * m[3] - m[1] * m[2] == 0.0,
        TransformFunction::Matrix3d(m) => {
            // (By the 2×2 minors of the first two and the last two columns.)
            let d = |c: usize, i: usize, j: usize| {
                let at = |c: usize, r: usize| f64::from(m[c * 4 + r]);
                at(c, i) * at(c + 1, j) - at(c, j) * at(c + 1, i)
            };
            let det = d(0, 0, 1) * d(2, 2, 3) - d(0, 0, 2) * d(2, 1, 3)
                + d(0, 0, 3) * d(2, 1, 2)
                + d(0, 1, 2) * d(2, 0, 3)
                - d(0, 1, 3) * d(2, 0, 2)
                + d(0, 2, 3) * d(2, 0, 1);
            det == 0.0
        }
        _ => false,
    }
}

/// The identity function of the same kind as `f`.
fn identity_like(f: &TransformFunction) -> TransformFunction {
    match *f {
        TransformFunction::Matrix(_) => TransformFunction::Matrix([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]),
        TransformFunction::Matrix3d(_) => {
            let mut m = [0.0; 16];
            m[0] = 1.0;
            m[5] = 1.0;
            m[10] = 1.0;
            m[15] = 1.0;
            TransformFunction::Matrix3d(m)
        }
        TransformFunction::Translate(..) => TransformFunction::Translate(
            LengthPercentage::ZERO,
            LengthPercentage::ZERO,
            LengthPercentage::ZERO,
        ),
        TransformFunction::Scale(..) => TransformFunction::Scale(1.0, 1.0, 1.0),
        TransformFunction::Rotate(_) => TransformFunction::Rotate(0.0),
        TransformFunction::Rotate3d(x, y, z, _) => TransformFunction::Rotate3d(x, y, z, 0.0),
        TransformFunction::Skew(..) => TransformFunction::Skew(0.0, 0.0),
        TransformFunction::Perspective(_) => TransformFunction::Perspective(None),
    }
}

fn lerp_function(
    a: &TransformFunction,
    b: &TransformFunction,
    p: f64,
) -> Option<TransformFunction> {
    use TransformFunction as T;
    Some(match (*a, *b) {
        (T::Translate(ax, ay, az), T::Translate(bx, by, bz)) => {
            T::Translate(lerp_lp(ax, bx, p), lerp_lp(ay, by, p), lerp_lp(az, bz, p))
        }
        (T::Scale(ax, ay, az), T::Scale(bx, by, bz)) => {
            T::Scale(lerp(ax, bx, p), lerp(ay, by, p), lerp(az, bz, p))
        }
        (T::Rotate(x), T::Rotate(y)) => T::Rotate(lerp(x, y, p)),
        (T::Rotate3d(ax, ay, az, aa), T::Rotate3d(bx, by, bz, ba))
            if (ax, ay, az) == (bx, by, bz) =>
        {
            T::Rotate3d(ax, ay, az, lerp(aa, ba, p))
        }
        (T::Skew(ax, ay), T::Skew(bx, by)) => T::Skew(lerp(ax, bx, p), lerp(ay, by, p)),
        (T::Perspective(_), T::Perspective(_)) => {
            if p < 0.5 {
                *a
            } else {
                *b
            }
        }
        (T::Matrix(x), T::Matrix(y)) => T::Matrix(to_f32(lerp_matrix(
            &x.map(f64::from),
            &y.map(f64::from),
            p,
        )?)),
        _ => return None,
    })
}

/// Interpolates two transform lists (CSS Transforms 2 §16).
pub fn lerp_transform(
    a: &[TransformFunction],
    b: &[TransformFunction],
    p: f64,
) -> Vec<TransformFunction> {
    if a.is_empty() && b.is_empty() {
        return Vec::new();
    }
    // Pad the shorter list with identity functions when the common prefix
    // matches pairwise (also covers `none`).
    let n = a.len().max(b.len());
    let mut pairwise = Vec::with_capacity(n);
    let mut ok = true;
    for i in 0..n {
        let (x, y) = match (a.get(i), b.get(i)) {
            (Some(x), Some(y)) => (*x, *y),
            (Some(x), None) => (*x, identity_like(x)),
            (None, Some(y)) => (identity_like(y), *y),
            (None, None) => break,
        };
        match lerp_function(&x, &y, p) {
            Some(f) => pairwise.push(f),
            None => {
                ok = false;
                break;
            }
        }
    }
    if ok {
        return pairwise;
    }
    // Otherwise interpolate the matrices.
    match (list_matrix(a), list_matrix(b)) {
        (Some((ma, fa)), Some((mb, fb))) => {
            let Some(m) = lerp_matrix(&ma, &mb, p) else {
                return if p < 0.5 { a.to_vec() } else { b.to_vec() };
            };
            let mut out = Vec::new();
            let fx = lerp(fa.0, fb.0, p);
            let fy = lerp(fa.1, fb.1, p);
            if fx != 0.0 || fy != 0.0 {
                out.push(TransformFunction::Translate(
                    LengthPercentage {
                        px: 0.0,
                        fraction: fx,
                    },
                    LengthPercentage {
                        px: 0.0,
                        fraction: fy,
                    },
                    LengthPercentage::ZERO,
                ));
            }
            out.push(TransformFunction::Matrix(to_f32(m)));
            out
        }
        _ => {
            if p < 0.5 {
                a.to_vec()
            } else {
                b.to_vec()
            }
        }
    }
}

// ----- properties -----

/// Properties whose changes never affect layout (only painting), so an
/// animation of them can skip relayout.
pub fn is_paint_only(id: LonghandId) -> bool {
    matches!(
        id,
        L::Opacity
            | L::Transform
            | L::Translate
            | L::Rotate
            | L::Scale
            | L::TransformOrigin
            | L::BackgroundColor
            | L::BorderTopColor
            | L::BorderRightColor
            | L::BorderBottomColor
            | L::BorderLeftColor
            | L::OutlineColor
            | L::OutlineOffset
            | L::ColumnRuleColor
            | L::BoxShadow
            | L::TextDecorationColor
            | L::Color
            | L::Visibility
            | L::TextShadow
            | L::ZIndex
            | L::BackgroundPositionX
            | L::BackgroundPositionY
            | L::Fill
            | L::FillOpacity
            | L::Stroke
            | L::StrokeOpacity
            | L::StopColor
            | L::StopOpacity
            | L::Cursor
            | L::PointerEvents
    )
}

/// Longhands that interpolate smoothly (the rest are discrete).
pub fn is_interpolable(id: LonghandId) -> bool {
    matches!(
        id,
        L::Top
            | L::Right
            | L::Bottom
            | L::Left
            | L::ZIndex
            | L::Width
            | L::Height
            | L::MinWidth
            | L::MinHeight
            | L::MaxWidth
            | L::MaxHeight
            | L::MarginTop
            | L::MarginRight
            | L::MarginBottom
            | L::MarginLeft
            | L::PaddingTop
            | L::PaddingRight
            | L::PaddingBottom
            | L::PaddingLeft
            | L::BorderTopWidth
            | L::BorderRightWidth
            | L::BorderBottomWidth
            | L::BorderLeftWidth
            | L::BorderTopColor
            | L::BorderRightColor
            | L::BorderBottomColor
            | L::BorderLeftColor
            | L::BorderTopLeftRadius
            | L::BorderTopRightRadius
            | L::BorderBottomRightRadius
            | L::BorderBottomLeftRadius
            | L::BackgroundColor
            | L::Opacity
            | L::TextDecorationColor
            | L::Color
            | L::FontSize
            | L::FontWeight
            | L::FontStretch
            | L::FontVariationSettings
            | L::LineHeight
            | L::TextIndent
            | L::LetterSpacing
            | L::WordSpacing
            | L::Visibility
            | L::FlexGrow
            | L::FlexShrink
            | L::FlexBasis
            | L::Zoom
            | L::Order
            | L::RowGap
            | L::ColumnGap
            | L::BorderSpacing
            | L::BoxShadow
            | L::TextShadow
            | L::Transform
            | L::TransformOrigin
            | L::Translate
            | L::Rotate
            | L::Scale
            | L::ObjectPosition
            | L::OutlineWidth
            | L::OutlineOffset
            | L::OutlineColor
            | L::ColumnCount
            | L::ColumnWidth
            | L::ColumnHeight
            | L::ColumnRuleWidth
            | L::ColumnRuleColor
            | L::Fill
            | L::FillOpacity
            | L::Stroke
            | L::StrokeOpacity
            | L::StrokeWidth
            | L::StopColor
            | L::StopOpacity
            | L::AccentColor
            | L::CaretColor
            | L::Filter
            | L::BackdropFilter
            | L::FloodColor
            | L::FloodOpacity
            | L::LightingColor
    )
}

/// Properties that can't be animated at all.
///
/// <https://drafts.csswg.org/css-animations-1/#keyframes> ("not animatable")
pub fn is_animatable(id: LonghandId) -> bool {
    !matches!(
        id,
        L::AnimationName
            | L::AnimationDuration
            | L::AnimationTimingFunction
            | L::AnimationDelay
            | L::AnimationIterationCount
            | L::AnimationDirection
            | L::AnimationFillMode
            | L::AnimationPlayState
            | L::AnimationComposition
            | L::AnimationTimeline
            | L::AnimationRangeStart
            | L::AnimationRangeEnd
            | L::ScrollTimelineName
            | L::ScrollTimelineAxis
            | L::ViewTimelineName
            | L::ViewTimelineAxis
            | L::ViewTimelineInset
            | L::TimelineScope
            | L::TransitionProperty
            | L::TransitionDuration
            | L::TransitionTimingFunction
            | L::TransitionDelay
            | L::TransitionBehavior
            | L::Direction
            | L::WritingMode
            | L::TextOrientation
            | L::TextCombineUpright
    )
}

/// The physical longhand computed values store for `id`.
pub fn physical(id: LonghandId, cv: &ComputedValues) -> LonghandId {
    if id.is_logical() {
        id.to_physical_wm(cv.writing_mode, cv.direction)
    } else {
        id
    }
}

fn outline_color(cv: &ComputedValues) -> Rgba {
    cv.outline.color.unwrap_or(cv.color)
}

fn column_rule_color(cv: &ComputedValues) -> Rgba {
    cv.multicol.rule_color.unwrap_or(cv.color)
}

fn svg_paint_color(p: &SvgPaint, current: Rgba) -> Option<Rgba> {
    match p {
        SvgPaint::Color(c) => Some(*c),
        SvgPaint::CurrentColor => Some(current),
        _ => None,
    }
}

fn svg_color(c: &SvgColor, current: Rgba) -> Rgba {
    match c {
        SvgColor::Color(c) => *c,
        SvgColor::CurrentColor => current,
    }
}

/// Whether `id` has the same computed value in `a` and `b`.
pub fn values_equal(id: LonghandId, a: &ComputedValues, b: &ComputedValues) -> bool {
    let id = physical(id, a);
    match id {
        L::FontSize => a.font.size == b.font.size,
        L::FontWeight => a.font.weight == b.font.weight,
        L::FontStretch => a.font.stretch == b.font.stretch,
        L::FontStyle => a.font.style == b.font.style,
        L::FontFamily => a.font.family == b.font.family,
        L::Transform => a.transforms.transform == b.transforms.transform,
        L::Translate => a.transforms.translate == b.transforms.translate,
        L::Rotate => a.transforms.rotate == b.transforms.rotate,
        L::Scale => a.transforms.scale == b.transforms.scale,
        L::TransformOrigin => a.transforms.origin == b.transforms.origin,
        L::BoxShadow => a.backgrounds.box_shadow == b.backgrounds.box_shadow,
        L::OutlineColor => outline_color(a) == outline_color(b),
        L::ColumnRuleColor => column_rule_color(a) == column_rule_color(b),
        _ => {
            if Arc::ptr_eq(&a.backgrounds, &b.backgrounds)
                && Arc::ptr_eq(&a.svg, &b.svg)
                && Arc::ptr_eq(&a.grid, &b.grid)
                && Arc::ptr_eq(&a.transforms, &b.transforms)
                && is_grouped(id)
            {
                return true;
            }
            // Generic: copy the value of `b` onto a clone of `a` and compare.
            let mut probe = a.clone();
            copy_value(id, b, &mut probe);
            probe == *a
        }
    }
}

/// The properties of `ids` whose computed value differs between `a` and
/// `b`: those [`values_equal`] answers `false` for, without a copy and a
/// comparison of the whole style per property. An element with
/// `transition: all` asks about every animatable property each time its
/// style changes, and most often a few differ: the properties are tested
/// together (copied from `b` onto one copy of `a`), and a group that
/// differs is halved until single properties are left.
pub fn differing_values(
    ids: &[LonghandId],
    a: &ComputedValues,
    b: &ComputedValues,
) -> Vec<LonghandId> {
    let mut out = Vec::new();
    let groups_shared = Arc::ptr_eq(&a.backgrounds, &b.backgrounds)
        && Arc::ptr_eq(&a.svg, &b.svg)
        && Arc::ptr_eq(&a.grid, &b.grid)
        && Arc::ptr_eq(&a.transforms, &b.transforms);
    let mut generic: Vec<LonghandId> = Vec::with_capacity(ids.len());
    for &id in ids {
        let physical_id = physical(id, a);
        if physical_id != id || compared_directly(physical_id) {
            if !values_equal(id, a, b) {
                out.push(id);
            }
        } else if !(groups_shared && is_grouped(id)) {
            generic.push(id);
        }
    }
    if !generic.is_empty() {
        let mut probe = a.clone();
        differing_generic(&generic, a, b, &mut probe, &mut out);
    }
    out
}

/// The properties [`values_equal`] compares field by field.
fn compared_directly(id: LonghandId) -> bool {
    matches!(
        id,
        L::FontSize
            | L::FontWeight
            | L::FontStretch
            | L::FontStyle
            | L::FontFamily
            | L::Transform
            | L::Translate
            | L::Rotate
            | L::Scale
            | L::TransformOrigin
            | L::BoxShadow
            | L::OutlineColor
            | L::ColumnRuleColor
    )
}

/// Pushes the properties of `ids` (physical, compared by copying) that
/// differ between `a` and `b`. `probe` equals `a` on entry and on return.
fn differing_generic(
    ids: &[LonghandId],
    a: &ComputedValues,
    b: &ComputedValues,
    probe: &mut ComputedValues,
    out: &mut Vec<LonghandId>,
) {
    for &id in ids {
        copy_value(id, b, probe);
    }
    // Equal with all of them copied: each one alone leaves `a` equal too.
    if *probe == *a {
        return;
    }
    *probe = a.clone();
    match ids {
        [] => {}
        // (Exactly the test of `values_equal`.)
        [id] => out.push(*id),
        _ => {
            let (left, right) = ids.split_at(ids.len() / 2);
            differing_generic(left, a, b, probe, out);
            differing_generic(right, a, b, probe, out);
        }
    }
}

/// Whether the property lives in one of the shared groups.
fn is_grouped(id: LonghandId) -> bool {
    matches!(
        id,
        L::BackgroundImage
            | L::BackgroundPositionX
            | L::BackgroundPositionY
            | L::BackgroundSize
            | L::BackgroundRepeat
            | L::BackgroundAttachment
            | L::BackgroundOrigin
            | L::BackgroundClip
            | L::MaskImage
            | L::MaskPosition
            | L::MaskSize
            | L::MaskRepeat
            | L::MaskOrigin
            | L::MaskClip
            | L::MaskMode
            | L::MaskComposite
    )
}

/// Copies one longhand's computed value from `src` to `dst` (discrete
/// animation).
pub fn copy_value(id: LonghandId, src: &ComputedValues, dst: &mut ComputedValues) {
    let id = physical(id, src);
    match id {
        L::FontSize => Arc::make_mut(&mut dst.font).size = src.font.size,
        L::FontWeight => Arc::make_mut(&mut dst.font).weight = src.font.weight,
        L::FontStretch => Arc::make_mut(&mut dst.font).stretch = src.font.stretch,
        L::FontStyle => Arc::make_mut(&mut dst.font).style = src.font.style,
        L::FontFamily => Arc::make_mut(&mut dst.font).family = src.font.family.clone(),
        _ => crate::cascade::copy_field(id, src, dst),
    }
}

/// Sets `id` on `out` to the interpolation of its values in `from` and
/// `to` at progress `p`. Returns `false` when the values interpolate
/// discretely (the value of `from` or `to` was copied).
pub fn interpolate(
    id: LonghandId,
    from: &ComputedValues,
    to: &ComputedValues,
    p: f64,
    out: &mut ComputedValues,
) -> bool {
    if interpolate_smooth(physical(id, from), from, to, p, out) {
        return true;
    }
    if id == L::Visibility {
        // `visible` wins over the whole interval (CSS Values 4 §3.1.4).
        let v = if p <= 0.0 {
            from.visibility
        } else if p >= 1.0 {
            to.visibility
        } else if from.visibility == Visibility::Visible || to.visibility == Visibility::Visible {
            Visibility::Visible
        } else if p < 0.5 {
            from.visibility
        } else {
            to.visibility
        };
        out.visibility = v;
        return true;
    }
    // Between its ends an element that is to be seen is (CSS Display 4
    // §2.9, CSS Containment 3 §4.1).
    let hidden = |cv: &ComputedValues| match id {
        L::Display => cv.display == Display::None,
        L::ContentVisibility => cv.content_visibility == crate::ui::ContentVisibility::Hidden,
        _ => false,
    };
    let first = match (hidden(from), hidden(to)) {
        (true, false) => p <= 0.0,
        (false, true) => p < 1.0,
        _ => p < 0.5,
    };
    copy_value(id, if first { from } else { to }, out);
    false
}

/// Whether `id` interpolates smoothly between `from` and `to` (and not
/// discretely).
pub fn interpolates_smoothly(id: LonghandId, from: &ComputedValues, to: &ComputedValues) -> bool {
    if !is_interpolable(id) {
        return false;
    }
    let singular = |cv: &ComputedValues| cv.transforms.transform.iter().any(is_singular);
    if id == L::Transform && (singular(from) || singular(to)) {
        return false;
    }
    let mut probe = from.clone();
    interpolate_smooth(physical(id, from), from, to, 0.5, &mut probe) || id == L::Visibility
}

#[allow(clippy::too_many_lines)]
fn interpolate_smooth(
    id: LonghandId,
    a: &ComputedValues,
    b: &ComputedValues,
    p: f64,
    out: &mut ComputedValues,
) -> bool {
    macro_rules! lpa {
        ($($f:ident).+) => {{
            match lerp_lpa(a.$($f).+, b.$($f).+, p) {
                Some(v) => { out.$($f).+ = v; true }
                None => false,
            }
        }};
    }
    match id {
        L::Top => lpa!(inset.top),
        L::Right => lpa!(inset.right),
        L::Bottom => lpa!(inset.bottom),
        L::Left => lpa!(inset.left),
        L::MarginTop => lpa!(margin.top),
        L::MarginRight => lpa!(margin.right),
        L::MarginBottom => lpa!(margin.bottom),
        L::MarginLeft => lpa!(margin.left),
        L::PaddingTop => {
            out.padding.top = lerp_positive(a.padding.top, b.padding.top, p);
            true
        }
        L::PaddingRight => {
            out.padding.right = lerp_positive(a.padding.right, b.padding.right, p);
            true
        }
        L::PaddingBottom => {
            out.padding.bottom = lerp_positive(a.padding.bottom, b.padding.bottom, p);
            true
        }
        L::PaddingLeft => {
            out.padding.left = lerp_positive(a.padding.left, b.padding.left, p);
            true
        }
        L::ZIndex => match (a.z_index, b.z_index) {
            (Some(x), Some(y)) => {
                out.z_index = Some(lerp(x as f32, y as f32, p).round() as i32);
                true
            }
            _ => false,
        },
        L::Order => {
            out.order = lerp(a.order as f32, b.order as f32, p).round() as i32;
            true
        }
        L::Width | L::Height | L::MinWidth | L::MinHeight => {
            let (x, y) = match id {
                L::Width => (a.width, b.width),
                L::Height => (a.height, b.height),
                L::MinWidth => (a.min_width, b.min_width),
                _ => (a.min_height, b.min_height),
            };
            let Some(v) = lerp_size(x, y, p, true) else {
                return false;
            };
            match id {
                L::Width => out.width = v,
                L::Height => out.height = v,
                L::MinWidth => out.min_width = v,
                _ => out.min_height = v,
            }
            true
        }
        L::MaxWidth => match lerp_max(a.max_width, b.max_width, p) {
            Some(v) => {
                out.max_width = v;
                true
            }
            None => false,
        },
        L::MaxHeight => match lerp_max(a.max_height, b.max_height, p) {
            Some(v) => {
                out.max_height = v;
                true
            }
            None => false,
        },
        L::BorderTopWidth => {
            out.border.top.width = lerp(a.border.top.width, b.border.top.width, p).max(0.0);
            true
        }
        L::BorderRightWidth => {
            out.border.right.width = lerp(a.border.right.width, b.border.right.width, p).max(0.0);
            true
        }
        L::BorderBottomWidth => {
            out.border.bottom.width =
                lerp(a.border.bottom.width, b.border.bottom.width, p).max(0.0);
            true
        }
        L::BorderLeftWidth => {
            out.border.left.width = lerp(a.border.left.width, b.border.left.width, p).max(0.0);
            true
        }
        L::BorderTopColor => {
            out.border.top.color = lerp_color(a.border.top.color, b.border.top.color, p);
            true
        }
        L::BorderRightColor => {
            out.border.right.color = lerp_color(a.border.right.color, b.border.right.color, p);
            true
        }
        L::BorderBottomColor => {
            out.border.bottom.color = lerp_color(a.border.bottom.color, b.border.bottom.color, p);
            true
        }
        L::BorderLeftColor => {
            out.border.left.color = lerp_color(a.border.left.color, b.border.left.color, p);
            true
        }
        L::BorderTopLeftRadius
        | L::BorderTopRightRadius
        | L::BorderBottomRightRadius
        | L::BorderBottomLeftRadius => {
            let pick = |c: &crate::computed::Corners| match id {
                L::BorderTopLeftRadius => c.top_left,
                L::BorderTopRightRadius => c.top_right,
                L::BorderBottomRightRadius => c.bottom_right,
                _ => c.bottom_left,
            };
            let (x, y) = (pick(&a.border_radius), pick(&b.border_radius));
            let v = (lerp_positive(x.0, y.0, p), lerp_positive(x.1, y.1, p));
            match id {
                L::BorderTopLeftRadius => out.border_radius.top_left = v,
                L::BorderTopRightRadius => out.border_radius.top_right = v,
                L::BorderBottomRightRadius => out.border_radius.bottom_right = v,
                _ => out.border_radius.bottom_left = v,
            }
            true
        }
        L::BackgroundColor => {
            let (rgba, exact) = lerp_exact_color(
                (a.background_color, a.background_color_exact.as_deref()),
                (b.background_color, b.background_color_exact.as_deref()),
                p,
            );
            out.background_color = rgba;
            out.background_color_exact = exact;
            true
        }
        L::Opacity => {
            out.opacity = lerp(a.opacity, b.opacity, p).clamp(0.0, 1.0);
            true
        }
        L::TextDecorationColor => {
            out.text_decoration_color =
                lerp_color(a.text_decoration_color, b.text_decoration_color, p);
            true
        }
        L::Color => {
            let (rgba, exact) = lerp_exact_color(
                (a.color, a.color_exact.as_deref()),
                (b.color, b.color_exact.as_deref()),
                p,
            );
            out.color = rgba;
            out.color_exact = exact;
            true
        }
        L::FontSize => {
            Arc::make_mut(&mut out.font).size = lerp(a.font.size, b.font.size, p).max(0.0);
            true
        }
        L::FontWeight => {
            Arc::make_mut(&mut out.font).weight =
                lerp(a.font.weight, b.font.weight, p).clamp(1.0, 1000.0);
            true
        }
        L::FontStretch => {
            Arc::make_mut(&mut out.font).stretch = lerp(a.font.stretch, b.font.stretch, p).max(0.0);
            true
        }
        L::FontVariationSettings => crate::font_features::interpolate_variations(a, b, p, out),
        L::LineHeight => match (a.line_height, b.line_height) {
            (LineHeight::Number(x), LineHeight::Number(y)) => {
                out.line_height = LineHeight::Number(lerp(x, y, p).max(0.0));
                true
            }
            (LineHeight::Length(x), LineHeight::Length(y)) => {
                out.line_height = LineHeight::Length(lerp(x, y, p).max(0.0));
                true
            }
            _ => false,
        },
        L::TextIndent => {
            out.text_indent = lerp_lp(a.text_indent, b.text_indent, p);
            true
        }
        L::LetterSpacing => {
            out.letter_spacing = lerp(a.letter_spacing, b.letter_spacing, p);
            true
        }
        L::WordSpacing => {
            out.word_spacing = lerp(a.word_spacing, b.word_spacing, p);
            true
        }
        L::FlexGrow => {
            out.flex_grow = lerp(a.flex_grow, b.flex_grow, p).max(0.0);
            true
        }
        L::Zoom => {
            // (`zoom: 0` is `zoom: 1`; the progress may be off by a rounding.)
            let v = lerp(a.zoom, b.zoom, p);
            out.zoom = if v > 1e-5 { v } else { 1.0 };
            true
        }
        L::FlexShrink => {
            out.flex_shrink = lerp(a.flex_shrink, b.flex_shrink, p).max(0.0);
            true
        }
        L::FlexBasis => match (a.flex_basis, b.flex_basis) {
            (crate::computed::FlexBasis::Size(x), crate::computed::FlexBasis::Size(y)) => {
                match lerp_size(x, y, p, true) {
                    Some(v) => {
                        out.flex_basis = crate::computed::FlexBasis::Size(v);
                        true
                    }
                    None => false,
                }
            }
            _ => false,
        },
        L::RowGap => match (a.row_gap, b.row_gap) {
            (Some(x), Some(y)) => {
                out.row_gap = Some(lerp_positive(x, y, p));
                true
            }
            _ => false,
        },
        L::ColumnGap => match (a.column_gap, b.column_gap) {
            (Some(x), Some(y)) => {
                out.column_gap = Some(lerp_positive(x, y, p));
                true
            }
            _ => false,
        },
        L::BorderSpacing => {
            out.border_spacing = (
                lerp(a.border_spacing.0, b.border_spacing.0, p).max(0.0),
                lerp(a.border_spacing.1, b.border_spacing.1, p).max(0.0),
            );
            true
        }
        L::BoxShadow => {
            match lerp_shadows(&a.backgrounds.box_shadow, &b.backgrounds.box_shadow, p) {
                Some(v) => {
                    Arc::make_mut(&mut out.backgrounds).box_shadow = v;
                    true
                }
                None => false,
            }
        }
        L::TextShadow => match lerp_shadows(&a.text_shadow, &b.text_shadow, p) {
            Some(v) => {
                out.text_shadow = v.into();
                true
            }
            None => false,
        },
        L::Transform => {
            Arc::make_mut(&mut out.transforms).transform =
                lerp_transform(&a.transforms.transform, &b.transforms.transform, p);
            true
        }
        L::TransformOrigin => {
            let (x, y) = (a.transforms.origin, b.transforms.origin);
            Arc::make_mut(&mut out.transforms).origin = (
                lerp_lp(x.0, y.0, p),
                lerp_lp(x.1, y.1, p),
                lerp(x.2, y.2, p),
            );
            true
        }
        L::Translate => {
            let zero = (LengthPercentage::ZERO, LengthPercentage::ZERO, 0.0);
            let (x, y) = (a.transforms.translate, b.transforms.translate);
            if x.is_none() && y.is_none() {
                Arc::make_mut(&mut out.transforms).translate = None;
                return true;
            }
            let (x, y) = (x.unwrap_or(zero), y.unwrap_or(zero));
            Arc::make_mut(&mut out.transforms).translate = Some((
                lerp_lp(x.0, y.0, p),
                lerp_lp(x.1, y.1, p),
                lerp(x.2, y.2, p),
            ));
            true
        }
        L::Scale => {
            let (x, y) = (a.transforms.scale, b.transforms.scale);
            if x.is_none() && y.is_none() {
                Arc::make_mut(&mut out.transforms).scale = None;
                return true;
            }
            let (x, y) = (x.unwrap_or((1.0, 1.0, 1.0)), y.unwrap_or((1.0, 1.0, 1.0)));
            Arc::make_mut(&mut out.transforms).scale =
                Some((lerp(x.0, y.0, p), lerp(x.1, y.1, p), lerp(x.2, y.2, p)));
            true
        }
        L::Rotate => {
            let (x, y) = (a.transforms.rotate, b.transforms.rotate);
            let r = match (x, y) {
                (None, None) => {
                    Arc::make_mut(&mut out.transforms).rotate = None;
                    return true;
                }
                (Some(x), None) => (x, Rotate { angle: 0.0, ..x }),
                (None, Some(y)) => (Rotate { angle: 0.0, ..y }, y),
                (Some(x), Some(y)) => (x, y),
            };
            let (x, y) = r;
            let same_axis = {
                let n = |r: Rotate| {
                    let l = (r.x * r.x + r.y * r.y + r.z * r.z).sqrt();
                    if l == 0.0 {
                        (0.0, 0.0, 1.0)
                    } else {
                        (r.x / l, r.y / l, r.z / l)
                    }
                };
                let (u, v) = (n(x), n(y));
                (u.0 - v.0).abs() < 1e-6 && (u.1 - v.1).abs() < 1e-6 && (u.2 - v.2).abs() < 1e-6
            };
            if !same_axis {
                return false;
            }
            Arc::make_mut(&mut out.transforms).rotate = Some(Rotate {
                angle: lerp(x.angle, y.angle, p),
                ..x
            });
            true
        }
        L::ObjectPosition => {
            let (x, y) = (a.object_position, b.object_position);
            out.object_position = (lerp_lp(x.0, y.0, p), lerp_lp(x.1, y.1, p));
            true
        }
        L::OutlineWidth => {
            out.outline.width = lerp(a.outline.width, b.outline.width, p).max(0.0);
            true
        }
        L::OutlineOffset => {
            out.outline.offset = lerp(a.outline.offset, b.outline.offset, p);
            true
        }
        L::OutlineColor => {
            out.outline.color = Some(lerp_color(outline_color(a), outline_color(b), p));
            true
        }
        L::ColumnCount => match (a.multicol.count, b.multicol.count) {
            (Some(x), Some(y)) => {
                let v = lerp(x as f32, y as f32, p).round().max(1.0);
                out.multicol.count = Some(v.min(u32::MAX as f32) as u32);
                true
            }
            _ => false,
        },
        L::ColumnWidth => match (a.multicol.width, b.multicol.width) {
            (Some(x), Some(y)) => {
                out.multicol.width = Some(lerp(x, y, p).max(0.0));
                true
            }
            _ => false,
        },
        L::ColumnHeight => match (a.multicol.height, b.multicol.height) {
            (Some(x), Some(y)) => {
                out.multicol.height = Some(lerp(x, y, p).max(0.0));
                true
            }
            _ => false,
        },
        L::ColumnRuleWidth => {
            out.multicol.rule_width =
                lerp(a.multicol.rule_width, b.multicol.rule_width, p).max(0.0);
            true
        }
        L::ColumnRuleColor => {
            out.multicol.rule_color =
                Some(lerp_color(column_rule_color(a), column_rule_color(b), p));
            true
        }
        L::AccentColor => match (a.accent_color, b.accent_color) {
            (Some(x), Some(y)) => {
                out.accent_color = Some(lerp_color(x, y, p));
                true
            }
            _ => false,
        },
        L::CaretColor => {
            out.caret_color = Some(lerp_color(
                a.caret_color.unwrap_or(a.color),
                b.caret_color.unwrap_or(b.color),
                p,
            ));
            true
        }
        L::Fill | L::Stroke => {
            let (x, y) = if id == L::Fill {
                (&a.svg.fill, &b.svg.fill)
            } else {
                (&a.svg.stroke, &b.svg.stroke)
            };
            match (svg_paint_color(x, a.color), svg_paint_color(y, b.color)) {
                (Some(x), Some(y)) => {
                    let v = SvgPaint::Color(lerp_color(x, y, p));
                    let svg = Arc::make_mut(&mut out.svg);
                    if id == L::Fill {
                        svg.fill = v;
                    } else {
                        svg.stroke = v;
                    }
                    true
                }
                _ => false,
            }
        }
        L::FillOpacity => {
            Arc::make_mut(&mut out.svg).fill_opacity =
                lerp(a.svg.fill_opacity, b.svg.fill_opacity, p).clamp(0.0, 1.0);
            true
        }
        L::StrokeOpacity => {
            Arc::make_mut(&mut out.svg).stroke_opacity =
                lerp(a.svg.stroke_opacity, b.svg.stroke_opacity, p).clamp(0.0, 1.0);
            true
        }
        L::StrokeWidth => {
            Arc::make_mut(&mut out.svg).stroke_width =
                lerp_positive(a.svg.stroke_width, b.svg.stroke_width, p);
            true
        }
        L::StopColor => {
            Arc::make_mut(&mut out.svg).stop_color = SvgColor::Color(lerp_color(
                svg_color(&a.svg.stop_color, a.color),
                svg_color(&b.svg.stop_color, b.color),
                p,
            ));
            true
        }
        L::StopOpacity => {
            Arc::make_mut(&mut out.svg).stop_opacity =
                lerp(a.svg.stop_opacity, b.svg.stop_opacity, p).clamp(0.0, 1.0);
            true
        }
        L::FloodOpacity => {
            Arc::make_mut(&mut out.svg).flood_opacity =
                lerp(a.svg.flood_opacity, b.svg.flood_opacity, p).clamp(0.0, 1.0);
            true
        }
        L::FloodColor => {
            Arc::make_mut(&mut out.svg).flood_color = SvgColor::Color(lerp_color(
                svg_color(&a.svg.flood_color, a.color),
                svg_color(&b.svg.flood_color, b.color),
                p,
            ));
            true
        }
        L::LightingColor => {
            Arc::make_mut(&mut out.svg).lighting_color = SvgColor::Color(lerp_color(
                svg_color(&a.svg.lighting_color, a.color),
                svg_color(&b.svg.lighting_color, b.color),
                p,
            ));
            true
        }
        L::Filter => match lerp_filters(
            a.svg.filter.as_deref(),
            b.svg.filter.as_deref(),
            (a.color, b.color),
            p,
        ) {
            Some(v) => {
                Arc::make_mut(&mut out.svg).filter = v;
                true
            }
            None => false,
        },
        L::BackdropFilter => match lerp_filters(
            a.compositing.backdrop_filter.as_deref(),
            b.compositing.backdrop_filter.as_deref(),
            (a.color, b.color),
            p,
        ) {
            Some(v) => {
                Arc::make_mut(&mut out.compositing).backdrop_filter = v;
                true
            }
            None => false,
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decompose_roundtrip() {
        for m in [
            [1.0, 0.0, 0.0, 1.0, 10.0, 20.0],
            [0.0, 1.0, -1.0, 0.0, 0.0, 0.0],
            [2.0, 0.5, 0.3, 1.5, -4.0, 7.0],
            [-1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        ] {
            let d = decompose(&m).unwrap();
            let r = recompose(&d);
            for i in 0..6 {
                assert!((r[i] - m[i]).abs() < 1e-9, "{m:?} -> {r:?}");
            }
        }
    }

    #[test]
    fn rotate_via_matrix() {
        // rotate(0) -> rotate(90deg) as matrices: halfway is 45deg.
        let a = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
        let b = [0.0, 1.0, -1.0, 0.0, 0.0, 0.0];
        let m = lerp_matrix(&a, &b, 0.5).unwrap();
        let s = std::f64::consts::FRAC_1_SQRT_2;
        assert!((m[0] - s).abs() < 1e-9 && (m[1] - s).abs() < 1e-9);
    }

    #[test]
    fn singular_matrices() {
        let mut m = [0.0; 16];
        for i in [0, 5, 10, 15] {
            m[i] = 2.0;
        }
        assert!(!is_singular(&TransformFunction::Matrix3d(m)));
        m[10] = 0.0;
        assert!(is_singular(&TransformFunction::Matrix3d(m)));
    }

    #[test]
    fn negative_lengths_are_clamped() {
        let lp = |px, fraction| LengthPercentage { px, fraction };
        assert_eq!(
            lerp_positive(lp(0.0, 0.0), lp(20.0, 0.0), -0.5),
            lp(0.0, 0.0)
        );
        assert_eq!(
            lerp_positive(lp(0.0, 0.0), lp(0.0, 1.0), -0.5),
            lp(0.0, 0.0)
        );
        assert_eq!(
            lerp_positive(lp(0.0, 1.0), lp(20.0, 1.0), -0.5),
            lp(-10.0, 1.0)
        );
    }

    #[test]
    fn lists() {
        use TransformFunction as T;
        let px = |v: f32| LengthPercentage {
            px: v,
            fraction: 0.0,
        };
        let a = vec![T::Translate(px(0.0), px(0.0), px(0.0))];
        let b = vec![T::Translate(px(100.0), px(0.0), px(0.0)), T::Rotate(90.0)];
        let r = lerp_transform(&a, &b, 0.5);
        assert_eq!(
            r,
            vec![T::Translate(px(50.0), px(0.0), px(0.0)), T::Rotate(45.0)]
        );
        let r = lerp_transform(&[], &[T::Scale(2.0, 2.0, 1.0)], 0.5);
        assert_eq!(r, vec![T::Scale(1.5, 1.5, 1.0)]);
        // Mismatched: matrix interpolation.
        let r = lerp_transform(&[T::Rotate(90.0)], &[T::Scale(2.0, 2.0, 1.0)], 1.0);
        assert!(matches!(r[0], T::Matrix(m) if (m[0] - 2.0).abs() < 1e-5));
    }

    #[test]
    fn colors_premultiplied() {
        let red = Rgba {
            r: 1.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        };
        let c = lerp_color(red, Rgba::TRANSPARENT, 0.5);
        assert!((c.r - 1.0).abs() < 1e-6 && (c.a - 0.5).abs() < 1e-6);
    }
}
