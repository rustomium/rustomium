//! Used transformation matrices (CSS Transforms 1 §6, CSS Transforms 2 §6).
//!
//! - the current transformation matrix: `transform-origin`, then
//!   `translate`, `rotate`, `scale` and `transform` (CSS Transforms 2
//!   §6.1, <https://www.w3.org/TR/css-transforms-2/#ctm>);
//! - the reference box (`transform-box`, CSS Transforms 1 §6.1): the
//!   content box for `content-box`/`fill-box`, else the border box;
//! - 3D functions (`translate3d`, `rotate3d`, `matrix3d`, `perspective`, …)
//!   are composed as 4×4 matrices and then flattened orthographically to
//!   2D (the z row/column dropped). Perspective foreshortening,
//!   `perspective`, `transform-style: preserve-3d` and
//!   `backface-visibility` are not supported.
//!
//! Matrices are `[a, b, c, d, e, f]` mapping `(x, y)` to
//! `(a·x + c·y + e, b·x + d·y + f)`.

use rustomium_style::computed::{ComputedValues, TransformBox, TransformFunction};

use crate::fragment::{BoxFragment, BoxFragmentKind, Fragment};
use crate::geom::{Point, Rect};

/// A 2D affine matrix `[a, b, c, d, e, f]`.
pub(crate) type Affine = [f32; 6];

/// The identity matrix.
pub(crate) const IDENTITY: Affine = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

/// `m * n` (apply `n` first).
pub(crate) fn mul(m: &Affine, n: &Affine) -> Affine {
    [
        m[0] * n[0] + m[2] * n[1],
        m[1] * n[0] + m[3] * n[1],
        m[0] * n[2] + m[2] * n[3],
        m[1] * n[2] + m[3] * n[3],
        m[0] * n[4] + m[2] * n[5] + m[4],
        m[1] * n[4] + m[3] * n[5] + m[5],
    ]
}

/// A translation.
pub(crate) fn translation(x: f32, y: f32) -> Affine {
    [1.0, 0.0, 0.0, 1.0, x, y]
}

/// Applies `m` to a point.
pub(crate) fn apply(m: &Affine, p: Point) -> Point {
    Point::new(
        m[0] * p.x + m[2] * p.y + m[4],
        m[1] * p.x + m[3] * p.y + m[5],
    )
}

/// The inverse of `m`, if invertible.
pub(crate) fn invert(m: &Affine) -> Option<Affine> {
    let det = m[0] * m[3] - m[1] * m[2];
    if !det.is_finite() || det.abs() < 1e-12 {
        return None;
    }
    let inv = 1.0 / det;
    let a = m[3] * inv;
    let b = -m[1] * inv;
    let c = -m[2] * inv;
    let d = m[0] * inv;
    let e = -(a * m[4] + c * m[5]);
    let f = -(b * m[4] + d * m[5]);
    Some([a, b, c, d, e, f])
}

/// The bounding box of `r` mapped by `m`.
pub(crate) fn map_rect(m: &Affine, r: Rect) -> Rect {
    if *m == IDENTITY {
        return r;
    }
    let pts = [
        apply(m, Point::new(r.x, r.y)),
        apply(m, Point::new(r.right(), r.y)),
        apply(m, Point::new(r.x, r.bottom())),
        apply(m, Point::new(r.right(), r.bottom())),
    ];
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for p in pts {
        x0 = x0.min(p.x);
        y0 = y0.min(p.y);
        x1 = x1.max(p.x);
        y1 = y1.max(p.y);
    }
    if !(x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite()) {
        return r;
    }
    Rect::new(x0, y0, x1 - x0, y1 - y0)
}

/// The matrix taking a fragment's local coordinates (parent space
/// translated so the fragment's border box is at `abs`) to its parent's
/// space: `T(abs) · M · T(-abs)`.
pub(crate) fn around(m: &Affine, abs: Point) -> Affine {
    mul(
        &translation(abs.x, abs.y),
        &mul(m, &translation(-abs.x, -abs.y)),
    )
}

type Mat4 = [[f32; 4]; 4];

fn mat4_mul(a: &Mat4, b: &Mat4) -> Mat4 {
    let mut r = [[0.0; 4]; 4];
    for (i, row) in r.iter_mut().enumerate() {
        for (j, v) in row.iter_mut().enumerate() {
            *v = (0..4).map(|k| a[i][k] * b[k][j]).sum();
        }
    }
    r
}

