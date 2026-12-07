//! Canvas filters (`ctx.filter`, `CanvasFilter`, `beginLayer({filter})`):
//! filter primitives applied to a premultiplied RGBA8 layer before it is
//! shadowed and composited (HTML canvas "drawing model", Filter Effects 1).
//!
//! The CSS filter functions map onto these primitives as the Filter
//! Effects specification defines their equivalents (`brightness()` is a
//! linear transfer function, `hue-rotate()` a colour matrix, …). Colour
//! operations work on non-premultiplied sRGB values, as browsers do for
//! the CSS functions.

/// A transfer function of `feComponentTransfer` (values 0–1).
#[derive(Clone, Debug, PartialEq)]
pub enum TransferFn {
    /// Unchanged.
    Identity,
    /// Linear interpolation in a table.
    Table(Vec<f32>),
    /// Step function from a table.
    Discrete(Vec<f32>),
    /// `slope · c + intercept`.
    Linear(f32, f32),
    /// `amplitude · c^exponent + offset`.
    Gamma(f32, f32, f32),
}

impl TransferFn {
    fn apply(&self, c: f32) -> f32 {
        match self {
            TransferFn::Identity => c,
            TransferFn::Table(t) if t.is_empty() => c,
            TransferFn::Table(t) => {
                let n = t.len() - 1;
                if n == 0 {
                    return t[0];
                }
                let x = c.clamp(0.0, 1.0) * n as f32;
                let k = (x.floor() as usize).min(n - 1);
                t[k] + (x - k as f32) * (t[k + 1] - t[k])
            }
            TransferFn::Discrete(t) if t.is_empty() => c,
            TransferFn::Discrete(t) => {
                let n = t.len();
                let k = ((c.clamp(0.0, 1.0) * n as f32).floor() as usize).min(n - 1);
                t[k]
            }
            TransferFn::Linear(slope, intercept) => slope * c + intercept,
            TransferFn::Gamma(amp, exp, off) => amp * c.max(0.0).powf(*exp) + off,
        }
    }
}

/// A filter primitive.
#[derive(Clone, Debug, PartialEq)]
pub enum FilterOp {
    /// Gaussian blur with these standard deviations (x, y) in pixels.
    Blur(f64, f64),
    /// A 4×5 colour matrix (row-major, `feColorMatrix type=matrix`) on
    /// non-premultiplied values.
    ColorMatrix([f32; 20]),
    /// `feColorMatrix type=luminanceToAlpha`.
    LuminanceToAlpha,
    /// Transfer functions for r, g, b and a.
    Transfer(Box<[TransferFn; 4]>),
    /// A drop shadow under the input.
    DropShadow {
        /// Horizontal offset.
        dx: f64,
        /// Vertical offset.
        dy: f64,
        /// Blur standard deviations (x, y).
        sigma: (f64, f64),
        /// Non-premultiplied shadow colour (0–1), opacity included.
        color: [f32; 4],
    },
    /// `feConvolveMatrix` (edge mode `duplicate`).
    Convolve {
        /// Columns.
        order_x: usize,
        /// Rows.
        order_y: usize,
        /// Row-major kernel.
        kernel: Vec<f32>,
        /// Divisor (non-zero).
        divisor: f32,
        /// Bias.
        bias: f32,
        /// Leave alpha unchanged.
        preserve_alpha: bool,
    },
}

/// How far (in pixels) filter output can reach beyond the drawn shape, for
/// rendering content just outside the bitmap that the filter pulls in.
pub fn filter_extent(ops: &[FilterOp]) -> u32 {
    let mut e = 0.0f64;
    for op in ops {
        e += match op {
            FilterOp::Blur(x, y) => 3.0 * x.max(*y),
            FilterOp::DropShadow { dx, dy, sigma, .. } => {
                3.0 * sigma.0.max(sigma.1) + dx.abs().max(dy.abs())
            }
            FilterOp::Convolve {
                order_x, order_y, ..
            } => (*order_x.max(order_y)) as f64,
            _ => 0.0,
        };
    }
    if e.is_finite() {
        (e.ceil() as u32).min(1024)
    } else {
        1024
    }
}