fn mat4_identity() -> Mat4 {
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn mat4_translate(x: f32, y: f32, z: f32) -> Mat4 {
    let mut m = mat4_identity();
    m[0][3] = x;
    m[1][3] = y;
    m[2][3] = z;
    m
}

fn mat4_scale(x: f32, y: f32, z: f32) -> Mat4 {
    let mut m = mat4_identity();
    m[0][0] = x;
    m[1][1] = y;
    m[2][2] = z;
    m
}

/// `rotate3d()` (CSS Transforms 2 §12).
fn mat4_rotate(x: f32, y: f32, z: f32, deg: f32) -> Mat4 {
    let len = (x * x + y * y + z * z).sqrt();
    if !(len.is_finite() && len > 0.0) {
        return mat4_identity();
    }
    let (x, y, z) = (x / len, y / len, z / len);
    let (s, c) = deg.to_radians().sin_cos();
    let t = 1.0 - c;
    [
        [t * x * x + c, t * x * y - s * z, t * x * z + s * y, 0.0],
        [t * x * y + s * z, t * y * y + c, t * y * z - s * x, 0.0],
        [t * x * z - s * y, t * y * z + s * x, t * z * z + c, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn mat4_from_2d(m: [f32; 6]) -> Mat4 {
    [
        [m[0], m[2], 0.0, m[4]],
        [m[1], m[3], 0.0, m[5]],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

/// The used matrix of a box with border box `size` (and the given
/// border/padding for `transform-box: content-box`), relative to its
/// border-box origin; `None` when untransformed.
pub(crate) fn box_matrix(
    style: &ComputedValues,
    width: f32,
    height: f32,
    content: Rect,
) -> Option<Affine> {
    let t = &style.transforms;
    if !t.is_transformed() {
        return None;
    }
    let reference = match t.transform_box {
        TransformBox::ContentBox | TransformBox::FillBox => content,
        _ => Rect::new(0.0, 0.0, width, height),
    };
    let ox = reference.x + t.origin.0.resolve(reference.width);
    let oy = reference.y + t.origin.1.resolve(reference.height);
    let oz = t.origin.2;
    let mut m = mat4_translate(ox, oy, oz);
    if let Some((x, y, z)) = t.translate {
        m = mat4_mul(
            &m,
            &mat4_translate(x.resolve(reference.width), y.resolve(reference.height), z),
        );
    }
    if let Some(r) = t.rotate {
        m = mat4_mul(&m, &mat4_rotate(r.x, r.y, r.z, r.angle));
    }
    if let Some((x, y, z)) = t.scale {
        m = mat4_mul(&m, &mat4_scale(x, y, z));
    }
    for f in &t.transform {
        let fm = match *f {
            TransformFunction::Matrix(v) => mat4_from_2d(v),
            TransformFunction::Matrix3d(a) => {
                let mut r = [[0.0; 4]; 4];
                for (col, chunk) in a.chunks(4).enumerate() {
                    for (row, v) in chunk.iter().enumerate() {
                        r[row][col] = *v;
                    }
                }
                r
            }
            TransformFunction::Translate(x, y, z) => mat4_translate(
                x.resolve(reference.width),
                y.resolve(reference.height),
                z.px,
            ),
            TransformFunction::Scale(x, y, z) => mat4_scale(x, y, z),
            TransformFunction::Rotate(a) => mat4_rotate(0.0, 0.0, 1.0, a),
            TransformFunction::Rotate3d(x, y, z, a) => mat4_rotate(x, y, z, a),
            TransformFunction::Skew(ax, ay) => {
                let tx = ax.to_radians().tan();
                let ty = ay.to_radians().tan();
                let tx = if tx.is_finite() { tx } else { 0.0 };
                let ty = if ty.is_finite() { ty } else { 0.0 };
                mat4_from_2d([1.0, ty, tx, 1.0, 0.0, 0.0])
            }
            // Flattened orthographically: perspective has no 2D effect.
            TransformFunction::Perspective(_) => mat4_identity(),
        };
        m = mat4_mul(&m, &fm);
    }
    m = mat4_mul(&m, &mat4_translate(-ox, -oy, -oz));
    // Snap rounding noise (e.g. `rotate(360deg)`) so exact transforms
    // render pixel-identically to their untransformed equivalents.
    let snap = |v: f32, eps: f32| {
        let r = v.round();
        if (v - r).abs() < eps { r } else { v }
    };
    let out = [
        snap(m[0][0], 1e-5),
        snap(m[1][0], 1e-5),
        snap(m[0][1], 1e-5),
        snap(m[1][1], 1e-5),
        snap(m[0][3], 1e-3),
        snap(m[1][3], 1e-3),
    ];
    if out.iter().all(|v| v.is_finite()) {
        Some(out)
    } else {
        None
    }
}

/// Whether a box establishes a containing block for absolutely positioned
/// and fixed descendants because of a transform (CSS Transforms 1 §2) or
/// a filter (Filter Effects 1 §5), a backdrop filter (Filter Effects 2
/// §3) or a `will-change` hint of one of these (CSS Will Change 1 §2).
pub(crate) fn is_transformed(style: &ComputedValues) -> bool {
    style.transforms.is_transformed()
        || style.svg.filter.is_some()
        || style.compositing.backdrop_filter.is_some()
        || style.compositing.will_change_containing_block()
}

/// Sets [`BoxFragment::transform`] on every transformable box of the tree
/// (block-level and atomic inline-level boxes; CSS Transforms 1 §3).
pub(crate) fn assign(f: &mut BoxFragment) {
    // Fragments of kept layouts may hold stale matrices (or none): only
    // boxes whose matrix differs are updated (see `update_fragments`).
    crate::update_fragments(
        f,
        Some(crate::FragmentKinds::TRANSFORMED),
        &mut |f: &Fragment| {
            let Fragment::Box(b) = f else { return None };
            if b.kind == BoxFragmentKind::Inline || b.kind == BoxFragmentKind::Viewport {
                return None;
            }
            let m = if b.style.transforms.is_transformed() {
                let content = b.content_rect().translate(-b.rect.x, -b.rect.y);
                box_matrix(&b.style, b.rect.width, b.rect.height, content)
            } else {
                None
            };
            (m.as_ref() != b.transform.as_deref()).then_some(m)
        },
        &mut |f: &mut Fragment, m: Option<[f32; 6]>| {
            if let Fragment::Box(b) = f {
                b.transform = m.map(Box::new);
            }
        },
    );
}