/// How far (in whole pixels) the output of `ops` can differ from
/// transparent black beyond the pixels where the input is not transparent,
/// as [`apply_filters`] computes it; `None` if the filters can paint where
/// the input is transparent (a colour matrix or transfer function that
/// raises alpha, a convolution, non-finite parameters), or reach too far.
///
/// Within that reach, a layer that holds every non-transparent input
/// pixel filters to the same pixels as any larger layer.
pub(crate) fn filter_reach(ops: &[FilterOp]) -> Option<u32> {
    // The radius `blur_xy` uses for a standard deviation.
    let radius = |s: f64| -> Option<u64> {
        let s = s as f32;
        if s.is_nan() || s <= 0.0 {
            return Some(0);
        }
        let r = (s * 3.0).ceil();
        (r <= 65536.0).then_some(r as u64)
    };
    let mut reach: u64 = 0;
    for op in ops {
        reach += match op {
            FilterOp::Blur(x, y) => radius(*x)?.max(radius(*y)?),
            FilterOp::DropShadow { dx, dy, sigma, .. } => {
                let (ox, oy) = (dx.round() as i64, dy.round() as i64);
                radius(sigma.0)?.max(radius(sigma.1)?) + ox.unsigned_abs().max(oy.unsigned_abs())
            }
            // Alpha is m[19] where the input is transparent.
            FilterOp::ColorMatrix(m) if m.iter().all(|v| v.is_finite()) && m[19] <= 0.0 => 0,
            FilterOp::LuminanceToAlpha => 0,
            FilterOp::Transfer(f)
                if f[3].apply(0.0) <= 0.0 && f.iter().all(|t| t.apply(0.0).is_finite()) =>
            {
                0
            }
            _ => return None,
        };
        if reach > 65536 {
            return None;
        }
    }
    Some(reach as u32)
}

/// Applies `ops` in order to a premultiplied RGBA8 layer of `w` × `h`.
pub fn apply_filters(layer: &mut [u8], w: u32, h: u32, ops: &[FilterOp]) {
    if ops.is_empty() || w == 0 || h == 0 {
        return;
    }
    let (w, h) = (w as usize, h as usize);
    let mut px: Vec<[f32; 4]> = layer
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| p.map(|c| f32::from(c) / 255.0))
        .collect();
    for op in ops {
        apply(&mut px, w, h, op);
    }
    for (d, s) in layer.as_chunks_mut::<4>().0.iter_mut().zip(&px) {
        let a = s[3].clamp(0.0, 1.0);
        for c in 0..3 {
            d[c] = (s[c].clamp(0.0, a) * 255.0).round() as u8;
        }
        d[3] = (a * 255.0).round() as u8;
    }
}

fn per_pixel(px: &mut [[f32; 4]], f: impl Fn([f32; 4]) -> [f32; 4]) {
    for p in px.iter_mut() {
        let a = p[3];
        let un = if a > 0.0 {
            [p[0] / a, p[1] / a, p[2] / a, a]
        } else {
            [0.0, 0.0, 0.0, 0.0]
        };
        let r = f(un).map(|c| c.clamp(0.0, 1.0));
        *p = [r[0] * r[3], r[1] * r[3], r[2] * r[3], r[3]];
    }
}

fn apply(px: &mut Vec<[f32; 4]>, w: usize, h: usize, op: &FilterOp) {
    match op {
        FilterOp::Blur(sx, sy) => {
            for c in 0..4 {
                let plane: Vec<f32> = px.iter().map(|p| p[c]).collect();
                let out = blur_xy(&plane, w, h, *sx as f32, *sy as f32);
                for (p, v) in px.iter_mut().zip(out) {
                    p[c] = v;
                }
            }
        }
        FilterOp::ColorMatrix(m) => per_pixel(px, |c| {
            let row = |r: usize| {
                m[r * 5] * c[0]
                    + m[r * 5 + 1] * c[1]
                    + m[r * 5 + 2] * c[2]
                    + m[r * 5 + 3] * c[3]
                    + m[r * 5 + 4]
            };
            [row(0), row(1), row(2), row(3)]
        }),
        FilterOp::LuminanceToAlpha => per_pixel(px, |c| {
            [0.0, 0.0, 0.0, 0.2125 * c[0] + 0.7154 * c[1] + 0.0721 * c[2]]
        }),
        FilterOp::Transfer(f) => per_pixel(px, |c| {
            [
                f[0].apply(c[0]),
                f[1].apply(c[1]),
                f[2].apply(c[2]),
                f[3].apply(c[3]),
            ]
        }),
        FilterOp::DropShadow {
            dx,
            dy,
            sigma,
            color,
        } => {
            let alpha: Vec<f32> = px.iter().map(|p| p[3]).collect();
            let alpha = if sigma.0 > 0.0 || sigma.1 > 0.0 {
                blur_xy(&alpha, w, h, sigma.0 as f32, sigma.1 as f32)
            } else {
                alpha
            };
            let (ox, oy) = (dx.round() as i64, dy.round() as i64);
            let mut out = Vec::with_capacity(px.len());
            for y in 0..h as i64 {
                for x in 0..w as i64 {
                    let (sx, sy) = (x - ox, y - oy);
                    let k = if sx >= 0 && sy >= 0 && (sx as usize) < w && (sy as usize) < h {
                        alpha[sy as usize * w + sx as usize] * color[3]
                    } else {
                        0.0
                    };
                    let s = px[(y as usize) * w + x as usize];
                    let shadow = [color[0] * k, color[1] * k, color[2] * k, k];
                    // The input over its shadow.
                    out.push(std::array::from_fn(|c| s[c] + shadow[c] * (1.0 - s[3])));
                }
            }
            *px = out;
        }
        FilterOp::Convolve {
            order_x,
            order_y,
            kernel,
            divisor,
            bias,
            preserve_alpha,
        } => {
            let (ox, oy) = (*order_x, *order_y);
            if ox == 0 || oy == 0 || kernel.len() != ox * oy || *divisor == 0.0 {
                return;
            }
            let (tx, ty) = ((ox / 2) as i64, (oy / 2) as i64);
            let src = px.clone();
            for y in 0..h as i64 {
                for x in 0..w as i64 {
                    let mut acc = [0.0f32; 4];
                    for j in 0..oy as i64 {
                        for i in 0..ox as i64 {
                            let sx = (x - tx + i).clamp(0, w as i64 - 1) as usize;
                            let sy = (y - ty + j).clamp(0, h as i64 - 1) as usize;
                            // The kernel is rotated 180° (SVG).
                            let k = kernel[(oy - 1 - j as usize) * ox + (ox - 1 - i as usize)];
                            let s = src[sy * w + sx];
                            for c in 0..4 {
                                acc[c] += s[c] * k;
                            }
                        }
                    }
                    let i = y as usize * w + x as usize;
                    let a = if *preserve_alpha {
                        src[i][3]
                    } else {
                        (acc[3] / divisor + bias).clamp(0.0, 1.0)
                    };
                    let mut r = [0.0; 4];
                    for c in 0..3 {
                        r[c] = (acc[c] / divisor + bias * a).clamp(0.0, a);
                    }
                    r[3] = a;
                    px[i] = r;
                }
            }
        }
    }
}

/// A separable Gaussian blur of one plane (standard deviations per axis;
/// 0 leaves that axis alone). Outside the plane counts as transparent.
pub(crate) fn blur_xy(src: &[f32], w: usize, h: usize, sx: f32, sy: f32) -> Vec<f32> {
    let kernel = |sigma: f32, limit: usize| -> Option<(usize, Vec<f32>)> {
        if sigma.is_nan() || sigma <= 0.0 {
            return None;
        }
        let radius = ((sigma * 3.0).ceil() as usize).min(limit);
        let k: Vec<f32> = (0..=2 * radius)
            .map(|i| {
                let d = i as f32 - radius as f32;
                (-d * d / (2.0 * sigma * sigma)).exp()
            })
            .collect();
        let sum: f32 = k.iter().sum();
        Some((radius, k.iter().map(|v| v / sum).collect()))
    };
    let mut cur = src.to_vec();
    if let Some((radius, k)) = kernel(sx, w) {
        let mut tmp = vec![0f32; w * h];
        for y in 0..h {
            let row = &cur[y * w..(y + 1) * w];
            for x in 0..w {
                let mut acc = 0.0;
                for (i, &kv) in k.iter().enumerate() {
                    let s = x as i64 + i as i64 - radius as i64;
                    if s >= 0 && (s as usize) < w {
                        acc += row[s as usize] * kv;
                    }
                }
                tmp[y * w + x] = acc;
            }
        }
        cur = tmp;
    }
    if let Some((radius, k)) = kernel(sy, h) {
        let mut tmp = vec![0f32; w * h];
        for x in 0..w {
            for y in 0..h {
                let mut acc = 0.0;
                for (i, &kv) in k.iter().enumerate() {
                    let s = y as i64 + i as i64 - radius as i64;
                    if s >= 0 && (s as usize) < h {
                        acc += cur[s as usize * w + x] * kv;
                    }
                }
                tmp[y * w + x] = acc;
            }
        }
        cur = tmp;
    }
    cur
}

/// The colour matrix of `saturate(s)` / `feColorMatrix type=saturate`.
pub fn saturate_matrix(s: f32) -> [f32; 20] {
    [
        0.213 + 0.787 * s,
        0.715 - 0.715 * s,
        0.072 - 0.072 * s,
        0.0,
        0.0,
        0.213 - 0.213 * s,
        0.715 + 0.285 * s,
        0.072 - 0.072 * s,
        0.0,
        0.0,
        0.213 - 0.213 * s,
        0.715 - 0.715 * s,
        0.072 + 0.928 * s,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        1.0,
        0.0,
    ]
}

/// The colour matrix of `hue-rotate(deg)` / `feColorMatrix type=hueRotate`.
pub fn hue_rotate_matrix(deg: f32) -> [f32; 20] {
    let (s, c) = deg.to_radians().sin_cos();
    [
        0.213 + c * 0.787 - s * 0.213,
        0.715 - c * 0.715 - s * 0.715,
        0.072 - c * 0.072 + s * 0.928,
        0.0,
        0.0,
        0.213 - c * 0.213 + s * 0.143,
        0.715 + c * 0.285 + s * 0.140,
        0.072 - c * 0.072 - s * 0.283,
        0.0,
        0.0,
        0.213 - c * 0.213 - s * 0.787,
        0.715 - c * 0.715 + s * 0.715,
        0.072 + c * 0.928 + s * 0.072,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        1.0,
        0.0,
    ]
}

/// The colour matrix of `grayscale(a)`.
pub fn grayscale_matrix(a: f32) -> [f32; 20] {
    let a = 1.0 - a.clamp(0.0, 1.0);
    [
        0.2126 + 0.7874 * a,
        0.7152 - 0.7152 * a,
        0.0722 - 0.0722 * a,
        0.0,
        0.0,
        0.2126 - 0.2126 * a,
        0.7152 + 0.2848 * a,
        0.0722 - 0.0722 * a,
        0.0,
        0.0,
        0.2126 - 0.2126 * a,
        0.7152 - 0.7152 * a,
        0.0722 + 0.9278 * a,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        1.0,
        0.0,
    ]
}

/// The colour matrix of `sepia(a)`.
pub fn sepia_matrix(a: f32) -> [f32; 20] {
    let a = 1.0 - a.clamp(0.0, 1.0);
    [
        0.393 + 0.607 * a,
        0.769 - 0.769 * a,
        0.189 - 0.189 * a,
        0.0,
        0.0,
        0.349 - 0.349 * a,
        0.686 + 0.314 * a,
        0.168 - 0.168 * a,
        0.0,
        0.0,
        0.272 - 0.272 * a,
        0.534 - 0.534 * a,
        0.131 + 0.869 * a,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        1.0,
        0.0,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hue_rotate_red_matches_wpt() {
        let mut px = vec![255, 0, 0, 255];
        apply_filters(
            &mut px,
            1,
            1,
            &[FilterOp::ColorMatrix(hue_rotate_matrix(90.0))],
        );
        assert!((i32::from(px[1]) - 91).abs() <= 1, "{px:?}");
        assert_eq!(px[0], 0);
    }

    #[test]
    fn transfer_and_blur() {
        let mut px = vec![200, 100, 0, 255];
        let inv = TransferFn::Table(vec![1.0, 0.0]);
        let f = [inv.clone(), inv.clone(), inv, TransferFn::Identity];
        apply_filters(&mut px, 1, 1, &[FilterOp::Transfer(Box::new(f))]);
        assert_eq!(px, vec![55, 155, 255, 255]);
        // A blurred dot spreads.
        let mut img = vec![0u8; 5 * 5 * 4];
        img[(2 * 5 + 2) * 4..(2 * 5 + 2) * 4 + 4].copy_from_slice(&[255, 255, 255, 255]);
        apply_filters(&mut img, 5, 5, &[FilterOp::Blur(1.0, 1.0)]);
        assert!(img[(2 * 5 + 1) * 4 + 3] > 0);
        assert!(img[(2 * 5 + 2) * 4 + 3] < 255);
    }
}
